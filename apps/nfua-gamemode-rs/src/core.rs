//! Game Mode core engine (1:1 port of `core.py`).
//!
//! Responsibilities:
//! - XDG paths (`$XDG_RUNTIME_DIR/nfua/gamemode/state.json`, `~/.config/nfua/gamemode/settings.json`,
//!   `~/.local/state/nfua/gamemode/modes.log`, `~/.local/share/nfua/gamemode/logs`) + test fence.
//! - Automation / harness safety gate (`may_act()`), `NFUA_GAMEMODE_TEST_ROOT` descendant fencing.
//! - Process scanning with stat-only steady cache (`YOUNG_S = 10s`), game detection (Steam/Proton,
//!   Wine, Heroic, Lutris, native, `--run` marker, optional allowlist/blocklist), helper filtering,
//!   and lingering launcher expiry (`active_game_pids`).
//! - Per-app tiers (Freeze via cgroup unit or SIGSTOP, Lower via low CPUs + `CPUWeight=idle`, Leave).
//! - CPU topology split & exact rollback (`split_now` / `unsplit` with P0-4 inherited-mask guard).
//! - Strict enforcement on every tick (drifted masks re-pinned, `re_enforced`), reversible-only
//!   nice tuning (`renice_now` / `restore_nices`) and `--status` enforcement telemetry.
//! - AUD-84 crash-safe pre-freeze persistence + fsync + missing/corrupt state recovery.
//! - Mode journal (`modes.log`, `mode_at`, `mode_between`), `--run` refcounting, reminders,
//!   and `nfua-syscheck --preflight --json` advisory hook.

use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::protected;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::x11_probe::WindowMap;
use crate::{feedback, focus, freezer, jobs, mangolog, sys, tiers, topo, x11_probe};

pub const APP: &str = "nfua-gamemode";
pub const ID: &str = "gamemode";
#[allow(dead_code)]
pub const PACKAGED_COMMAND: &str = "/usr/bin/nfua-gamemode";

pub const YOUNG_S: f64 = 10.0;
pub const FULL_EVERY: u64 = 15;
pub const NO_WINDOW_GRACE_S: f64 = 600.0;
pub const IDLE_AFTER_WINDOW_S: f64 = 15.0;
pub const IDLE_NO_WINDOW_S: f64 = 120.0;
pub const ACTIVE_CPU_RATIO: f64 = 0.02;
pub const WINDOW_POLL_S: f64 = 10.0;

pub const KEEP_COMM: &[&str] = &[
    "steam",
    "steamwebhelper",
    "reaper",
    "pressure-vessel",
    "steam-runtime-l",
    "srt-bwrap",
    "Xorg",
    "X",
    "xfwm4",
    "xfce4-session",
    "xfsettingsd",
    "xfdesktop",
    "xfconfd",
    "xfce4-panel",
    "xfce4-notifyd",
    "xfce4-settings-",
    "xfce4-power-man",
    "pipewire",
    "pipewire-pulse",
    "wireplumber",
    "pulseaudio",
    "dbus-daemon",
    "dbus-broker",
    "systemd",
    "gnome-keyring-d",
    "at-spi-bus-laun",
    "at-spi2-registr",
    "xdg-desktop-por",
    "xdg-document-po",
    "xdg-permission-",
    "gamescope",
    "gamemoded",
    "edge-grab",
    "snip-print-watc",
    "xsecurelock",
];

pub const KEEP_ARGV: &[&str] = &[
    "/.steam/",
    "/.local/share/Steam/",
    "pressure-vessel",
    "steam-runtime",
    "steamrt",
];

pub const KEEP_COMM_PREFIX: &[&str] = &["srt-", "pv-", "steam"];

pub const GAME_HELPER_COMM: &[&str] = &[
    "wineserver",
    "wineboot.exe",
    "services.exe",
    "winedevice.exe",
    "plugplay.exe",
    "svchost.exe",
    "rpcss.exe",
    "explorer.exe",
    "conhost.exe",
    "tabtip.exe",
    "crashreporter",
    "crashpad_handler",
    "breakpad",
    "bugsplat",
    "wine-crash",
];

pub const AUDIO_EXEMPT: &[&str] = &["pipewire", "pipewire-pulse", "wireplumber"];

/// Voice/audio/streaming apps exempt from `BG_NICE=10` (nice 10 maps them to
/// `CLASS_BATCH_BG` under `nfua-sched`).
pub const VOICE_AUDIO_NICE_EXEMPT: &[&str] = &[
    "discord",
    "vesktop",
    "mumble",
    "obs",
    "easyeffects",
];

pub const VOICE_AUDIO_NICE_EXEMPT_PREFIX: &[&str] = &["discord", "vesktop", "teamspeak"];

const INTERPRETERS: &[&str] = &[
    "python", "perl", "ruby", "node", "bash", "sh", "dash", "java", "lua",
];

pub static STAT_READS: AtomicU64 = AtomicU64::new(0);
pub static STAT_AFFINITY: AtomicU64 = AtomicU64::new(0);

// ------------------------------------------------------------------ time

pub fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// ------------------------------------------------------------------ safety & fence

pub fn test_root() -> Option<u32> {
    env::var("NFUA_GAMEMODE_TEST_ROOT")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&p| p > 0)
}

pub fn in_harness() -> bool {
    ["NFUA_TEST_NO_ROOT", "NFUA_TEST_SUDO_SHIM", "NFUA_HARNESS"]
        .iter()
        .any(|k| env::var(k).map(|v| !v.is_empty()).unwrap_or(false))
}

/// True when running inside an agent / automation session (mirrors `nfua_common.automation`;
/// built-in prefixes are hashed in `agent_gate`, extra plain ones come from `automation.txt`).
pub fn agent_session() -> bool {
    if env::var("NFUA_AUTOMATION")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
    {
        return true;
    }
    if nfua_common_rs::agent_gate::current_env_is_agent() {
        return true;
    }
    let mut prefixes: Vec<String> = Vec::new();
    let mut candidates = Vec::new();
    if let Ok(over) = env::var("NFUA_AUTOMATION_FILE") {
        if !over.is_empty() {
            candidates.push(PathBuf::from(over));
        }
    }
    candidates.push(PathBuf::from("/usr/share/nfua/automation.txt"));
    for cand in candidates {
        if let Ok(text) = fs::read_to_string(&cand) {
            for line in text.lines() {
                let body = line.split('#').next().unwrap_or("").trim();
                if let Some(rest) = body.strip_prefix("prefix ") {
                    let p = rest.trim();
                    if !p.is_empty() && !prefixes.iter().any(|x| x == p) {
                        prefixes.push(p.to_string());
                    }
                }
            }
            break;
        }
    }
    env::vars().any(|(k, v)| !v.is_empty() && prefixes.iter().any(|p| k.starts_with(p.as_str())))
}

/// True when live actions are permitted (real user session, or test fenced by `NFUA_GAMEMODE_TEST_ROOT`).
pub fn may_act() -> bool {
    if test_root().is_some() {
        return true;
    }
    !agent_session() && !in_harness()
}

pub fn test_env() -> bool {
    if test_root().is_some() || in_harness() {
        return true;
    }
    let real_home = fs::canonicalize(sys::passwd_home()).unwrap_or_else(|_| sys::passwd_home());
    let env_home = env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| real_home.clone());
    let cur_home = fs::canonicalize(&env_home).unwrap_or(env_home);
    cur_home != real_home
}

fn canonical_approx(p: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(p) {
        return c;
    }
    let mut parts = Vec::new();
    let mut cur = p.to_path_buf();
    while !cur.exists() {
        if let Some(name) = cur.file_name() {
            parts.push(name.to_os_string());
        }
        if !cur.pop() {
            break;
        }
    }
    let mut base = fs::canonicalize(&cur).unwrap_or(cur);
    for part in parts.into_iter().rev() {
        base.push(part);
    }
    base
}

fn path_within(path: &Path, root: &Path) -> bool {
    let p = canonical_approx(path);
    let r = canonical_approx(root);
    p == r || p.starts_with(&r)
}

/// In a test environment, refuse any path inside the real home folder unless inside an allowed sandbox.
pub fn fence(path: PathBuf) -> PathBuf {
    if !test_env() {
        return path;
    }
    let real = sys::passwd_home();
    let mut allowed: Vec<PathBuf> = Vec::new();
    for var in [
        "XDG_RUNTIME_DIR",
        "W",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
    ] {
        if let Ok(v) = env::var(var) {
            if !v.is_empty() {
                let pb = PathBuf::from(v);
                if !path_within(&pb, &real) {
                    allowed.push(pb);
                }
            }
        }
    }
    if let Ok(h) = env::var("HOME") {
        if !h.is_empty() {
            let pb = PathBuf::from(h);
            if canonical_approx(&pb) != canonical_approx(&real) {
                allowed.push(pb);
            }
        }
    }
    if allowed.iter().any(|a| path_within(&path, a)) {
        return path;
    }
    if path_within(&path, &real) || allowed.is_empty() {
        panic!("{APP}: a test must not use the real folder {}", path.display());
    }
    path
}

// ------------------------------------------------------------------ paths

fn app_dir(kind: XdgKind) -> PathBuf {
    let raw = paths::app_dir(kind, ID).expect("valid app id");
    let d = fence(raw);
    let _ = paths::create_dir_0700(&d);
    d
}

pub fn runtime_dir() -> PathBuf {
    app_dir(XdgKind::Runtime)
}

pub fn state_dir() -> PathBuf {
    app_dir(XdgKind::State)
}

pub fn data_dir() -> PathBuf {
    app_dir(XdgKind::Data)
}

pub fn config_dir() -> PathBuf {
    app_dir(XdgKind::Config)
}

pub fn logs_dir() -> PathBuf {
    let d = if let Ok(v) = env::var("NFUA_GAMEMODE_LOGS") {
        if !v.is_empty() {
            fence(PathBuf::from(v))
        } else {
            data_dir().join("logs")
        }
    } else {
        data_dir().join("logs")
    };
    let _ = fs::create_dir_all(&d);
    d
}

pub fn state_path() -> PathBuf {
    runtime_dir().join("state.json")
}

pub fn sched_path() -> PathBuf {
    runtime_dir().join("sched.json")
}

pub fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn modes_path() -> PathBuf {
    state_dir().join("modes.log")
}

pub fn lock_file_path() -> PathBuf {
    runtime_dir().join("lock")
}

pub fn launcher_path() -> String {
    if test_env() {
        let own = paths::home_dir().join(".local").join("bin").join(APP);
        if own.exists() {
            return own.to_string_lossy().to_string();
        }
    }
    paths::resolve_applet_bin(APP).to_string_lossy().into_owned()
}

// ------------------------------------------------------------------ settings

pub fn default_settings() -> Value {
    json!({
        "cpu_mode": "auto",
        "manual_game": {},
        "tiers": {},
        "stop_with_game": true,
        "off_on_lock": true,
        "remind_after_min": 60,
        "auto_on": false,
        "bench": Value::Null,
        "osd": true,
        "focus_assist": true,
        "auto_focus_dnd": true,
        "auto_pause_wallpaper": true,
        "cgroup_freeze": freezer::DEFAULT_ENABLED,
        "disable_compositor": true,
        "cpu_performance_governor": true,
        "process_nice": -10,
        "mangohud_preset": "compact",
        "jobs": {"timers": [], "search": false, "qbittorrent": false},
    })
}

pub const CPU_MODE_HELP: &str =
    "CPUs for the game: auto (by the CPU's layout), manual (your CPU map), off (no split)";
pub const AUTO_FOCUS_DND_HELP: &str =
    "Automatically toggle Action Center Focus Mode for active games and fullscreen creator apps";
pub const AUTO_PAUSE_WALLPAPER_HELP: &str =
    "Pause animated desktop live wallpaper while Focus Mode is active";
pub const CGROUP_FREEZE_HELP: &str =
    "Freeze non-essential background user cgroups (cgroup v2) while a game is active";

pub fn read_settings() -> Value {
    let raw_val: Value = fs::read_to_string(settings_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    let d = raw_val.as_object();

    let mut out = default_settings();
    let out_obj = out.as_object_mut().unwrap();
    let default_keys: Vec<String> = out_obj.keys().cloned().collect();

    if let Some(dm) = d {
        for k in &default_keys {
            if let Some(v) = dm.get(k) {
                out_obj.insert(k.clone(), v.clone());
            }
        }
        // Optional user allowlist/blocklist and custom cgroup freeze lists preserved when configured
        for extra in [
            "game_allowlist",
            "game_blocklist",
            "cgroup_freeze_allowlist",
            "cgroup_freeze_denylist",
            "custom_freeze_allowlist",
            "custom_freeze_denylist",
        ] {
            if let Some(v) = dm.get(extra) {
                if v.is_array() {
                    out_obj.insert(extra.to_string(), v.clone());
                }
            }
        }
        // Migrate legacy ticked/unticked into tiers
        let mut t_map: Map<String, Value> = out_obj
            .get("tiers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(arr) = dm.get("ticked").and_then(Value::as_array) {
            for k in arr.iter().filter_map(Value::as_str) {
                t_map
                    .entry(k.to_string())
                    .or_insert_with(|| json!(tiers::FREEZE));
            }
        }
        if let Some(arr) = dm.get("unticked").and_then(Value::as_array) {
            for k in arr.iter().filter_map(Value::as_str) {
                t_map
                    .entry(k.to_string())
                    .or_insert_with(|| json!(tiers::LEAVE));
            }
        }
        t_map.retain(|_, v| v.as_str().map(|s| tiers::TIERS.contains(&s)).unwrap_or(false));
        out_obj.insert("tiers".into(), Value::Object(t_map));

        // Legacy {"split": false} without cpu_mode -> cpu_mode = "off"
        if !dm.contains_key("cpu_mode") && dm.get("split").and_then(Value::as_bool) == Some(false) {
            out_obj.insert("cpu_mode".into(), json!("off"));
        }
    }

    let cm = out_obj
        .get("cpu_mode")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    if !topo::MODES.contains(&cm) {
        out_obj.insert("cpu_mode".into(), json!("auto"));
    }
    out
}

pub fn write_settings(d: &Value) {
    let mut merged = default_settings();
    if let (Some(dst), Some(src)) = (merged.as_object_mut(), d.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let p = settings_path();
    let bytes = serde_json::to_string_pretty(&merged).unwrap_or_else(|_| "{}".into());
    let _ = sys::write_atomic_fsync(&p, bytes.as_bytes());
}

fn parse_bool_word(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

pub fn get_setting(key: &str) -> Result<Value, String> {
    let s = read_settings();
    match key {
        "cpu_mode" => Ok(s.get("cpu_mode").cloned().unwrap_or_else(|| json!("auto"))),
        "auto_focus_dnd" | "auto_pause_wallpaper" => {
            Ok(s.get(key).cloned().unwrap_or(Value::Bool(true)))
        }
        "cgroup_freeze" => {
            Ok(s.get(key).cloned().unwrap_or(Value::Bool(freezer::DEFAULT_ENABLED)))
        }
        _ => Err(format!("unknown setting {key}")),
    }
}

pub fn set_setting(key: &str, value: &str) -> Result<String, String> {
    let mut d = read_settings();
    match key {
        "cpu_mode" => {
            if !topo::MODES.contains(&value) {
                return Err(format!("{key}: one of {}", topo::MODES.join(", ")));
            }
            if let Some(obj) = d.as_object_mut() {
                obj.insert(key.to_string(), json!(value));
            }
            write_settings(&d);
            if read_state().get("on").and_then(Value::as_bool).unwrap_or(false) {
                Ok(i18n::tr("Game Mode is on: the new CPU choice applies the next time it turns on").into())
            } else {
                Ok(i18n::tr("applies when Game Mode turns on").into())
            }
        }
        "auto_focus_dnd" | "auto_pause_wallpaper" => {
            let b = parse_bool_word(value)
                .ok_or_else(|| format!("{key}: expected true or false"))?;
            if let Some(obj) = d.as_object_mut() {
                obj.insert(key.to_string(), json!(b));
            }
            write_settings(&d);
            Ok(i18n::tr("saved").into())
        }
        "cgroup_freeze" => {
            let b = parse_bool_word(value)
                .ok_or_else(|| format!("{key}: expected true or false"))?;
            let _lk = sys::FileLock::lock_blocking(&lock_file_path());
            let mut d = read_settings();
            if let Some(obj) = d.as_object_mut() {
                obj.insert(key.to_string(), json!(b));
            }
            write_settings(&d);
            if !b {
                let _ = freezer::thaw_default_ledger();
            }
            Ok(i18n::tr("saved").into())
        }
        _ => Err(format!("unknown setting {key}")),
    }
}

/// True when `nfua-sched` is actively loaded as the kernel `sched_ext` scheduler.
/// Honors `NFUA_GAMEMODE_TEST_SCHED_EXT=0|1` so unit/integration tests stay deterministic.
pub fn is_nfua_sched_active() -> bool {
    if let Ok(over) = env::var("NFUA_GAMEMODE_TEST_SCHED_EXT") {
        match over.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" => return true,
            "0" | "false" | "off" => return false,
            _ => {}
        }
    }
    let state = fs::read_to_string("/sys/kernel/sched_ext/state")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if state != "enabled" {
        return false;
    }
    let ops = fs::read_to_string("/sys/kernel/sched_ext/root/ops")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    ops == "nfua_sched"
}

pub fn sched_ext_delegated_with(settings: &Value, sched_active: bool) -> bool {
    let mode = settings
        .get("cpu_mode")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    mode == "auto" && sched_active
}

pub fn sched_ext_delegated_for(settings: &Value) -> bool {
    sched_ext_delegated_with(settings, is_nfua_sched_active())
}

pub fn cpu_choice(settings: Option<&Value>) -> topo::Topology {
    let owned;
    let s = match settings {
        Some(v) => v,
        None => {
            owned = read_settings();
            &owned
        }
    };
    topo::choose(s, Some(sys::num_cpus()), None)
}

/// Key under `manual_game` that [`cpu_choice`] reads for this machine (`"<model>|<cpus>"`).
/// Writers of the manual CPU map must use it, or the map is silently ignored.
pub fn manual_key() -> String {
    cpu_layout().machine_key()
}

/// The CPU layout [`cpu_choice`] works on (cores = sibling-thread groups).
pub fn cpu_layout() -> topo::Layout {
    topo::Layout::read(Some(sys::num_cpus()))
}

// ------------------------------------------------------------------ preflight hook

fn syscheck_cmd() -> Option<PathBuf> {
    if let Ok(over) = env::var("NFUA_GAMEMODE_SYSCHECK") {
        let t = over.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join("nfua-syscheck");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let usr = PathBuf::from("/usr/bin/nfua-syscheck");
    if usr.is_file() {
        return Some(usr);
    }
    None
}

/// Fast (<= 0.22s) System Check preflight advisory hook. Clean fallback if absent/slow.
pub fn preflight(timeout: Duration) -> Option<Value> {
    let cmd = syscheck_cmd()?;
    let mut child = Command::new(&cmd)
        .args(["--preflight", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                if !st.success() {
                    return None;
                }
                let out = child.wait_with_output().ok()?;
                let text = String::from_utf8_lossy(&out.stdout);
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return None;
                }
                let v: Value = serde_json::from_str(trimmed).ok()?;
                return if v.is_object() { Some(v) } else { None };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

// ------------------------------------------------------------------ processes

#[derive(Debug, Clone)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub comm: String,
    pub argv: Vec<String>,
    pub exe: String,
    pub state: char,
    pub game: bool,
    pub jiffies: u64,
    pub start_ticks: String,
}

fn read_text(path: &str) -> Option<String> {
    STAT_READS.fetch_add(1, Ordering::Relaxed);
    fs::read_to_string(path).ok()
}

fn read_bytes(path: &str) -> Option<Vec<u8>> {
    STAT_READS.fetch_add(1, Ordering::Relaxed);
    fs::read(path).ok()
}

/// Launcher / runtime markers that only a game process carries: one of these
/// alone makes a process a game. `(name, rule)`: rule `Some` = the value must be
/// exactly that, `None` = any value except empty / "0".
const GAME_ENV_STRONG: &[(&str, Option<&str>)] = &[
    ("SteamGameId", None),
    ("SteamAppId", None),
    ("STEAM_COMPAT_APP_ID", None),
    ("STEAM_COMPAT_DATA_PATH", None),
    ("WINEPREFIX", None),
    ("NFUA_GAMEMODE_GAME", Some("1")),
    ("HEROIC_APP_NAME", None),
    ("LUTRIS_GAME_UUID", None),
    ("UMU_ID", None),
    ("PROTON_VERB", None),
];

/// Graphics / Wine tuning variables a user may also export session-wide. They
/// count only when this daemon's own environment does not carry the same
/// `NAME=value` (else every desktop app would turn into a "game").
const GAME_ENV_WEAK: &[(&str, Option<&str>)] = &[
    ("DXVK_STATE_CACHE_PATH", None),
    ("VKD3D_CONFIG", None),
    ("GAMEMODERUNEXEC", None),
    ("WINEFSYNC", None),
    ("WINEESYNC", None),
    ("WINELOADER", None),
    ("PROTON_LOG", None),
    ("MANGOHUD", Some("1")),
];

fn env_rule_hit(item: &[u8], rules: &[(&str, Option<&str>)]) -> bool {
    let Some(eq) = item.iter().position(|&b| b == b'=') else {
        return false;
    };
    let (name, val) = (&item[..eq], &item[eq + 1..]);
    rules.iter().any(|(n, rule)| {
        n.as_bytes() == name
            && match rule {
                Some(exact) => val == exact.as_bytes(),
                None => !val.is_empty() && val != b"0",
            }
    })
}

/// The weak game markers present in this process's own environment.
pub fn own_env_baseline() -> BTreeSet<Vec<u8>> {
    env::vars_os()
        .filter_map(|(k, v)| {
            let mut item = k.as_encoded_bytes().to_vec();
            item.push(b'=');
            item.extend_from_slice(v.as_encoded_bytes());
            env_rule_hit(&item, GAME_ENV_WEAK).then_some(item)
        })
        .collect()
}

/// Game check on a raw `/proc/<pid>/environ` (NUL-separated) with no baseline.
#[cfg_attr(not(test), allow(dead_code))]
pub fn is_game_env(env_bytes: &[u8]) -> bool {
    is_game_env_with(env_bytes, &BTreeSet::new())
}

/// Game check with a baseline: weak markers equal to one in `baseline` are ignored.
pub fn is_game_env_with(env_bytes: &[u8], baseline: &BTreeSet<Vec<u8>>) -> bool {
    env_bytes.split(|&b| b == 0).any(|item| {
        env_rule_hit(item, GAME_ENV_STRONG)
            || (env_rule_hit(item, GAME_ENV_WEAK) && !baseline.contains(item))
    })
}

/// Windows programs that run next to a game but are not the game: Wine system
/// processes, store clients, launchers and crash reporters (lower-case file names).
pub const EXE_NOT_GAME: &[&str] = &[
    "wineserver",
    "wineboot.exe",
    "services.exe",
    "winedevice.exe",
    "plugplay.exe",
    "svchost.exe",
    "rpcss.exe",
    "explorer.exe",
    "tabtip.exe",
    "conhost.exe",
    "start.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "steamerrorreporter.exe",
    "epicgameslauncher.exe",
    "epicwebhelper.exe",
    "battle.net.exe",
    "agent.exe",
    "launcher.exe",
    "crashhandler.exe",
    "crashpad_handler.exe",
    "crashreporter.exe",
    "unitycrashhandler64.exe",
    "unitycrashhandler32.exe",
    "winemenubuilder.exe",
    "rundll32.exe",
    "cmd.exe",
    "regedit.exe",
    "msiexec.exe",
    "iexplore.exe",
];

fn exe_base(arg: &str) -> String {
    let norm = arg.replace('\\', "/");
    Path::new(&norm)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// A Windows game binary run through Wine / Proton: `argv[0]` (or `comm`) ends in
/// `.exe` and is not one of the helpers in [`EXE_NOT_GAME`] / [`is_game_helper`].
pub fn is_game_exe(comm: &str, argv: &[String]) -> bool {
    let a0 = argv.first().map(|a| exe_base(a)).unwrap_or_default();
    let c = comm.trim().to_ascii_lowercase();
    let name = if a0.ends_with(".exe") {
        a0
    } else if c.ends_with(".exe") {
        c
    } else {
        return false;
    };
    if name.len() <= 4 || EXE_NOT_GAME.contains(&name.as_str()) {
        return false;
    }
    // Installers, updaters, launchers and crash reporters are never the game.
    if ["setup", "install", "unins", "redist", "vc_redist", "dxsetup"]
        .iter()
        .any(|w| name.starts_with(w))
        || ["launcher", "crash", "updater", "helper", "reporter"]
            .iter()
            .any(|w| name.contains(w))
    {
        return false;
    }
    !is_game_helper(comm, argv)
}

/// The full game decision for one process (blocklist always wins).
pub fn detect_game(
    comm: &str,
    argv: &[String],
    exe: &str,
    env_bytes: &[u8],
    lists: (&[String], &[String]),
    baseline: &BTreeSet<Vec<u8>>,
) -> bool {
    let (allowlist, blocklist) = lists;
    if match_list_entry(comm, argv, exe, blocklist) {
        return false;
    }
    comm == "cs2"
        || match_list_entry(comm, argv, exe, allowlist)
        || is_game_env_with(env_bytes, baseline)
        || is_game_exe(comm, argv)
}

pub fn is_game_helper(comm: &str, argv: &[String]) -> bool {
    let c = comm.trim().to_ascii_lowercase();
    if GAME_HELPER_COMM
        .iter()
        .any(|&h| h == c || (h.len() > 15 && &h[..15] == c.as_str()))
    {
        return true;
    }
    if let Some(a0) = argv.first() {
        let norm = a0.replace('\\', "/");
        let base = Path::new(&norm)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let no_exe = base.strip_suffix(".exe").unwrap_or(&base);
        if GAME_HELPER_COMM
            .iter()
            .any(|&h| h == base || h == no_exe)
        {
            return true;
        }
    }
    false
}

fn match_list_entry(comm: &str, argv: &[String], exe: &str, list: &[String]) -> bool {
    if list.is_empty() {
        return false;
    }
    let cl = comm.to_ascii_lowercase();
    let exe_base = Path::new(exe)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let a0_base = argv
        .first()
        .map(|s| {
            let norm = s.replace('\\', "/");
            Path::new(&norm)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    for entry in list {
        let el = entry.trim().to_ascii_lowercase();
        if el.is_empty() {
            continue;
        }
        if cl == el || exe_base == el || a0_base == el {
            return true;
        }
    }
    false
}

pub fn settings_game_lists() -> (Vec<String>, Vec<String>) {
    let s = read_settings();
    let get_vec = |k: &str| -> Vec<String> {
        s.get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    (get_vec("game_allowlist"), get_vec("game_blocklist"))
}

struct ProcCache {
    entries: HashMap<u32, (String, Proc)>,
    tids: HashMap<u32, BTreeSet<u32>>,
}

static PCACHE: Mutex<Option<ProcCache>> = Mutex::new(None);

fn with_pcache<R>(f: impl FnOnce(&mut ProcCache) -> R) -> R {
    let mut g = PCACHE.lock().unwrap();
    let c = g.get_or_insert_with(|| ProcCache {
        entries: HashMap::new(),
        tids: HashMap::new(),
    });
    f(c)
}

fn parse_stat_line(stat: &str) -> Option<(char, u32, u64, String)> {
    let rp = stat.rfind(')')?;
    let rest: Vec<&str> = stat[rp + 2..].split_whitespace().collect();
    if rest.len() <= 19 {
        return None;
    }
    let st = rest[0].chars().next()?;
    let ppid = rest[1].parse::<u32>().ok()?;
    let utime = rest[11].parse::<u64>().ok()?;
    let stime = rest[12].parse::<u64>().ok()?;
    let start = rest[19].to_string();
    Some((st, ppid, utime + stime, start))
}

pub fn proc_state_and_start(pid: u32) -> (Option<char>, Option<String>) {
    let Some(st) = read_text(&format!("/proc/{pid}/stat")) else {
        return (None, None);
    };
    match parse_stat_line(&st) {
        Some((ch, _, _, start)) => (Some(ch), Some(start)),
        None => (None, None),
    }
}

pub fn processes(cached: bool) -> BTreeMap<u32, Proc> {
    let uid = sys::real_uid();
    let mut out = BTreeMap::new();
    let mut live = BTreeSet::new();
    let (allowlist, blocklist) = settings_game_lists();
    let baseline = own_env_baseline();

    let young_ticks: f64 = if cached {
        let up = read_text("/proc/uptime")
            .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
            .unwrap_or(0.0);
        (up - YOUNG_S) * sys::clk_tck()
    } else {
        f64::INFINITY
    };

    let Ok(rd) = fs::read_dir("/proc") else {
        return out;
    };

    // Pass 1: collect stat metadata for UID-owned processes (1 read per process)
    let mut stat_rows: Vec<(u32, char, u32, u64, String)> = Vec::new();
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
        let Some(stat) = read_text(&format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((st, ppid, jiffies, start)) = parse_stat_line(&stat) else {
            continue;
        };
        live.insert(pid);
        stat_rows.push((pid, st, ppid, jiffies, start));
    }

    // If NFUA_GAMEMODE_TEST_ROOT is set, prune to descendants BEFORE reading comm/cmdline/exe/environ
    if let Some(root) = test_root() {
        let ppid_map: HashMap<u32, u32> = stat_rows.iter().map(|&(p, _, pp, _, _)| (p, pp)).collect();
        stat_rows.retain(|&(p, _, _, _, _)| {
            if p == root {
                return false;
            }
            let mut cur = p;
            let mut seen = 0;
            while let Some(&pp) = ppid_map.get(&cur) {
                if seen >= 512 {
                    break;
                }
                if pp == root {
                    return true;
                }
                cur = pp;
                seen += 1;
            }
            false
        });
    }

    // Pass 2: hydrate only cache-missed / young / fenced processes
    for (pid, st, ppid, jiffies, start) in stat_rows {
        if cached {
            let start_num = start.parse::<f64>().ok();
            let hit = with_pcache(|c| {
                if let Some((cached_start, cached_proc)) = c.entries.get_mut(&pid) {
                    if *cached_start == start && start_num.map(|n| n < young_ticks).unwrap_or(false)
                    {
                        cached_proc.state = st;
                        cached_proc.ppid = ppid;
                        cached_proc.jiffies = jiffies;
                        return Some(cached_proc.clone());
                    }
                }
                None
            });
            if let Some(p) = hit {
                out.insert(pid, p);
                continue;
            }
        }

        let comm = read_text(&format!("/proc/{pid}/comm"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let raw_cmd = read_bytes(&format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let argv: Vec<String> = raw_cmd
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let exe = fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let env_raw = read_bytes(&format!("/proc/{pid}/environ")).unwrap_or_default();
        let game = detect_game(
            &comm,
            &argv,
            &exe,
            &env_raw,
            (&allowlist, &blocklist),
            &baseline,
        );

        let proc_info = Proc {
            pid,
            ppid,
            comm,
            argv,
            exe,
            state: st,
            game,
            jiffies,
            start_ticks: start.clone(),
        };
        if cached {
            with_pcache(|c| {
                c.entries.insert(pid, (start, proc_info.clone()));
                c.tids.remove(&pid);
            });
        }
        out.insert(pid, proc_info);
    }

    if cached {
        with_pcache(|c| {
            c.entries.retain(|p, _| live.contains(p));
            c.tids.retain(|p, _| live.contains(p));
        });
    }
    out
}

pub fn children_map(procs: &BTreeMap<u32, Proc>) -> HashMap<u32, Vec<u32>> {
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in procs.values() {
        kids.entry(p.ppid).or_default().push(p.pid);
    }
    kids
}

pub fn tree(pid: u32, kids: &HashMap<u32, Vec<u32>>) -> Vec<u32> {
    let mut out = Vec::new();
    let mut todo = vec![pid];
    while let Some(p) = todo.pop() {
        out.push(p);
        if let Some(ch) = kids.get(&p) {
            todo.extend(ch.iter().copied());
        }
    }
    out
}

fn game_roots(procs: &BTreeMap<u32, Proc>, kids: &HashMap<u32, Vec<u32>>) -> Vec<(u32, Vec<u32>)> {
    let mut roots = Vec::new();
    for p in procs.values() {
        if !p.game {
            continue;
        }
        let mut anc = procs.get(&p.ppid);
        let mut is_sub = false;
        let mut seen = 0;
        while let Some(a) = anc {
            if seen >= 512 {
                break;
            }
            if a.game {
                is_sub = true;
                break;
            }
            anc = procs.get(&a.ppid);
            seen += 1;
        }
        if is_sub {
            continue;
        }
        let t = tree(p.pid, kids);
        let has_real = t.iter().any(|x| {
            procs
                .get(x)
                .map(|pr| pr.game && !is_game_helper(&pr.comm, &pr.argv))
                .unwrap_or(false)
        });
        if has_real {
            roots.push((p.pid, t));
        }
    }
    roots
}

pub fn game_pids(procs: Option<&BTreeMap<u32, Proc>>) -> BTreeSet<u32> {
    let owned;
    let pr = match procs {
        Some(p) => p,
        None => {
            owned = processes(false);
            &owned
        }
    };
    let kids = children_map(pr);
    let mut out = BTreeSet::new();
    for (_, t) in game_roots(pr, &kids) {
        out.extend(t);
    }
    out
}

#[derive(Debug, Clone)]
struct TreeWatchInfo {
    first_seen: f64,
    had_window: bool,
    last_window: Option<f64>,
    last_cpu: f64,
    prev_jiffies: u64,
    prev_t: f64,
}

#[derive(Default)]
struct GameWatchState {
    trees: HashMap<(u32, String), TreeWatchInfo>,
    wins: WindowMap,
    win_at: f64,
    roots: BTreeSet<(u32, String)>,
}

static GAME_WATCH: Mutex<Option<GameWatchState>> = Mutex::new(None);

#[cfg(test)]
pub fn clear_game_watch() {
    if let Ok(mut g) = GAME_WATCH.lock() {
        *g = None;
    }
}

pub fn active_game_pids(
    procs: &BTreeMap<u32, Proc>,
    wins_override: Option<&WindowMap>,
    now: f64,
) -> (BTreeSet<u32>, bool, bool) {
    let kids = children_map(procs);
    let roots = game_roots(procs, &kids);
    let mut guard = GAME_WATCH.lock().unwrap();
    let gw = guard.get_or_insert_with(GameWatchState::default);

    if roots.is_empty() {
        gw.trees.clear();
        gw.roots.clear();
        return (BTreeSet::new(), false, false);
    }

    let root_keys: BTreeSet<(u32, String)> = roots
        .iter()
        .map(|(r, _)| {
            let sk = procs
                .get(r)
                .map(|p| p.start_ticks.clone())
                .unwrap_or_default();
            (*r, sk)
        })
        .collect();

    let wins: WindowMap = match wins_override {
        Some(w) => {
            gw.roots = root_keys;
            w.clone()
        }
        None => {
            if now - gw.win_at >= WINDOW_POLL_S || root_keys != gw.roots {
                gw.wins = x11_probe::window_pids();
                gw.win_at = now;
                gw.roots = root_keys;
            }
            gw.wins.clone()
        }
    };

    let hz = sys::clk_tck();
    let mut active = BTreeSet::new();
    let mut any_win = false;
    let mut any_cpu = false;
    let mut live_keys = BTreeSet::new();

    for (root_pid, t) in roots {
        let sk = procs
            .get(&root_pid)
            .map(|p| p.start_ticks.clone())
            .unwrap_or_default();
        let key = (root_pid, sk);
        live_keys.insert(key.clone());

        let real_pids: Vec<u32> = t
            .iter()
            .copied()
            .filter(|x| {
                procs
                    .get(x)
                    .map(|p| !is_game_helper(&p.comm, &p.argv))
                    .unwrap_or(false)
            })
            .collect();
        let has_win = real_pids.iter().any(|p| wins.contains_key(p));
        let jiffies: u64 = real_pids
            .iter()
            .filter_map(|x| procs.get(x).map(|p| p.jiffies))
            .sum();

        let mut cpu_busy = false;
        let info = gw.trees.entry(key).or_insert_with(|| {
            cpu_busy = jiffies > 0;
            TreeWatchInfo {
                first_seen: now,
                had_window: has_win,
                last_window: if has_win { Some(now) } else { None },
                last_cpu: now,
                prev_jiffies: jiffies,
                prev_t: now,
            }
        });
        if info.first_seen != now || info.prev_t != now {
            let dt = now - info.prev_t;
            if dt >= 0.5 {
                if jiffies >= info.prev_jiffies {
                    let dj = (jiffies - info.prev_jiffies) as f64;
                    if (dj / (hz * dt)) >= ACTIVE_CPU_RATIO {
                        info.last_cpu = now;
                        cpu_busy = true;
                    }
                }
                info.prev_jiffies = jiffies;
                info.prev_t = now;
            } else if now - info.last_cpu < 3.0 {
                cpu_busy = true;
            }
            if has_win {
                info.had_window = true;
                info.last_window = Some(now);
            }
        }

        let win_ref = info.last_window.unwrap_or(info.first_seen);
        if !has_win && (now - win_ref) >= NO_WINDOW_GRACE_S {
            continue;
        }
        let tree_active = if has_win {
            true
        } else if info.had_window {
            let anchor = info.last_cpu.max(info.last_window.unwrap_or(info.last_cpu));
            (now - anchor) < IDLE_AFTER_WINDOW_S
        } else {
            (now - info.last_cpu) < IDLE_NO_WINDOW_S
        };
        if tree_active {
            active.extend(t);
            if has_win {
                any_win = true;
            }
            if cpu_busy {
                any_cpu = true;
            }
        }
    }

    gw.trees.retain(|k, _| live_keys.contains(k));
    (active, any_win, any_cpu)
}

// ------------------------------------------------------------------ protected / kept

pub fn never_pinned(p: &Proc) -> bool {
    if AUDIO_EXEMPT.contains(&p.comm.as_str()) {
        return true;
    }
    if let Some(base) = Path::new(&p.exe).file_name().and_then(|s| s.to_str()) {
        if AUDIO_EXEMPT.contains(&base) {
            return true;
        }
    }
    protected::classify_by_names(p.pid, &p.comm, &p.argv) == protected::Protection::Critical
}

fn matches_voice_audio_name(name: &str) -> bool {
    let l = name.trim().to_ascii_lowercase();
    if l.is_empty() {
        return false;
    }
    AUDIO_EXEMPT.iter().any(|&a| l == a)
        || VOICE_AUDIO_NICE_EXEMPT.iter().any(|&a| l == a)
        || VOICE_AUDIO_NICE_EXEMPT_PREFIX
            .iter()
            .any(|&pre| l.starts_with(pre))
}

/// True for audio/voice/streaming apps that must never be reniced to `BG_NICE` (nice 10).
pub fn nice_exempt_audio_voice(p: &Proc) -> bool {
    if matches_voice_audio_name(&p.comm) {
        return true;
    }
    if let Some(base) = Path::new(&p.exe).file_name().and_then(|s| s.to_str()) {
        if matches_voice_audio_name(base) {
            return true;
        }
    }
    if let Some(a0) = p.argv.first() {
        if let Some(base) = Path::new(a0).file_name().and_then(|s| s.to_str()) {
            if matches_voice_audio_name(base) {
                return true;
            }
        }
    }
    false
}

pub fn shell_program(p: &Proc) -> bool {
    if p.comm.starts_with("nfua-") {
        return true;
    }
    if protected::classify_by_names(p.pid, &p.comm, &p.argv) != protected::Protection::None {
        return true;
    }
    for a in p.argv.iter().take(3).chain(std::iter::once(&p.exe)) {
        if !a.starts_with('/') {
            continue;
        }
        if let Some(base) = Path::new(a).file_name().and_then(|s| s.to_str()) {
            if base.starts_with("nfua-") {
                return true;
            }
        }
    }
    false
}

pub fn kept(p: &Proc) -> bool {
    if p.pid == std::process::id()
        || KEEP_COMM.contains(&p.comm.as_str())
        || p.game
        || KEEP_COMM_PREFIX.iter().any(|pre| p.comm.starts_with(pre))
    {
        return true;
    }
    let joined = format!(
        "{} {}",
        p.argv
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(" "),
        p.exe
    );
    KEEP_ARGV.iter().any(|k| joined.contains(k)) || shell_program(p)
}

// ------------------------------------------------------------------ sound / clipboard busy

pub fn sound_pids() -> BTreeMap<u32, String> {
    let mut out = BTreeMap::new();
    for (kind, why) in [
        ("sink-inputs", i18n::tr("playing sound")),
        ("source-outputs", i18n::tr("using the microphone")),
    ] {
        let Ok(r) = Command::new("pactl")
            .args(["-f", "json", "list", kind])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        if !r.status.success() {
            continue;
        }
        let Ok(Value::Array(items)) = serde_json::from_slice::<Value>(&r.stdout) else {
            continue;
        };
        for it in items {
            if kind == "sink-inputs"
                && it.get("corked").and_then(Value::as_bool).unwrap_or(false)
            {
                continue;
            }
            if let Some(pid_s) = it
                .get("properties")
                .and_then(|p| p.get("application.process.id"))
                .and_then(Value::as_str)
            {
                if let Ok(pid) = pid_s.parse::<u32>() {
                    out.entry(pid).or_insert_with(|| why.to_string());
                }
            }
        }
    }
    out
}

pub fn clipboard_pids() -> BTreeMap<u32, String> {
    x11_probe::clipboard_owner_pids()
        .into_keys()
        .map(|pid| (pid, i18n::tr("holds the clipboard").to_string()))
        .collect()
}

pub fn busy_pids() -> BTreeMap<u32, String> {
    let mut out = clipboard_pids();
    for (pid, why) in sound_pids() {
        out.insert(pid, why);
    }
    out
}

// ------------------------------------------------------------------ apps list

pub fn app_key(p: &Proc) -> String {
    let base = if !p.exe.is_empty() {
        Path::new(&p.exe)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&p.comm)
    } else {
        p.comm.as_str()
    };
    let base = if base.is_empty() {
        p.comm.as_str()
    } else {
        base
    };
    let stem = base
        .trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')
        .trim_end_matches('-');
    if INTERPRETERS.contains(&stem) || base.starts_with("python") {
        if let Some(script) = p.argv.iter().skip(1).find(|a| !a.starts_with('-')) {
            let is_script = script.contains('/')
                || [".py", ".pl", ".js", ".sh", ".rb", ".jar"]
                    .iter()
                    .any(|ext| script.ends_with(ext));
            if is_script {
                let mut name = Path::new(script)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(base)
                    .to_string();
                if matches!(
                    name.as_str(),
                    "run.py" | "main.py" | "__main__.py" | "app.py" | "index.js"
                ) {
                    if let Some(parent) = Path::new(script)
                        .parent()
                        .and_then(|par| par.file_name())
                        .and_then(|s| s.to_str())
                    {
                        if !parent.is_empty() {
                            name = parent.to_string();
                        }
                    }
                }
                let no_ext = Path::new(&name)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(base);
                if !no_ext.is_empty() {
                    return no_ext.to_string();
                }
            }
        }
    }
    base.to_string()
}

pub fn flatpak_id(unit: &str) -> String {
    let Some(rest) = unit.strip_prefix("app-flatpak-") else {
        return String::new();
    };
    let body = rest.rsplit_once('.').map(|(a, _)| a).unwrap_or(rest);
    let mut parts: Vec<&str> = body.split('-').collect();
    while parts
        .last()
        .map(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(false)
    {
        parts.pop();
    }
    parts.join("-")
}

pub fn scope_name(pid: u32) -> String {
    let cg = tiers::cgroup_of(pid);
    let last = cg.trim().rsplit('/').next().unwrap_or("");
    let Some(body) = last.strip_suffix(".scope") else {
        return String::new();
    };
    let stripped = if let Some(s) = body.strip_prefix("app-") {
        s
    } else if let Some(s) = body.strip_prefix("nfua-voice-") {
        s
    } else {
        return String::new();
    };
    let mut parts: Vec<&str> = stripped.split('-').collect();
    while parts
        .last()
        .map(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(false)
    {
        parts.pop();
    }
    let name = parts.join("-");
    if name.starts_with("steam") || name.is_empty() || name == "flatpak" {
        return String::new();
    }
    name
}

fn friendly_name(meta: &tiers::AppMeta, cls: &str, key: &str) -> String {
    let name = meta.name.trim();
    if !name.is_empty() {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("google chrome (") && name.ends_with(')') {
            let tag = name["Google Chrome (".len()..name.len() - 1].trim();
            if !tag.is_empty() {
                let mut chars = tag.chars();
                let titled = match chars.next() {
                    Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str().to_lowercase()),
                    None => String::new(),
                };
                return format!("Chrome {titled}");
            }
            return "Google Chrome".to_string();
        }
        return name.to_string();
    }
    if !cls.is_empty() && cls != key {
        if let Some(last) = cls.rsplit('.').next() {
            if !last.is_empty() {
                return last.to_string();
            }
        }
        return cls.to_string();
    }
    key.to_string()
}

fn busy_reason(pids: &BTreeSet<u32>, busy: &BTreeMap<u32, String>) -> String {
    for p in pids {
        if let Some(why) = busy.get(p) {
            return why.clone();
        }
    }
    String::new()
}

struct AppEntrySpec<'a> {
    idx: &'a tiers::DesktopIndex,
    key: String,
    cls: &'a str,
    pids: BTreeSet<u32>,
    windows: usize,
    busy: &'a BTreeMap<u32, String>,
    procs: &'a BTreeMap<u32, Proc>,
    title: String,
    names: &'a [String],
    background: bool,
}

fn build_app_entry(spec: AppEntrySpec<'_>) -> Value {
    let AppEntrySpec {
        idx,
        key,
        cls,
        pids,
        windows,
        busy,
        procs,
        title,
        names,
        background,
    } = spec;
    let others: Vec<u32> = procs
        .keys()
        .copied()
        .filter(|p| !pids.contains(p))
        .collect();
    let unit = tiers::own_unit(&pids, &others);
    let unit_stem = unit
        .rsplit_once('.')
        .map(|(a, _)| a.to_string())
        .unwrap_or_default();
    let fid = flatpak_id(&unit);
    let mut all_names = names.to_vec();
    if !unit_stem.is_empty() {
        all_names.push(unit_stem);
    }
    if !fid.is_empty() {
        all_names.push(fid);
    }
    let cat = idx.category(&all_names);
    let meta = idx.app_meta(&all_names);
    let display = friendly_name(&meta, cls, &key);
    let default_tier = if cat.is_empty() {
        tiers::LOWER
    } else {
        tiers::LEAVE
    };
    json!({
        "key": key,
        "name": display,
        "icon_name": meta.icon,
        "desktop_id": meta.desktop_id,
        "pids": pids.iter().copied().collect::<Vec<_>>(),
        "windows": windows,
        "title": title,
        "unit": unit,
        "note": cat,
        "default_tier": default_tier,
        "default": false,
        "busy": busy_reason(&pids, busy),
        "background": background,
    })
}

pub fn apps(
    procs: &BTreeMap<u32, Proc>,
    wins_override: Option<&WindowMap>,
    busy_override: Option<&BTreeMap<u32, String>>,
) -> Vec<Value> {
    let wins = match wins_override {
        Some(w) => w.clone(),
        None => x11_probe::window_pids(),
    };
    let kids = children_map(procs);
    let games = game_pids(Some(procs));

    struct Found {
        roots: BTreeSet<u32>,
        windows: Vec<(String, String)>,
    }
    let mut found: BTreeMap<String, Found> = BTreeMap::new();

    for (&wpid, wl) in &wins {
        if !procs.contains_key(&wpid) {
            continue;
        }
        let mut top = wpid;
        loop {
            let p_top = &procs[&top];
            if p_top.exe.is_empty() {
                break;
            }
            let Some(parent) = procs.get(&p_top.ppid) else {
                break;
            };
            if parent.exe == p_top.exe && app_key(parent) == app_key(p_top) {
                top = p_top.ppid;
            } else {
                break;
            }
        }
        let p = &procs[&top];
        if kept(p) || games.contains(&top) {
            continue;
        }
        let mut key = app_key(p);
        let cls = wl
            .iter()
            .find(|(c, _)| !c.is_empty())
            .map(|(c, _)| c.as_str())
            .unwrap_or("");
        if key == "chrome"
            && (cls.to_ascii_lowercase().starts_with("google-chrome")
                || cls.to_ascii_lowercase().starts_with("crx_"))
        {
            key = cls.to_ascii_lowercase();
        }
        let f = found.entry(key).or_insert_with(|| Found {
            roots: BTreeSet::new(),
            windows: Vec::new(),
        });
        f.roots.insert(top);
        f.windows.extend(wl.iter().cloned());
    }

    // Fast path: if no windowed apps and no background-scope candidates exist, skip DesktopIndex & busy_pids()
    let has_any_bg = procs.values().any(|p| !games.contains(&p.pid) && !kept(p) && !scope_name(p.pid).is_empty());
    if found.is_empty() && !has_any_bg {
        return Vec::new();
    }
    let idx = tiers::desktop_index_cached();
    let busy = match busy_override {
        Some(b) => b.clone(),
        None => busy_pids(),
    };

    let mut out: Vec<Value> = Vec::new();
    let mut taken: BTreeSet<u32> = BTreeSet::new();
    let mut unit_to_idx: HashMap<String, usize> = HashMap::new();
    let mut windowed_units: HashMap<String, BTreeSet<usize>> = HashMap::new();
    let mut name_to_idx: HashMap<String, usize> = HashMap::new();

    for (key, a) in found {
        let mut pids = BTreeSet::new();
        for r in &a.roots {
            for x in tree(*r, &kids) {
                if !games.contains(&x) && procs.get(&x).map(|pr| !kept(pr)).unwrap_or(false) {
                    pids.insert(x);
                }
            }
        }
        taken.extend(pids.iter().copied());
        let cls = a
            .windows
            .iter()
            .find(|(c, _)| !c.is_empty())
            .map(|(c, _)| c.as_str())
            .unwrap_or(&key);
        let title = a
            .windows
            .iter()
            .find(|(_, t)| !t.is_empty())
            .map(|(_, t)| t.clone())
            .unwrap_or_default();
        let entry = build_app_entry(AppEntrySpec {
            idx: &idx,
            key: key.clone(),
            cls,
            pids,
            windows: a.windows.len(),
            busy: &busy,
            procs,
            title,
            names: &[cls.to_string(), key.clone()],
            background: false,
        });
        let i = out.len();
        if let Some(u) = entry.get("unit").and_then(Value::as_str) {
            if !u.is_empty() {
                unit_to_idx.insert(u.to_string(), i);
            }
        }
        for r in &a.roots {
            let ru = tiers::unit_of(*r, None);
            if !ru.is_empty() {
                windowed_units.entry(ru).or_default().insert(i);
            }
        }
        name_to_idx.insert(key.to_ascii_lowercase(), i);
        if let Some(n) = entry.get("name").and_then(Value::as_str) {
            name_to_idx.insert(n.to_ascii_lowercase(), i);
        }
        if !cls.is_empty() {
            name_to_idx.entry(cls.to_ascii_lowercase()).or_insert(i);
        }
        out.push(entry);
    }

    // Background scopes with no window left
    let mut bg: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    for p in procs.values() {
        if taken.contains(&p.pid) || games.contains(&p.pid) || kept(p) {
            continue;
        }
        let u = tiers::unit_of(p.pid, None);
        if !u.is_empty() {
            if let Some(&i) = unit_to_idx.get(&u) {
                merge_pid(&mut out[i], p.pid, &busy);
                taken.insert(p.pid);
                continue;
            }
            if let Some(idxs) = windowed_units.get(&u) {
                let pk = app_key(p).to_ascii_lowercase();
                if let Some(&mi) = idxs.iter().find(|&&i| {
                    out[i]
                        .get("key")
                        .and_then(Value::as_str)
                        .map(|k| k.eq_ignore_ascii_case(&pk))
                        .unwrap_or(false)
                }) {
                    merge_pid(&mut out[mi], p.pid, &busy);
                    taken.insert(p.pid);
                }
                continue;
            }
        }
        let sc = scope_name(p.pid);
        if !sc.is_empty() {
            bg.entry(sc).or_default().insert(p.pid);
        }
    }

    let mut have: BTreeSet<String> = out
        .iter()
        .filter_map(|a| a.get("key").and_then(Value::as_str).map(String::from))
        .collect();
    for (scope, mut pids) in bg {
        let sc_l = scope.to_ascii_lowercase();
        let meta = idx.app_meta(std::slice::from_ref(&scope));
        let disp = friendly_name(&meta, &scope, &scope);
        let mut match_idx = name_to_idx.get(&sc_l).copied();
        if match_idx.is_none() && !disp.is_empty() {
            match_idx = name_to_idx.get(&disp.to_ascii_lowercase()).copied();
        }
        if match_idx.is_none() && sc_l.starts_with("com.google.chrome") {
            match_idx = name_to_idx
                .iter()
                .find(|(k, _)| k.contains("chrome"))
                .map(|(_, &i)| i);
        }
        if let Some(mi) = match_idx {
            let has_unit = out[mi]
                .get("unit")
                .and_then(Value::as_str)
                .map(|u| !u.is_empty())
                .unwrap_or(false);
            let e_key = out[mi]
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let same: BTreeSet<u32> = pids
                .iter()
                .copied()
                .filter(|pid| {
                    has_unit
                        || procs
                            .get(pid)
                            .map(|pr| app_key(pr).eq_ignore_ascii_case(&e_key))
                            .unwrap_or(false)
                })
                .collect();
            for pid in &same {
                merge_pid(&mut out[mi], *pid, &busy);
                pids.remove(pid);
            }
            if pids.is_empty() {
                continue;
            }
        }
        let bg_key = if !have.contains(&scope) {
            scope.clone()
        } else {
            format!("{scope} (background)")
        };
        have.insert(bg_key.clone());
        let entry = build_app_entry(AppEntrySpec {
            idx: &idx,
            key: bg_key,
            cls: &scope,
            pids,
            windows: 0,
            busy: &busy,
            procs,
            title: i18n::tr("running without a window").into(),
            names: std::slice::from_ref(&scope),
            background: true,
        });
        let i = out.len();
        name_to_idx.entry(sc_l).or_insert(i);
        if let Some(n) = entry.get("name").and_then(Value::as_str) {
            name_to_idx.entry(n.to_ascii_lowercase()).or_insert(i);
        }
        out.push(entry);
    }

    out
}

fn merge_pid(entry: &mut Value, pid: u32, busy: &BTreeMap<u32, String>) {
    let mut set: BTreeSet<u32> = entry
        .get("pids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_u64).map(|x| x as u32).collect())
        .unwrap_or_default();
    if set.insert(pid) {
        entry["pids"] = json!(set.iter().copied().collect::<Vec<_>>());
        entry["busy"] = json!(busy_reason(&set, busy));
    }
}

pub fn tier_map(app_list: &[Value], settings: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    for a in app_list {
        if let Some(k) = a.get("key").and_then(Value::as_str) {
            let def = a
                .get("default_tier")
                .and_then(Value::as_str)
                .unwrap_or(tiers::LOWER);
            out.insert(k.to_string(), json!(tiers::chosen_tier(k, def, settings)));
        }
    }
    out
}

pub fn chosen(app_list: &[Value], settings: &Value, tier: &str) -> Vec<String> {
    app_list
        .iter()
        .filter_map(|a| {
            let busy = a.get("busy").and_then(Value::as_str).unwrap_or("");
            if !busy.is_empty() {
                return None;
            }
            let k = a.get("key").and_then(Value::as_str)?;
            let def = a
                .get("default_tier")
                .and_then(Value::as_str)
                .unwrap_or(tiers::LOWER);
            if tiers::chosen_tier(k, def, settings) == tier {
                Some(k.to_string())
            } else {
                None
            }
        })
        .collect()
}

// ------------------------------------------------------------------ affinity

pub fn tids(pid: u32) -> Vec<u32> {
    let Ok(rd) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .collect()
}

fn get_aff(tid: u32) -> Option<BTreeSet<usize>> {
    STAT_AFFINITY.fetch_add(1, Ordering::Relaxed);
    sys::get_affinity(tid)
}

fn boot_time_s() -> u64 {
    static BTIME: AtomicU64 = AtomicU64::new(0);
    let cached = BTIME.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    if let Some(stat) = read_text("/proc/stat") {
        for line in stat.lines() {
            if let Some(rest) = line.strip_prefix("btime ") {
                if let Ok(v) = rest.trim().parse::<u64>() {
                    BTIME.store(v, Ordering::Relaxed);
                    return v;
                }
            }
        }
    }
    0
}

pub fn started_after(pid: u32, tid: u32, since: Option<f64>) -> bool {
    let Some(since) = since else {
        return false;
    };
    let btime = boot_time_s();
    if btime == 0 {
        return false;
    }
    let Some(st) = read_text(&format!("/proc/{pid}/task/{tid}/stat")) else {
        return false;
    };
    let Some((_, _, _, start_s)) = parse_stat_line(&st) else {
        return false;
    };
    let Ok(ticks) = start_s.parse::<u64>() else {
        return false;
    };
    (btime as f64) + (ticks as f64) / sys::clk_tck() >= since - 1.0
}

fn json_cpu_set(v: Option<&Value>, fallback: &BTreeSet<usize>) -> BTreeSet<usize> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_u64)
                .map(|n| n as usize)
                .collect::<BTreeSet<_>>()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.clone())
}

fn json_u32_vec(v: Option<&Value>) -> Vec<u32> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_u64).map(|n| n as u32).collect())
        .unwrap_or_default()
}

/// What one enforcement pass found and did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SplitStats {
    /// Threads whose CPU mask was changed in this pass.
    pub moved: usize,
    /// Of `moved`: threads already pinned earlier that had drifted off their CPUs.
    pub re_enforced: usize,
    /// Game threads now sitting exactly on the game CPUs.
    pub pinned_game_threads: usize,
    /// Background threads now kept off the game CPUs (rest / low CPUs).
    pub pinned_bg_threads: usize,
}

/// Where a process belongs while Game Mode is on (`None` = left alone).
fn wanted_cpus<'a>(
    pid: u32,
    games: &BTreeSet<u32>,
    low: &BTreeSet<u32>,
    split: bool,
    sets: (&'a BTreeSet<usize>, &'a BTreeSet<usize>, &'a BTreeSet<usize>),
) -> Option<(&'a BTreeSet<usize>, bool)> {
    let (game_cpus, rest_cpus, low_cpus) = sets;
    if games.contains(&pid) {
        split.then_some((game_cpus, true))
    } else if low.contains(&pid) {
        Some((low_cpus, false))
    } else if split {
        Some((rest_cpus, false))
    } else {
        None
    }
}

fn pid_tree_set(state: &Value, key: &str, procs: &BTreeMap<u32, Proc>, kids: &HashMap<u32, Vec<u32>>) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    for r in json_u32_vec(state.get(key)) {
        if procs.contains_key(&r) {
            out.extend(tree(r, kids));
        }
    }
    out
}

/// Pin every thread to where it belongs: game threads onto the game CPUs,
/// lowered apps onto the low CPUs, everything else off the game CPUs.
///
/// Every pass re-reads each thread's mask (`sched_getaffinity`, read-only) and
/// calls `sched_setaffinity` only when it differs, so a game engine or a
/// background app that resets its own mask, or a thread born on the wrong CPUs,
/// is put back on the next tick. `track` remembers seen threads so drift of an
/// already-pinned thread is counted as `re_enforced`.
pub fn split_now(state: &mut Value, procs: &BTreeMap<u32, Proc>, track: bool) -> SplitStats {
    if state
        .get("sched_ext_delegated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return SplitStats::default();
    }
    let default_topo = topo::choose(&json!({}), Some(sys::num_cpus()), None);
    let all_cpus = &default_topo.cpus;
    let games = game_pids(Some(procs));
    let kids = children_map(procs);

    let leave = pid_tree_set(state, "leave_pids", procs, &kids);
    let mut low = pid_tree_set(state, "low_pids", procs, &kids);
    for x in &leave {
        low.remove(x);
    }

    let split = state.get("split").and_then(Value::as_bool).unwrap_or(false);
    let game_cpus = json_cpu_set(state.get("game_cpus"), &default_topo.game);
    let rest_cpus = json_cpu_set(state.get("rest_cpus"), &default_topo.rest);
    let low_cpus = json_cpu_set(state.get("low_cpus"), &default_topo.low);
    let own_sets: Vec<&BTreeSet<usize>> = [&rest_cpus, &game_cpus, &low_cpus]
        .into_iter()
        .filter(|s| !s.is_empty() && *s != all_cpus)
        .collect();
    let since = state.get("since").and_then(Value::as_f64);

    if !state.get("masks").map(Value::is_object).unwrap_or(false) {
        state["masks"] = json!({});
    }
    let saved = state["masks"].as_object_mut().unwrap();
    let mut out = SplitStats::default();

    for (&pid, proc_info) in procs {
        let Some((want, is_game)) =
            wanted_cpus(pid, &games, &low, split, (&game_cpus, &rest_cpus, &low_cpus))
        else {
            continue;
        };
        if never_pinned(proc_info) {
            continue;
        }
        let counts_bg = !is_game && want != all_cpus;
        for tid in tids(pid) {
            let seen_before = track && with_pcache(|c| !c.tids.entry(pid).or_default().insert(tid));
            let Some(cur) = get_aff(tid) else { continue };
            if &cur == want {
                if is_game {
                    out.pinned_game_threads += 1;
                } else if counts_bg {
                    out.pinned_bg_threads += 1;
                }
                continue;
            }
            let key = tid.to_string();
            if !saved.contains_key(&key) {
                let record = if own_sets.contains(&&cur) && started_after(pid, tid, since)
                {
                    all_cpus.iter().copied().collect::<Vec<_>>()
                } else {
                    cur.iter().copied().collect::<Vec<_>>()
                };
                saved.insert(key, json!(record));
            }
            if sys::set_affinity(tid, want) {
                out.moved += 1;
                if seen_before {
                    out.re_enforced += 1;
                }
                if is_game {
                    out.pinned_game_threads += 1;
                } else if counts_bg {
                    out.pinned_bg_threads += 1;
                }
            }
        }
    }
    out
}

// ------------------------------------------------------------------ priorities (nice)

/// Nice value given to lowered and heavy background threads while Game Mode is on.
pub const BG_NICE: i32 = 10;
/// CPU use (share of one CPU between two ticks) that makes a background daemon "heavy".
pub const HEAVY_CPU_SHARE: f64 = 0.20;

/// The nice a game thread aims for: the `process_nice` setting (0 to -20),
/// limited to what this process may set (`floor`).
pub fn game_nice_target(settings: &Value, floor: i32) -> i32 {
    let want = settings
        .get("process_nice")
        .and_then(Value::as_i64)
        .unwrap_or(-10)
        .clamp(-20, 0) as i32;
    want.max(floor)
}

/// Whether a thread at `cur` may be moved to `target` now AND moved back to
/// `cur` later by this unprivileged process. A nice change that could not be
/// undone at Game Mode off is never made.
pub fn nice_change_ok(cur: i32, target: i32, floor: i32) -> bool {
    cur != target && cur.min(target) >= floor
}

struct HeavyState {
    last: HashMap<u32, (String, u64)>,
    at: Option<Instant>,
}

static HEAVY: Mutex<Option<HeavyState>> = Mutex::new(None);

/// Background processes (not games, not kept, not left alone by the user) that
/// used at least [`HEAVY_CPU_SHARE`] of one CPU since the previous call.
pub fn heavy_pids(procs: &BTreeMap<u32, Proc>, skip: &BTreeSet<u32>) -> BTreeSet<u32> {
    let mut g = HEAVY.lock().unwrap();
    let hs = g.get_or_insert_with(|| HeavyState {
        last: HashMap::new(),
        at: None,
    });
    let elapsed = hs.at.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
    let budget = elapsed * sys::clk_tck() * HEAVY_CPU_SHARE;
    let mut out = BTreeSet::new();
    let mut next = HashMap::with_capacity(procs.len());
    for (&pid, p) in procs {
        if let Some((start, j)) = hs.last.get(&pid) {
            if *start == p.start_ticks
                && elapsed > 0.5
                && p.jiffies.saturating_sub(*j) as f64 >= budget
                && !skip.contains(&pid)
                && !kept(p)
                && !never_pinned(p)
                && !nice_exempt_audio_voice(p)
            {
                out.insert(pid);
            }
        }
        next.insert(pid, (p.start_ticks.clone(), p.jiffies));
    }
    hs.last = next;
    hs.at = Some(Instant::now());
    out
}

/// Forget the CPU-use history (Game Mode turned off).
pub fn clear_heavy() {
    *HEAVY.lock().unwrap() = None;
}

/// Set nices for one pass: game threads to [`game_nice_target`], lowered and
/// heavy background threads to [`BG_NICE`]. Each first change saves the
/// thread's original nice in `state["nices"]` for [`restore_nices`]. Returns
/// the number of background threads now held at the lowered nice.
pub fn renice_now(
    state: &mut Value,
    procs: &BTreeMap<u32, Proc>,
    heavy: &BTreeSet<u32>,
    settings: &Value,
    floor: i32,
) -> usize {
    let games = game_pids(Some(procs));
    let kids = children_map(procs);
    let leave = pid_tree_set(state, "leave_pids", procs, &kids);
    let mut bg = pid_tree_set(state, "low_pids", procs, &kids);
    bg.extend(heavy.iter().copied());
    for x in leave.iter().chain(games.iter()) {
        bg.remove(x);
    }
    let game_target = game_nice_target(settings, floor);

    if !state.get("nices").map(Value::is_object).unwrap_or(false) {
        state["nices"] = json!({});
    }
    let saved = state["nices"].as_object_mut().unwrap();
    let mut held = 0usize;
    for (&pid, p) in procs {
        let (target, kind) = if games.contains(&pid) {
            if is_game_helper(&p.comm, &p.argv) {
                continue;
            }
            (game_target, "game")
        } else if bg.contains(&pid) {
            if never_pinned(p) || shell_program(p) || nice_exempt_audio_voice(p) {
                continue;
            }
            (BG_NICE, "bg")
        } else {
            continue;
        };
        for tid in tids(pid) {
            let key = tid.to_string();
            let Some(cur) = sys::get_nice(tid) else { continue };
            if let Some(rec) = saved.get(&key) {
                // Already handled: put back a drifted value, count it.
                let set = rec.get("set").and_then(Value::as_i64).map(|v| v as i32);
                if set == Some(target) && cur != target {
                    let _ = sys::set_nice(tid, target);
                }
                if kind == "bg" {
                    held += 1;
                }
                continue;
            }
            // Games only ever go up in priority, background only down.
            let better = if kind == "game" { cur > target } else { cur < target };
            if !better || !nice_change_ok(cur, target, floor) {
                continue;
            }
            if sys::set_nice(tid, target).is_ok() {
                saved.insert(
                    key,
                    json!({"pid": pid, "orig": cur, "set": target, "kind": kind}),
                );
                if kind == "bg" {
                    held += 1;
                }
            }
        }
    }
    held
}

/// Put every saved nice back. A thread is touched only while it still belongs to
/// the recorded process and still has the value Game Mode gave it (a recycled
/// TID or a value the user changed meanwhile is left alone).
pub fn restore_nices(state: &mut Value) -> usize {
    let saved = state
        .get("nices")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut n = 0usize;
    for (key, rec) in &saved {
        let (Ok(tid), Some(pid), Some(orig), Some(set)) = (
            key.parse::<u32>(),
            rec.get("pid").and_then(Value::as_u64),
            rec.get("orig").and_then(Value::as_i64),
            rec.get("set").and_then(Value::as_i64),
        ) else {
            continue;
        };
        if !Path::new(&format!("/proc/{pid}/task/{tid}")).exists() {
            continue;
        }
        if sys::get_nice(tid) == Some(set as i32) && sys::set_nice(tid, orig as i32).is_ok() {
            n += 1;
        }
    }
    state["nices"] = json!({});
    n
}

/// Count of background threads Game Mode holds at a lowered nice.
pub fn reniced_bg(state: &Value) -> usize {
    state
        .get("nices")
        .and_then(Value::as_object)
        .map(|m| {
            m.values()
                .filter(|r| r.get("kind").and_then(Value::as_str) == Some("bg"))
                .count()
        })
        .unwrap_or(0)
}

// ------------------------------------------------------------------ enforcement telemetry

pub fn enforce_path() -> PathBuf {
    runtime_dir().join("enforce.json")
}

pub fn read_enforce() -> Value {
    fs::read_to_string(enforce_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// Record one enforcement pass (runtime folder, no fsync: it is only telemetry).
/// Written only when a number changed, so a steady tick costs no disk write.
pub fn note_enforce(stats: &SplitStats, reniced: usize, reset: bool) {
    let old = if reset { json!({}) } else { read_enforce() };
    let total = old.get("re_enforced").and_then(Value::as_u64).unwrap_or(0) + stats.re_enforced as u64;
    let new = json!({
        "re_enforced": total,
        "pinned_game_threads": stats.pinned_game_threads,
        "pinned_bg_threads": stats.pinned_bg_threads,
        "reniced_bg": reniced,
    });
    let same = ["re_enforced", "pinned_game_threads", "pinned_bg_threads", "reniced_bg"]
        .iter()
        .all(|k| old.get(*k) == new.get(*k));
    if !same {
        let mut v = new;
        v["at"] = json!(now_epoch());
        let _ = fs::write(enforce_path(), serde_json::to_string(&v).unwrap_or_default());
    }
}

pub fn unsplit(state: &mut Value) -> usize {
    let default_topo = topo::choose(&json!({}), Some(sys::num_cpus()), None);
    let all_cpus = &default_topo.cpus;

    let mut sets: Vec<BTreeSet<usize>> = [
        json_cpu_set(state.get("rest_cpus"), &default_topo.rest),
        json_cpu_set(state.get("game_cpus"), &default_topo.game),
        json_cpu_set(state.get("low_cpus"), &default_topo.low),
    ]
    .into_iter()
    .filter(|s| !s.is_empty() && s != all_cpus)
    .collect();

    let since = state.get("since").and_then(Value::as_f64);
    let saved_map = state
        .get("masks")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let missing_state = since.is_none() && saved_map.is_empty();
    let was_split = state.get("split").and_then(Value::as_bool).unwrap_or(false);
    let had_low = !json_u32_vec(state.get("low_pids")).is_empty();
    if !missing_state && saved_map.is_empty() && !was_split && !had_low {
        state["masks"] = json!({});
        return 0;
    }
    if missing_state {
        let cpu = cpu_choice(None);
        for s in [cpu.rest, cpu.game, cpu.low] {
            if !s.is_empty() && &s != all_cpus && !sets.contains(&s) {
                sets.push(s);
            }
        }
    }

    let procs = processes(false);
    let mut back = 0usize;
    for (&pid, proc_info) in &procs {
        let prot = never_pinned(proc_info);
        for tid in tids(pid) {
            let Some(cur) = get_aff(tid) else { continue };
            let key = tid.to_string();
            if let Some(old_val) = saved_map.get(&key) {
                let mut target = json_cpu_set(Some(old_val), all_cpus);
                if sets.contains(&target) && started_after(pid, tid, since) {
                    target = all_cpus.clone();
                }
                if cur != target && sys::set_affinity(tid, &target) {
                    back += 1;
                }
            } else if sets.contains(&cur)
                && !prot
                && (missing_state || started_after(pid, tid, since))
                && sys::set_affinity(tid, all_cpus)
            {
                back += 1;
            }
        }
    }
    state["masks"] = json!({});
    back
}

// ------------------------------------------------------------------ freeze / thaw

fn record_starts(pids: &[u32], state: &mut Value) {
    if !state
        .get("frozen_times")
        .map(Value::is_object)
        .unwrap_or(false)
    {
        state["frozen_times"] = json!({});
    }
    let times = state["frozen_times"].as_object_mut().unwrap();
    for &pid in pids {
        let key = pid.to_string();
        if !times.contains_key(&key) {
            if let (_, Some(start)) = proc_state_and_start(pid) {
                times.insert(key, json!(start));
            }
        }
    }
}

pub fn freeze(pids: &[u32], state: &mut Value) -> usize {
    let mut frozen: BTreeSet<u32> = json_u32_vec(state.get("frozen")).into_iter().collect();
    record_starts(pids, state);
    let mut n = 0usize;
    for _round in 0..2 {
        for &pid in pids {
            if frozen.contains(&pid) {
                continue;
            }
            record_starts(&[pid], state);
            if sys::send_signal(pid, sys::SIGSTOP).is_ok() {
                frozen.insert(pid);
                n += 1;
            }
        }
    }
    state["frozen"] = json!(frozen.iter().copied().collect::<Vec<_>>());
    n
}

pub fn freeze_units(units: &[String], state: &mut Value) -> Vec<String> {
    let mut done: BTreeSet<String> = state
        .get("frozen_units")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default();
    let mut failed = Vec::new();
    for u in units {
        if done.contains(u) {
            continue;
        }
        if tiers::freeze_unit(u) {
            done.insert(u.clone());
        } else {
            failed.push(u.clone());
        }
    }
    state["frozen_units"] = json!(done.iter().cloned().collect::<Vec<_>>());
    failed
}

pub fn lower_units(units: &[String], state: &mut Value) {
    if !state.get("weights").map(Value::is_object).unwrap_or(false) {
        state["weights"] = json!({});
    }
    let saved = state["weights"].as_object_mut().unwrap();
    for u in units {
        if saved.contains_key(u) {
            continue;
        }
        let Some(prev) = tiers::weight_of(u) else {
            continue;
        };
        if tiers::set_weight(u, "idle") {
            let stored = if prev.starts_with('[') {
                String::new()
            } else {
                prev
            };
            saved.insert(u.clone(), json!(stored));
        }
    }
}

pub fn restore_units(state: &mut Value) -> usize {
    let mut all_units = BTreeSet::new();
    for field in ["frozen_units", "planned_units"] {
        if let Some(arr) = state.get(field).and_then(Value::as_array) {
            for u in arr.iter().filter_map(Value::as_str) {
                all_units.insert(u.to_string());
            }
        }
    }
    let mut n = 0usize;
    for u in &all_units {
        n += tiers::thaw_unit(u);
    }
    if let Some(weights) = state.get("weights").and_then(Value::as_object) {
        for (u, prev) in weights {
            let val = prev.as_str().unwrap_or("");
            let _ = tiers::set_weight(u, val);
        }
    }
    state["frozen_units"] = json!([]);
    state["planned_units"] = json!([]);
    state["weights"] = json!({});
    n
}

pub fn thaw(state: &mut Value) -> usize {
    let mut n = 0usize;
    let times = state
        .get("frozen_times")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut pids = BTreeSet::new();
    for field in ["frozen", "planned_frozen"] {
        for p in json_u32_vec(state.get(field)) {
            pids.insert(p);
        }
    }
    for pid in pids {
        let (cur_st, cur_start) = proc_state_and_start(pid);
        if cur_st != Some('T') {
            continue;
        }
        if let Some(rec) = times.get(&pid.to_string()).and_then(Value::as_str) {
            if let Some(cs) = cur_start.as_deref() {
                if !rec.is_empty() && cs != rec {
                    continue;
                }
            }
        }
        if sys::send_signal(pid, sys::SIGCONT).is_ok() {
            n += 1;
        }
    }
    state["frozen"] = json!([]);
    state["planned_frozen"] = json!([]);
    state["frozen_times"] = json!({});
    n
}

pub fn normalize_freeze_keys(keys: &[String]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for raw in keys {
        let k = raw.trim().to_ascii_lowercase();
        if k.is_empty() {
            continue;
        }
        out.insert(k.clone());
        if let Some(base) = k.strip_suffix(" (background)") {
            let bt = base.trim();
            if !bt.is_empty() {
                out.insert(bt.to_string());
            }
        }
    }
    out
}

pub fn proc_matches_key(p: &Proc, freeze_keys: &BTreeSet<String>) -> bool {
    let ak = app_key(p).to_ascii_lowercase();
    if freeze_keys.contains(&ak) {
        return true;
    }
    if ak == "chrome"
        && freeze_keys
            .iter()
            .any(|k| k == "chrome" || k.starts_with("google-chrome") || k.starts_with("crx_"))
    {
        return true;
    }
    let sc = scope_name(p.pid).to_ascii_lowercase();
    if !sc.is_empty() {
        if freeze_keys.contains(&sc) {
            return true;
        }
        if sc.starts_with("com.google.chrome")
            && freeze_keys
                .iter()
                .any(|k| k == "chrome" || k.starts_with("google-chrome") || k.starts_with("crx_"))
        {
            return true;
        }
    }
    let u = tiers::unit_of(p.pid, None);
    if !u.is_empty() {
        let fid = flatpak_id(&u).to_ascii_lowercase();
        if !fid.is_empty() && freeze_keys.contains(&fid) {
            return true;
        }
        let ustem = u
            .rsplit_once('.')
            .map(|(a, _)| a.to_ascii_lowercase())
            .unwrap_or_default();
        if !ustem.is_empty() && freeze_keys.contains(&ustem) {
            return true;
        }
    }
    false
}

pub fn matches_ticked_app(
    p: &Proc,
    procs: &BTreeMap<u32, Proc>,
    freeze_keys: &BTreeSet<String>,
    games: &BTreeSet<u32>,
) -> bool {
    let mut cur = Some(p);
    let mut seen = 0;
    while let Some(c) = cur {
        if seen >= 512 {
            break;
        }
        if games.contains(&c.pid) || kept(c) {
            return false;
        }
        if proc_matches_key(c, freeze_keys) {
            return true;
        }
        cur = procs.get(&c.ppid);
        seen += 1;
    }
    false
}

/// AUD-84: recover frozen units and `T`-state stopped processes belonging to ticked (`freeze`) apps
/// even when `state.json` is missing or corrupt. Never blocks on `busy_pids()`.
pub fn thaw_stopped_apps(
    procs_opt: Option<&BTreeMap<u32, Proc>>,
    settings_opt: Option<&Value>,
    skip_pids: &BTreeSet<u32>,
    skip_units: &BTreeSet<String>,
    extra_keys: &[String],
) -> usize {
    let owned_procs;
    let procs = match procs_opt {
        Some(p) => p,
        None => {
            owned_procs = processes(false);
            &owned_procs
        }
    };
    let owned_settings;
    let settings = match settings_opt {
        Some(s) => s,
        None => {
            owned_settings = read_settings();
            &owned_settings
        }
    };

    let mut raw_keys: Vec<String> = settings
        .get("tiers")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(_, v)| v.as_str() == Some(tiers::FREEZE))
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();
    raw_keys.extend(extra_keys.iter().cloned());
    let freeze_keys = normalize_freeze_keys(&raw_keys);
    if freeze_keys.is_empty() {
        return 0;
    }

    let games = game_pids(Some(procs));
    let kids = children_map(procs);
    let mut target = BTreeSet::new();
    let mut units_to_thaw = BTreeSet::new();

    let empty_busy = BTreeMap::new();
    for a in apps(procs, None, Some(&empty_busy)) {
        let ak = a.get("key").and_then(Value::as_str).unwrap_or("");
        let def = a
            .get("default_tier")
            .and_then(Value::as_str)
            .unwrap_or(tiers::LOWER);
        let nk = normalize_freeze_keys(&[ak.to_string()]);
        if freeze_keys.contains(&ak.to_ascii_lowercase())
            || nk.iter().any(|x| freeze_keys.contains(x))
            || tiers::chosen_tier(ak, def, settings) == tiers::FREEZE
        {
            for pid in json_u32_vec(a.get("pids")) {
                target.insert(pid);
            }
            if let Some(u) = a.get("unit").and_then(Value::as_str) {
                if !u.is_empty() {
                    units_to_thaw.insert(u.to_string());
                }
            }
        }
    }

    for p in procs.values() {
        if games.contains(&p.pid) || kept(p) {
            continue;
        }
        if matches_ticked_app(p, procs, &freeze_keys, &games) {
            let u = tiers::unit_of(p.pid, None);
            if !u.is_empty() && !units_to_thaw.contains(&u) {
                let all_match = procs
                    .values()
                    .filter(|q| tiers::unit_of(q.pid, None) == u)
                    .all(|q| matches_ticked_app(q, procs, &freeze_keys, &games));
                if all_match {
                    units_to_thaw.insert(u);
                }
            }
            if p.state == 'T' {
                for cp in tree(p.pid, &kids) {
                    if !games.contains(&cp)
                        && procs.get(&cp).map(|pr| !kept(pr)).unwrap_or(false)
                    {
                        target.insert(cp);
                    }
                }
            }
        }
    }

    let mut n = 0usize;
    for u in units_to_thaw.difference(skip_units) {
        n += tiers::thaw_unit(u);
    }
    for pid in target {
        if skip_pids.contains(&pid) {
            continue;
        }
        if proc_state_and_start(pid).0 == Some('T') && sys::send_signal(pid, sys::SIGCONT).is_ok() {
            n += 1;
        }
    }
    n
}

// ------------------------------------------------------------------ state & journal

pub fn read_state() -> Value {
    if let Ok(raw) = fs::read_to_string(state_path()) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if v.is_object() {
                return v;
            }
        }
    }
    json!({"on": false})
}

pub fn write_state(d: &Value) {
    let p = state_path();
    let bytes = serde_json::to_string(d).unwrap_or_else(|_| "{\"on\":false}".into());
    let _ = sys::write_atomic_fsync(&p, bytes.as_bytes());
}

/// Filter out helper/crash-reporter processes (`GAME_HELPER_COMM`) before exporting
/// `game_pids` to `nfua-sched` via `sched.json`.
pub fn filter_game_pids_for_sched(
    pids: &BTreeSet<u32>,
    procs: &BTreeMap<u32, Proc>,
) -> Vec<u32> {
    pids.iter()
        .copied()
        .filter(|pid| {
            procs
                .get(pid)
                .map(|p| !is_game_helper(&p.comm, &p.argv))
                .unwrap_or(true)
        })
        .collect()
}

fn write_sched_state_to(path: &Path, on: bool, game_pids: &[u32]) {
    let payload = if on {
        json!({"on": true, "game_pids": game_pids})
    } else {
        json!({"on": false, "game_pids": []})
    };
    let bytes = serde_json::to_string(&payload)
        .unwrap_or_else(|_| "{\"on\":false,\"game_pids\":[]}".into());
    let _ = sys::write_atomic_fsync(path, bytes.as_bytes());
}

/// Atomically write the tiny `<runtime_dir>/sched.json` consumed by `nfua-sched`
/// containing ONLY `{"on": <bool>, "game_pids": [...]}`.
pub fn write_sched_state(on: bool, game_pids: &[u32]) {
    write_sched_state_to(&sched_path(), on, game_pids);
}

pub fn journal(on: bool, detail: &Value) {
    let line = format!(
        "{:.3} {} {}\n",
        now_epoch(),
        if on { "on" } else { "off" },
        serde_json::to_string(detail).unwrap_or_else(|_| "{}".into()),
    );
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(modes_path())
    {
        let _ = f.write_all(line.as_bytes());
    }
}

#[allow(dead_code)]
pub fn mode_at(t: f64) -> String {
    let mut m = "normal";
    if let Ok(text) = fs::read_to_string(modes_path()) {
        for line in text.lines() {
            let mut parts = line.splitn(3, ' ');
            let Some(ts) = parts.next().and_then(|s| s.parse::<f64>().ok()) else {
                continue;
            };
            let Some(kind) = parts.next() else { continue };
            if ts > t {
                break;
            }
            m = if kind == "on" { "game" } else { "normal" };
        }
    }
    m.to_string()
}

pub fn mode_between(t0: f64, t1: f64) -> String {
    let mut m = "normal";
    let mut seen = BTreeSet::new();
    if let Ok(text) = fs::read_to_string(modes_path()) {
        for line in text.lines() {
            let mut parts = line.splitn(3, ' ');
            let Some(ts) = parts.next().and_then(|s| s.parse::<f64>().ok()) else {
                continue;
            };
            let Some(kind) = parts.next() else { continue };
            let val = if kind == "on" { "game" } else { "normal" };
            if ts <= t0 {
                m = val;
            } else if ts <= t1 {
                seen.insert(m);
                seen.insert(val);
                m = val;
            } else {
                break;
            }
        }
    }
    if seen.len() > 1 {
        "mixed".to_string()
    } else {
        m.to_string()
    }
}

pub fn watcher_alive(st: Option<&Value>) -> bool {
    let owned;
    let s = match st {
        Some(v) => v,
        None => {
            owned = read_state();
            &owned
        }
    };
    if !s.get("on").and_then(Value::as_bool).unwrap_or(false) {
        return false;
    }
    match s.get("watcher").and_then(Value::as_u64) {
        Some(pid) if pid > 0 => sys::alive(pid as u32),
        _ => false,
    }
}

pub fn new_watch_token() -> String {
    let tok = format!("{}-{}", std::process::id(), (now_epoch() * 1000.0) as u64);
    if let Ok(_lk) = sys::FileLock::lock_blocking(&lock_file_path()) {
        let mut st = read_state();
        if st.get("on").and_then(Value::as_bool).unwrap_or(false) {
            if let Some(obj) = st.as_object_mut() {
                obj.insert("watch_token".into(), json!(tok));
                obj.remove("watcher");
            }
            write_state(&st);
        }
    }
    tok
}

pub fn set_watcher(pid: u32) {
    if let Ok(_lk) = sys::FileLock::lock_blocking(&lock_file_path()) {
        let mut st = read_state();
        if st.get("on").and_then(Value::as_bool).unwrap_or(false) {
            st["watcher"] = json!(pid);
            write_state(&st);
        }
    }
}

pub fn off_if_token(token: &str, reason: &str) -> Value {
    if !may_act() {
        return json!({
            "ok": false,
            "dry_run": true,
            "say": i18n::tr("automation session: nothing changed"),
        });
    }
    let (res, paused, did_off) = {
        let _lk = sys::FileLock::lock_blocking(&lock_file_path());
        let st = read_state();
        if st.get("on").and_then(Value::as_bool).unwrap_or(false)
            && st.get("watch_token").and_then(Value::as_str) == Some(token)
        {
            let (r, p) = off_locked(reason);
            (r, p, true)
        } else {
            (
                json!({
                    "ok": true,
                    "on": st.get("on").and_then(Value::as_bool).unwrap_or(false),
                    "say": i18n::tr("not this watcher's Game Mode"),
                }),
                None,
                false,
            )
        }
    };
    if let Some(p) = paused {
        if !p.is_empty() {
            jobs::resume_all(&p, &read_settings());
        }
    }
    if did_off {
        let _ = focus::disengage();
    }
    res
}

// ------------------------------------------------------------------ plan / on / off / toggle

pub fn plan(settings_opt: Option<&Value>) -> Value {
    let owned;
    let settings = match settings_opt {
        Some(s) => s,
        None => {
            owned = read_settings();
            &owned
        }
    };
    let procs = processes(false);
    let al = apps(&procs, None, None);
    let keys = chosen(&al, settings, tiers::FREEZE);
    let lower = chosen(&al, settings, tiers::LOWER);
    let games: Vec<u32> = game_pids(Some(&procs)).into_iter().collect();
    let cpu = cpu_choice(Some(settings));
    let delegated = sched_ext_delegated_for(settings);
    let effective_split = !delegated && cpu.split;
    json!({
        "apps": al,
        "freeze": keys,
        "lower": lower,
        "tiers": tier_map(&al, settings),
        "split": effective_split,
        "sched_ext_delegated": delegated,
        "game_pids": games,
        "game_running": !games.is_empty(),
        "game_cpus": cpu.game.iter().copied().collect::<Vec<_>>(),
        "rest_cpus": cpu.rest.iter().copied().collect::<Vec<_>>(),
        "low_cpus": cpu.low.iter().copied().collect::<Vec<_>>(),
        "topology": cpu.as_json(),
    })
}

pub fn list_games() -> Value {
    let procs = processes(false);
    let kids = children_map(&procs);
    let roots = game_roots(&procs, &kids);
    let mut items = Vec::new();
    let mut all_pids = BTreeSet::new();
    for (root_pid, t) in roots {
        all_pids.extend(t.iter().copied());
        if let Some(p) = procs.get(&root_pid) {
            items.push(json!({
                "pid": root_pid,
                "comm": p.comm,
                "key": app_key(p),
                "exe": p.exe,
                "pids": t,
            }));
        }
    }
    json!({
        "game_running": !all_pids.is_empty(),
        "game_pids": all_pids.iter().copied().collect::<Vec<_>>(),
        "games": items,
    })
}

pub fn on(settings_opt: Option<&Value>, freeze_keys_opt: Option<&[String]>, force_dry: bool) -> Value {
    let owned;
    let settings = match settings_opt {
        Some(s) => s,
        None => {
            owned = read_settings();
            &owned
        }
    };
    if force_dry || !may_act() {
        let p = plan(Some(settings));
        return json!({
            "ok": false,
            "dry_run": true,
            "say": i18n::tr("automation session: planned only, nothing changed"),
            "plan": p,
        });
    }

    let (keys, low_keys, split_flag, delegated, n_frozen, moved, focus_state) = {
        let _lk = sys::FileLock::lock_blocking(&lock_file_path());
        let mut st = read_state();
        let procs = processes(false);
        let al = apps(&procs, None, None);

        let mut by: HashMap<String, &Value> = HashMap::new();
        for a in &al {
            if let Some(k) = a.get("key").and_then(Value::as_str) {
                by.insert(k.to_string(), a);
            }
        }

        let raw_keys: Vec<String> = match freeze_keys_opt {
            Some(fk) => fk.to_vec(),
            None => chosen(&al, settings, tiers::FREEZE),
        };
        let keys: Vec<String> = raw_keys
            .into_iter()
            .filter(|k| {
                by.get(k)
                    .map(|a| a.get("busy").and_then(Value::as_str).unwrap_or("").is_empty())
                    .unwrap_or(false)
            })
            .collect();
        let key_set: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
        let low_keys: Vec<String> = chosen(&al, settings, tiers::LOWER)
            .into_iter()
            .filter(|k| !key_set.contains(k.as_str()))
            .collect();
        let low_set: BTreeSet<&str> = low_keys.iter().map(String::as_str).collect();
        let leave_keys: Vec<String> = by
            .keys()
            .filter(|k| !key_set.contains(k.as_str()) && !low_set.contains(k.as_str()))
            .cloned()
            .collect();
        let unit_keys: Vec<String> = keys
            .iter()
            .filter(|k| {
                by.get(*k)
                    .and_then(|a| a.get("unit"))
                    .and_then(Value::as_str)
                    .map(|u| !u.is_empty())
                    .unwrap_or(false)
            })
            .cloned()
            .collect();

        let now = now_epoch();
        let cpu = cpu_choice(Some(settings));
        let delegated = sched_ext_delegated_for(settings);
        let effective_split = !delegated && cpu.split;
        let planned_units: Vec<String> = unit_keys
            .iter()
            .filter_map(|k| by.get(k)?.get("unit")?.as_str().map(String::from))
            .collect();
        let mut non_unit_pids = Vec::new();
        let mut all_freeze_pids = Vec::new();
        for k in &keys {
            if let Some(a) = by.get(k) {
                let apids = json_u32_vec(a.get("pids"));
                let has_u = a
                    .get("unit")
                    .and_then(Value::as_str)
                    .map(|u| !u.is_empty())
                    .unwrap_or(false);
                if !has_u {
                    non_unit_pids.extend(apids.iter().copied());
                }
                all_freeze_pids.extend(apids);
            }
        }

        let since = if st.get("on").and_then(Value::as_bool).unwrap_or(false) {
            st.get("since").and_then(Value::as_f64).unwrap_or(now)
        } else {
            now
        };
        let cur_games = game_pids(Some(&procs));
        let sched_games = filter_game_pids_for_sched(&cur_games, &procs);
        let game_seen = st.get("game_seen").and_then(Value::as_bool).unwrap_or(false)
            || !cur_games.is_empty();

        let mut kept_map = Map::new();
        for a in &al {
            if let (Some(k), Some(b)) = (
                a.get("key").and_then(Value::as_str),
                a.get("busy").and_then(Value::as_str),
            ) {
                if !b.is_empty() {
                    kept_map.insert(k.to_string(), json!(b));
                }
            }
        }
        let mut low_pids = BTreeSet::new();
        for k in &low_keys {
            if let Some(a) = by.get(k) {
                low_pids.extend(json_u32_vec(a.get("pids")));
            }
        }
        let mut leave_pids = BTreeSet::new();
        for k in &leave_keys {
            if let Some(a) = by.get(k) {
                leave_pids.extend(json_u32_vec(a.get("pids")));
            }
        }

        let mut pu_set: BTreeSet<String> = st
            .get("planned_units")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
            .unwrap_or_default();
        pu_set.extend(planned_units.iter().cloned());

        let mut pf_set: BTreeSet<u32> = json_u32_vec(st.get("frozen")).into_iter().collect();
        pf_set.extend(json_u32_vec(st.get("planned_frozen")));
        pf_set.extend(non_unit_pids.iter().copied());

        if let Some(obj) = st.as_object_mut() {
            obj.insert("on".into(), json!(true));
            obj.insert("since".into(), json!(since));
            obj.insert("split".into(), json!(effective_split));
            obj.insert("sched_ext_delegated".into(), json!(delegated));
            obj.insert("cpu_kind".into(), json!(cpu.kind));
            obj.insert(
                "game_cpus".into(),
                json!(cpu.game.iter().copied().collect::<Vec<_>>()),
            );
            obj.insert(
                "rest_cpus".into(),
                json!(cpu.rest.iter().copied().collect::<Vec<_>>()),
            );
            obj.insert(
                "low_cpus".into(),
                json!(cpu.low.iter().copied().collect::<Vec<_>>()),
            );
            obj.insert("apps".into(), json!(keys));
            obj.insert("lowered".into(), json!(low_keys));
            obj.insert("game_seen".into(), json!(game_seen));
            obj.insert(
                "game_pids".into(),
                json!(cur_games.iter().copied().collect::<Vec<_>>()),
            );
            obj.insert("game_last".into(), json!(now));
            obj.insert("reminded".into(), json!(now));
            obj.insert("kept".into(), Value::Object(kept_map));
            obj.insert(
                "low_pids".into(),
                json!(low_pids.iter().copied().collect::<Vec<_>>()),
            );
            obj.insert(
                "leave_pids".into(),
                json!(leave_pids.iter().copied().collect::<Vec<_>>()),
            );
            obj.insert(
                "planned_units".into(),
                json!(pu_set.iter().cloned().collect::<Vec<_>>()),
            );
            obj.insert(
                "planned_frozen".into(),
                json!(pf_set.iter().copied().collect::<Vec<_>>()),
            );
        }
        record_starts(&all_freeze_pids, &mut st);
        // AUD-84: persist planned PIDs & units BEFORE freezing anything
        if !planned_units.is_empty() || !non_unit_pids.is_empty() {
            write_state(&st);
        }

        let low_unit_list: Vec<String> = low_keys
            .iter()
            .filter_map(|k| {
                let u = by.get(k)?.get("unit")?.as_str()?;
                if u.is_empty() { None } else { Some(u.to_string()) }
            })
            .collect();
        lower_units(&low_unit_list, &mut st);
        let stats = if delegated {
            SplitStats::default()
        } else {
            split_now(&mut st, &procs, false)
        };
        let moved = stats.moved;
        clear_heavy();
        let _ = heavy_pids(&procs, &BTreeSet::new());
        let nices_before = st.get("nices").and_then(Value::as_object).map(|m| m.len()).unwrap_or(0);
        let reniced = renice_now(&mut st, &procs, &BTreeSet::new(), settings, sys::nice_floor());
        let nices_after = st.get("nices").and_then(Value::as_object).map(|m| m.len()).unwrap_or(0);
        note_enforce(&stats, reniced, true);
        if moved > 0 || !low_unit_list.is_empty() || nices_after != nices_before {
            write_state(&st);
        }

        let failed: BTreeSet<String> = freeze_units(&planned_units, &mut st).into_iter().collect();
        let mut sig_pids = Vec::new();
        for k in &keys {
            if let Some(a) = by.get(k) {
                let u = a.get("unit").and_then(Value::as_str).unwrap_or("");
                if u.is_empty() || failed.contains(u) {
                    sig_pids.extend(json_u32_vec(a.get("pids")));
                }
            }
        }
        if !sig_pids.is_empty() {
            let mut pf2: BTreeSet<u32> = json_u32_vec(st.get("frozen")).into_iter().collect();
            pf2.extend(json_u32_vec(st.get("planned_frozen")));
            pf2.extend(sig_pids.iter().copied());
            st["planned_frozen"] = json!(pf2.iter().copied().collect::<Vec<_>>());
            record_starts(&sig_pids, &mut st);
            write_state(&st);
        }

        let unit_frozen_count: usize = unit_keys
            .iter()
            .filter_map(|k| {
                let a = by.get(k)?;
                let u = a.get("unit")?.as_str()?;
                if failed.contains(u) {
                    None
                } else {
                    Some(json_u32_vec(a.get("pids")).len())
                }
            })
            .sum();
        let n = freeze(&sig_pids, &mut st) + unit_frozen_count;
        if let Some(obj) = st.as_object_mut() {
            obj.remove("planned_frozen");
            obj.remove("planned_units");
        }
        write_state(&st);
        write_sched_state(true, &sched_games);
        if !cur_games.is_empty() && freezer::is_enabled_in(settings) {
            let _ = freezer::freeze_for_active_games(&cur_games, settings);
        }

        let win_details = x11_probe::window_details();
        let focus_target = focus::detect_focus_target(&procs, &win_details, settings, true, now)
            .unwrap_or(focus::FocusTarget {
                profile: focus::FocusProfile::Manual,
                app: "manual".to_string(),
                pid: None,
            });
        let focus_state = focus::engage(&focus_target, settings);

        (keys, low_keys, effective_split, delegated, n, moved, focus_state)
    };

    let paused = jobs::pause_all(settings);
    if !paused.is_empty() {
        let _lk = sys::FileLock::lock_blocking(&lock_file_path());
        let mut st2 = read_state();
        if st2.get("on").and_then(Value::as_bool).unwrap_or(false) {
            st2["paused_jobs"] = Value::Object(paused.clone());
            write_state(&st2);
        }
    }

    journal(
        true,
        &json!({
            "apps": keys,
            "lowered": low_keys,
            "split": split_flag,
            "frozen": n_frozen,
            "moved": moved,
            "paused": paused,
        }),
    );

    let mut parts = vec![format!("{} app(s) frozen", keys.len())];
    if !low_keys.is_empty() {
        parts.push(format!("{} lowered", low_keys.len()));
    }
    if split_flag {
        parts.push(i18n::tr("game on its own CPUs").to_string());
    } else if delegated {
        parts.push(i18n::tr("Auto (NFUA Scheduler)").to_string());
    }
    let mut out = json!({
        "ok": true,
        "on": true,
        "frozen": n_frozen,
        "apps": keys,
        "lowered": low_keys,
        "moved_threads": moved,
        "sched_ext_delegated": delegated,
        "focus_profile": focus_state.profile.map(focus::FocusProfile::as_str),
        "auto_focus_active": focus_state.active,
        "say": format!("{}: {}", i18n::tr("Game Mode on"), parts.join(", ")),
    });
    if let Some(pf) = preflight(Duration::from_millis(220)) {
        out["preflight"] = pf;
    }
    out
}

fn off_locked(reason: &str) -> (Value, Option<Map<String, Value>>) {
    let mut st = read_state();
    let mut tracked: BTreeSet<u32> = json_u32_vec(st.get("frozen")).into_iter().collect();
    tracked.extend(json_u32_vec(st.get("planned_frozen")));
    let mut tracked_units: BTreeSet<String> = BTreeSet::new();
    for f in ["frozen_units", "planned_units"] {
        if let Some(arr) = st.get(f).and_then(Value::as_array) {
            for u in arr.iter().filter_map(Value::as_str) {
                tracked_units.insert(u.to_string());
            }
        }
    }
    let extra_keys: Vec<String> = st
        .get("apps")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default();

    let mut n = restore_units(&mut st) + thaw(&mut st);
    n += thaw_stopped_apps(None, None, &tracked, &tracked_units, &extra_keys);
    let cg_thaw = freezer::thaw_default_ledger();
    n += cg_thaw.thawed_cgroups.len();
    let back = unsplit(&mut st);
    let nices_back = restore_nices(&mut st);
    clear_heavy();
    let _ = fs::remove_file(enforce_path());
    let was = st.get("on").and_then(Value::as_bool).unwrap_or(false) || n > 0 || back > 0;
    let paused = st.get("paused_jobs").and_then(Value::as_object).cloned();

    write_state(&json!({"on": false}));
    write_sched_state(false, &[]);
    if was {
        journal(
            false,
            &json!({
                "reason": reason,
                "thawed": n,
                "restored": back,
                "nices_restored": nices_back,
                "resumed": paused.clone().unwrap_or_default(),
            }),
        );
    }

    let display_reason = i18n::tr_dyn(reason).into_owned();
    let say = if reason == "user" {
        i18n::tr("Game Mode off").to_string()
    } else {
        format!("{} ({display_reason})", i18n::tr("Game Mode off"))
    };
    let res = json!({
        "ok": true,
        "on": false,
        "thawed": n,
        "restored_threads": back,
        "restored_nices": nices_back,
        "reason": if reason == "user" { String::new() } else { display_reason },
        "say": say,
    });
    (res, paused)
}

pub fn off(reason: &str, force_dry: bool) -> Value {
    if force_dry || !may_act() {
        return json!({
            "ok": false,
            "dry_run": true,
            "say": i18n::tr("automation session: nothing changed"),
        });
    }
    let (res, paused) = {
        let _lk = sys::FileLock::lock_blocking(&lock_file_path());
        off_locked(reason)
    };
    if let Some(p) = paused {
        if !p.is_empty() {
            jobs::resume_all(&p, &read_settings());
        }
    }
    let _ = focus::disengage();
    res
}

pub fn toggle(force_dry: bool) -> Value {
    if read_state().get("on").and_then(Value::as_bool).unwrap_or(false) {
        off("user", force_dry)
    } else {
        on(None, None, force_dry)
    }
}

// ------------------------------------------------------------------ watcher tick

struct TickCounter {
    n: u64,
    games: Option<BTreeSet<u32>>,
}

static TICK_STATE: Mutex<TickCounter> = Mutex::new(TickCounter { n: 0, games: None });

pub fn tick(full_override: Option<bool>) -> Value {
    if !may_act() {
        return read_state();
    }
    let st = read_state();
    if !st.get("on").and_then(Value::as_bool).unwrap_or(false) {
        return st;
    }
    let procs = processes(true);
    let now = now_epoch();
    let (games, has_window, cpu_active) = active_game_pids(&procs, None, now);

    // Kept for the tick counter / game-set history; enforcement no longer skips
    // threads between full passes.
    let _full = {
        let mut ts = TICK_STATE.lock().unwrap();
        ts.n += 1;
        let f = full_override
            .unwrap_or_else(|| ts.n.is_multiple_of(FULL_EVERY) || ts.games.as_ref() != Some(&games));
        ts.games = Some(games.clone());
        f
    };

    let settings = read_settings();
    let win_details = x11_probe::window_details();
    let _ = focus::sync(&procs, &win_details, &settings, true, &[], now);
    if !games.is_empty() {
        let game_seen = st.get("game_seen").and_then(Value::as_bool).unwrap_or(false);
        let prev_gpids: BTreeSet<u32> = json_u32_vec(st.get("game_pids")).into_iter().collect();
        let gwl = st.get("game_window_last").and_then(Value::as_f64).unwrap_or(0.0);
        let gl = st.get("game_last").and_then(Value::as_f64).unwrap_or(0.0);
        if !game_seen
            || prev_gpids != games
            || (has_window && now - gwl > 60.0)
            || ((has_window || cpu_active) && now - gl > 60.0)
        {
            let _lk = sys::FileLock::lock_blocking(&lock_file_path());
            let mut st2 = read_state();
            if !st2.get("on").and_then(Value::as_bool).unwrap_or(false) {
                return st2;
            }
            st2["game_seen"] = json!(true);
            st2["game_pids"] = json!(games.iter().copied().collect::<Vec<_>>());
            if has_window {
                st2["game_window_last"] = json!(now);
            }
            if has_window || cpu_active || st2.get("game_last").is_none() {
                st2["game_last"] = json!(now);
            }
            write_state(&st2);
            let sched_games = filter_game_pids_for_sched(&games, &procs);
            write_sched_state(true, &sched_games);
        }
        if !has_window {
            let cur = read_state();
            remind(&cur, &settings, Some(now), true);
        }
        {
            let _lk = sys::FileLock::lock_blocking(&lock_file_path());
            let st_chk = read_state();
            let settings_chk = read_settings();
            if st_chk.get("on").and_then(Value::as_bool).unwrap_or(false)
                && freezer::is_enabled_in(&settings_chk)
            {
                let _ = freezer::freeze_for_active_games_checked(&games, &settings_chk, || {
                    read_state().get("on").and_then(Value::as_bool).unwrap_or(false)
                        && freezer::is_enabled_in(&read_settings())
                });
            }
        }
    } else if st.get("game_seen").and_then(Value::as_bool).unwrap_or(false)
        && settings
            .get("stop_with_game")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    {
        let r = off("the game quit", false);
        feedback::show(&r, Some(&settings));
        return read_state();
    } else {
        if !json_u32_vec(st.get("game_pids")).is_empty() {
            write_sched_state(true, &[]);
        }
        {
            let _lk = sys::FileLock::lock_blocking(&lock_file_path());
            let _ = freezer::thaw_default_ledger();
        }
        remind(&st, &settings, Some(now), false);
    }

    // Strict enforcement on every tick: masks and nices are re-checked for every
    // thread (read-only first), and only drifted ones are written back.
    // When delegated to `nfua-sched` (`auto` mode), skip hard `sched_setaffinity` pinning
    // while keeping nice tuning, Focus Assist, and `sched.json` export active.
    let st_now = read_state();
    let has_split = st_now.get("split").and_then(Value::as_bool).unwrap_or(false);
    let has_low = !json_u32_vec(st_now.get("low_pids")).is_empty();
    let delegated = st_now
        .get("sched_ext_delegated")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| sched_ext_delegated_for(&settings));
    let _lk = sys::FileLock::lock_blocking(&lock_file_path());
    let mut st2 = read_state();
    if !st2.get("on").and_then(Value::as_bool).unwrap_or(false) {
        return st2;
    }
    let stats = if !delegated && (has_split || has_low) {
        split_now(&mut st2, &procs, true)
    } else {
        SplitStats::default()
    };
    let skip: BTreeSet<u32> = {
        let kids = children_map(&procs);
        let mut s = pid_tree_set(&st2, "leave_pids", &procs, &kids);
        s.extend(games.iter().copied());
        s
    };
    let heavy = heavy_pids(&procs, &skip);
    let nices_before = st2.get("nices").and_then(Value::as_object).map(|m| m.len()).unwrap_or(0);
    let masks_before = st_now.get("masks").and_then(Value::as_object).map(|m| m.len()).unwrap_or(0);
    let reniced = renice_now(&mut st2, &procs, &heavy, &settings, sys::nice_floor());
    let nices_after = st2.get("nices").and_then(Value::as_object).map(|m| m.len()).unwrap_or(0);
    let masks_after = st2.get("masks").and_then(Value::as_object).map(|m| m.len()).unwrap_or(0);
    if masks_after != masks_before || nices_after != nices_before {
        write_state(&st2);
    }
    note_enforce(&stats, reniced, false);
    st2
}

// ------------------------------------------------------------------ --run helpers

pub fn bench_next(settings_opt: Option<&Value>) -> Option<&'static str> {
    let owned;
    let settings = match settings_opt {
        Some(s) => s,
        None => {
            owned = read_settings();
            &owned
        }
    };
    let b = settings.get("bench")?.as_object()?;
    let game = b.get("game")?.as_str()?;
    if game.is_empty() {
        return None;
    }
    let per_mode = b.get("per_mode").and_then(Value::as_u64).unwrap_or(5) as usize;
    let since = b.get("since").and_then(Value::as_f64).unwrap_or(0.0);
    let rs = mangolog::runs(&logs_dir(), mode_between);
    mangolog::next_mode(&rs, game, per_mode, since)
}

pub fn run_begin(pid: u32) -> bool {
    if !may_act() {
        return false;
    }
    let mut started = false;
    let already_on = read_state().get("on").and_then(Value::as_bool).unwrap_or(false);
    if !already_on && bench_next(None) != Some("normal") {
        let r = on(None, None, false);
        started = r.get("on").and_then(Value::as_bool).unwrap_or(false);
        if started {
            feedback::show(&r, None);
        }
    }
    let _lk = sys::FileLock::lock_blocking(&lock_file_path());
    let mut st = read_state();
    if st.get("on").and_then(Value::as_bool).unwrap_or(false) {
        let mut runs: BTreeSet<u32> = json_u32_vec(st.get("runs"))
            .into_iter()
            .filter(|&p| sys::alive(p))
            .collect();
        runs.insert(pid);
        st["runs"] = json!(runs.iter().copied().collect::<Vec<_>>());
        if started {
            st["run_started"] = json!(true);
        }
        write_state(&st);
    }
    started
}

pub fn run_end(pid: u32) -> bool {
    if !may_act() {
        return false;
    }
    let (last, was_on, run_started) = {
        let _lk = sys::FileLock::lock_blocking(&lock_file_path());
        let mut st = read_state();
        let runs: Vec<u32> = json_u32_vec(st.get("runs"))
            .into_iter()
            .filter(|&p| p != pid && sys::alive(p))
            .collect();
        let last = runs.is_empty();
        let was_on = st.get("on").and_then(Value::as_bool).unwrap_or(false);
        let run_started = st.get("run_started").and_then(Value::as_bool).unwrap_or(false);
        if was_on {
            st["runs"] = json!(runs);
            write_state(&st);
        }
        (last, was_on, run_started)
    };
    if last && was_on && run_started {
        let r = off("the game quit", false);
        feedback::show(&r, None);
        return true;
    }
    false
}

// ------------------------------------------------------------------ reminder & status

pub fn remind(st: &Value, settings: &Value, now_opt: Option<f64>, window_only: bool) -> bool {
    let every = settings
        .get("remind_after_min")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        * 60.0;
    if every <= 0.0 {
        return false;
    }
    let now = now_opt.unwrap_or_else(now_epoch);
    let last_game = if window_only {
        st.get("game_window_last")
            .and_then(Value::as_f64)
            .or_else(|| st.get("since").and_then(Value::as_f64))
            .unwrap_or(now)
    } else {
        st.get("game_last")
            .and_then(Value::as_f64)
            .or_else(|| st.get("since").and_then(Value::as_f64))
            .unwrap_or(now)
    };
    let reminded = st.get("reminded").and_then(Value::as_f64).unwrap_or(0.0);
    if now - last_game < every || now - reminded < every {
        return false;
    }
    let n = st
        .get("frozen")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    let mins = ((now - last_game) / 60.0).floor() as u64;
    let body = format!(
        "No game has run for {mins} minutes, and {n} process(es) are still frozen. Win+G or `{APP} --off` turns Game Mode off."
    );
    notify(i18n::tr("Game Mode is still on"), &body);
    let _lk = sys::FileLock::lock_blocking(&lock_file_path());
    let mut st2 = read_state();
    if st2.get("on").and_then(Value::as_bool).unwrap_or(false) {
        st2["reminded"] = json!(now);
        write_state(&st2);
    }
    true
}

pub fn notify(title: &str, body: &str) {
    let app_flag = format!("--app-name={}", i18n::tr("Game Mode"));
    let _ = Command::new("notify-send")
        .args([
            &app_flag,
            &format!("--icon={APP}"),
            title,
            body,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub fn status() -> Value {
    let st = read_state();
    let settings = read_settings();
    let cpu_mode = settings
        .get("cpu_mode")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .to_string();
    let policy = focus::FocusPolicy::from_settings(&settings);
    let fstate = focus::read_focus_state();
    let frozen_n = st
        .get("frozen")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    let saved_masks = st
        .get("masks")
        .and_then(Value::as_object)
        .map(|m| m.len())
        .unwrap_or(0);
    let on = st.get("on").and_then(Value::as_bool).unwrap_or(false);
    let procs = processes(false);
    let games = game_pids(Some(&procs));
    let split = st.get("split").and_then(Value::as_bool).unwrap_or(false);
    let sched_ext_delegated = if on {
        st.get("sched_ext_delegated")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| sched_ext_delegated_for(&settings))
    } else {
        sched_ext_delegated_for(&settings)
    };
    let default_topo = topo::choose(&json!({}), Some(sys::num_cpus()), None);
    let game_cpus = json_cpu_set(st.get("game_cpus"), &default_topo.game);
    let rest_cpus = json_cpu_set(st.get("rest_cpus"), &default_topo.rest);
    let live = live_enforcement(&procs, &games, on && split, &game_cpus);
    let enf = read_enforce();
    let cpu_list = |s: &BTreeSet<usize>| -> Value {
        if on && split {
            json!(s.iter().copied().collect::<Vec<_>>())
        } else {
            json!([])
        }
    };
    let floor = sys::nice_floor();
    json!({
        "on": on,
        "detected_games": live.games,
        "game_cpus": cpu_list(&game_cpus),
        "rest_cpus": cpu_list(&rest_cpus),
        "pinned_game_threads": live.pinned_game_threads,
        "pinned_bg_threads": if on { enf.get("pinned_bg_threads").cloned().unwrap_or(json!(0)) } else { json!(0) },
        "reniced_bg": reniced_bg(&st),
        "re_enforced": if on { enf.get("re_enforced").cloned().unwrap_or(json!(0)) } else { json!(0) },
        "enforced_at": enf.get("at").cloned().unwrap_or(Value::Null),
        "nice_floor": floor,
        "nice_note": if floor > 0 {
            i18n::tr("background apps keep their priority: this account may not undo a lowered priority (raise the nice limit to allow it)")
        } else {
            ""
        },
        "since": st.get("since").cloned().unwrap_or(Value::Null),
        "apps": st.get("apps").cloned().unwrap_or_else(|| json!([])),
        "frozen": frozen_n,
        "split": st.get("split").and_then(Value::as_bool).unwrap_or(false),
        "sched_ext_delegated": sched_ext_delegated,
        "cpu_mode": cpu_mode,
        "focus_profile": fstate.profile.map(focus::FocusProfile::as_str),
        "focus_profile_label": fstate.profile.map(focus::FocusProfile::label),
        "auto_focus_active": fstate.active,
        "auto_focus_app": if fstate.active && !fstate.app.is_empty() { Value::String(fstate.app) } else { Value::Null },
        "auto_focus_dnd": policy.auto_focus_dnd,
        "auto_pause_wallpaper": policy.auto_pause_wallpaper,
        "cgroup_freeze": freezer::is_enabled_in(&settings),
        "cgroup_freezer": freezer::status_json(&settings),
        "settings": {
            "cpu_mode": cpu_mode,
            "auto_focus_dnd": policy.auto_focus_dnd,
            "auto_pause_wallpaper": policy.auto_pause_wallpaper,
            "cgroup_freeze": freezer::is_enabled_in(&settings),
        },
        "saved_masks": saved_masks,
        "may_act": may_act(),
        "kept": st.get("kept").cloned().unwrap_or_else(|| json!({})),
        "watcher": watcher_alive(Some(&st)),
        "lowered": st.get("lowered").cloned().unwrap_or_else(|| json!([])),
        "frozen_units": st.get("frozen_units").cloned().unwrap_or_else(|| json!([])),
        "game_running": !games.is_empty(),
        "logs": logs_dir().to_string_lossy().to_string(),
    })
}

struct LiveEnforcement {
    games: Vec<Value>,
    pinned_game_threads: usize,
}

/// Read-only look at the detected game processes: thread count and how many
/// threads sit exactly on the game CPUs right now.
fn live_enforcement(
    procs: &BTreeMap<u32, Proc>,
    games: &BTreeSet<u32>,
    check_pins: bool,
    game_cpus: &BTreeSet<usize>,
) -> LiveEnforcement {
    let mut out = LiveEnforcement {
        games: Vec::new(),
        pinned_game_threads: 0,
    };
    for &pid in games {
        let Some(p) = procs.get(&pid) else { continue };
        if is_game_helper(&p.comm, &p.argv) {
            continue;
        }
        let t = tids(pid);
        let pinned = if check_pins {
            t.iter()
                .filter(|&&tid| sys::get_affinity(tid).as_ref() == Some(game_cpus))
                .count()
        } else {
            0
        };
        out.pinned_game_threads += pinned;
        let name = p
            .argv
            .first()
            .and_then(|a| {
                let norm = a.replace('\\', "/");
                Path::new(&norm).file_name()?.to_str().map(String::from)
            })
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| p.comm.clone());
        out.games.push(json!({
            "pid": pid,
            "name": name,
            "threads": t.len(),
            "pinned_threads": pinned,
        }));
    }
    out
}

pub fn results() -> Value {
    let folder = logs_dir();
    let rs = mangolog::runs(&folder, mode_between);
    let cmp = mangolog::compare(&rs, None, "normal", "game");
    json!({
        "folder": folder.to_string_lossy().to_string(),
        "runs": rs,
        "compare": cmp,
    })
}

#[cfg(test)]
mod p3_synergy_tests {
    use super::*;

    fn mk_proc(pid: u32, comm: &str, argv: &[&str], exe: &str, game: bool) -> Proc {
        Proc {
            pid,
            ppid: 1,
            comm: comm.into(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            exe: exe.into(),
            state: 'S',
            game,
            jiffies: 100,
            start_ticks: "100".into(),
        }
    }

    #[test]
    fn sched_ext_delegation_respects_cpu_mode() {
        assert!(sched_ext_delegated_with(&json!({"cpu_mode": "auto"}), true));
        assert!(sched_ext_delegated_with(&json!({}), true));
        assert!(!sched_ext_delegated_with(&json!({"cpu_mode": "auto"}), false));
        assert!(!sched_ext_delegated_with(&json!({"cpu_mode": "manual"}), true));
        assert!(!sched_ext_delegated_with(&json!({"cpu_mode": "off"}), true));

        // split_now short-circuits cleanly when state carries sched_ext_delegated: true
        let mut st = json!({"on": true, "split": true, "sched_ext_delegated": true});
        let procs = BTreeMap::new();
        assert_eq!(split_now(&mut st, &procs, true), SplitStats::default());
    }

    #[test]
    fn sched_json_filters_game_helpers_and_writes_tiny_payload() {
        let mut procs = BTreeMap::new();
        procs.insert(100, mk_proc(100, "dota2", &["/games/dota2"], "/games/dota2", true));
        procs.insert(101, mk_proc(101, "wineserver", &["wineserver"], "/usr/bin/wineserver", true));
        procs.insert(
            102,
            mk_proc(102, "explorer.exe", &[r"C:\sys32\explorer.exe"], "/usr/bin/wine", true),
        );
        procs.insert(
            103,
            mk_proc(
                103,
                "crashpad_handle",
                &["/games/crashpad_handler"],
                "/games/crashpad_handler",
                true,
            ),
        );
        procs.insert(104, mk_proc(104, "Overwatch.exe", &[r"C:\Overwatch.exe"], "/usr/bin/wine", true));

        let raw: BTreeSet<u32> = [100, 101, 102, 103, 104].into();
        let filtered = filter_game_pids_for_sched(&raw, &procs);
        assert_eq!(filtered, vec![100, 104]);

        let tmp = env::temp_dir().join(format!("nfua-gm-sched-json-{}.json", std::process::id()));
        write_sched_state_to(&tmp, true, &filtered);
        let txt = fs::read_to_string(&tmp).unwrap();
        assert!(txt.len() < 256, "sched.json must stay tiny: {txt}");
        let v: Value = serde_json::from_str(&txt).unwrap();
        assert_eq!(v, json!({"on": true, "game_pids": [100, 104]}));

        write_sched_state_to(&tmp, false, &filtered);
        let v_off: Value = serde_json::from_str(&fs::read_to_string(&tmp).unwrap()).unwrap();
        assert_eq!(v_off, json!({"on": false, "game_pids": []}));
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn voice_and_audio_apps_exempt_from_bg_nice() {
        for (comm, exe) in [
            ("Discord", "/opt/discord/Discord"),
            ("discord", "/usr/bin/discord"),
            ("vesktop", "/usr/bin/vesktop"),
            ("teamspeak3", "/opt/ts3/teamspeak3"),
            ("TeamSpeak", "/opt/ts/teamspeak5"),
            ("mumble", "/usr/bin/mumble"),
            ("obs", "/usr/bin/obs"),
            ("easyeffects", "/usr/bin/easyeffects"),
            ("pipewire", "/usr/bin/pipewire"),
        ] {
            let p = mk_proc(500, comm, &[exe], exe, false);
            assert!(nice_exempt_audio_voice(&p), "{comm} must be exempt from BG_NICE");
        }
        let bg = mk_proc(501, "indexer", &["/usr/bin/indexer"], "/usr/bin/indexer", false);
        assert!(!nice_exempt_audio_voice(&bg));
    }

    #[test]
    fn topo_layout_cache_avoids_reparsing_sysfs() {
        let _ = topo::Layout::read(None);
        let misses_before = topo::layout_cache_misses();
        let _ = topo::Layout::read(None);
        let _ = topo::choose(&json!({}), Some(sys::num_cpus()), None);
        let _ = topo::choose(&json!({}), Some(sys::num_cpus()), None);
        assert_eq!(
            topo::layout_cache_misses(),
            misses_before,
            "repeated topo reads must hit cache without re-parsing /sys"
        );
    }
}
