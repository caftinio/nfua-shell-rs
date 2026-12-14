//! Crash-safe Potato Mode engine for NFUA OS.
//!
//! Strips the desktop down to bare essentials on demand and restores every change cleanly:
//! 1. Solid `#000000` black wallpaper, live wallpaper off, desktop icons hidden (full wallpaper
//!    snapshot — mode, picture, style, colour, live engine, icons — restored exactly).
//! 2. `SIGSTOP`-freezes non-essential user apps (pre-freeze durable snapshot with PID + `/proc/pid/stat`
//!    start_ticks so recycled PIDs can never be signalled on thaw). Only PIDs Potato froze are thawed.
//! 3. Optional (off by default) kernel pagecache drop + memory compaction.
//! 4. Engages Game Mode (`nfua-sched` esports CCD isolation).
//! 5. Optional (off by default) polite `WM_DELETE_WINDOW` close for non-excluded background windows.
//!
//! The state (with the boot it belongs to) is written BEFORE anything is changed, so a crash or a
//! reboot can always be undone: `nfua-potato --recover` runs at session start.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use nfua_common_rs::config;
use nfua_common_rs::protected::{self, Protection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt, EventMask, Window,
};
use x11rb::rust_connection::RustConnection;

use crate::l10n::{t, tf};

/// Core OS, portal, FUSE, audio, shell, and game-runtime process prefixes never frozen or closed.
/// Checked against BOTH `/proc/<pid>/comm` (which Linux truncates to 15 chars!) and `argv[0]` basename.
const PROTECTED_PREFIXES: &[&str] = &[
    // Steam / Proton / Wine / game launchers & runtimes
    "steam",
    "reaper",
    "srt-",
    "pv-",
    "pressure-vessel",
    "capsule-",
    "fossilize",
    "bwrap",
    "wineserver",
    "wine",
    "gamescope",
    "gamemoderun",
    "mangohud",
    "overwatch",
    "dota2",
    "cs2",
    "hl2_linux",
    "crashmailer",
    "x86_64-linux-gn",
    "i386-linux-gnu",
    // XDG portals, FUSE, D-Bus, audio, keyring, accessibility, SSH (freezing these deadlocks launches!)
    "xdg-",
    "gvfs",
    "dconf",
    "at-spi",
    "dbus",
    "pipewire",
    "wireplumber",
    "pulseaudio",
    "pactl",
    "gnome-keyring",
    "ssh",
    "gpg-agent",
    "polkit",
    "systemd",
    // Every NFUA OS process: shell, file dialog portal, search, remote, phone link, HUD,
    // scheduler, input guards… Freezing any of them stalls the desktop or the game launch.
    "nfua-",
    // Agent / editor apps and their helpers.
    "claude",
    "cowork-",
    "antigravity",
    "language_server",
    // Input methods (a frozen IME blocks typing in every window).
    "ibus",
    "fcitx",
];

/// App groups (see `derive_app_key`) that are never frozen, whichever process of theirs matched.
const PROTECTED_APP_KEYS: &[&str] = &["claude", "antigravity"];

/// Desktop defaults used when `nfua/desktop/config.json` (or a key in it) is missing.
const DEFAULT_WP_MODE: &str = "";
const DEFAULT_WP_STYLE: &str = "fill";
const DEFAULT_WP_COLOR: &str = "#000000";
const DEFAULT_WP_LIVE: &str = "off";
const WP_MODES: &[&str] = &["", "picture", "color", "slideshow"];
const WP_STYLES: &[&str] = &["fill", "fit", "stretch", "center", "tile", "span"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PotatoConfig {
    pub wallpaper_black: bool,
    pub freeze_bg_apps: bool,
    pub clean_ram: bool,
    pub game_mode: bool,
    pub close_bg_windows: bool,
    pub excluded: BTreeSet<String>,
}

impl Default for PotatoConfig {
    fn default() -> Self {
        Self {
            wallpaper_black: true,
            freeze_bg_apps: true,
            clean_ram: false,
            game_mode: true,
            close_bg_windows: false,
            excluded: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct MemSnap {
    pub total_mb: u64,
    pub used_mb: u64,
    pub available_mb: u64,
    pub cached_mb: u64,
    pub swap_used_mb: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrozenPid {
    pub pid: u32,
    pub start_ticks: u64,
    pub app: String,
}

/// Full snapshot of the desktop's wallpaper object plus the icon switch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopSnap {
    pub mode: String,
    pub color: String,
    pub image: String,
    pub style: String,
    pub live: String,
    pub show_icons: bool,
}

impl Default for DesktopSnap {
    fn default() -> Self {
        Self {
            mode: DEFAULT_WP_MODE.into(),
            color: DEFAULT_WP_COLOR.into(),
            image: String::new(),
            style: DEFAULT_WP_STYLE.into(),
            live: DEFAULT_WP_LIVE.into(),
            show_icons: true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PotatoState {
    pub active: bool,
    pub activated_at: u64,
    /// `/proc/sys/kernel/random/boot_id` of the boot Potato Mode was engaged in.
    pub boot_id: String,
    pub before_mem: MemSnap,
    pub after_mem: MemSnap,
    pub frozen: Vec<FrozenPid>,
    pub frozen_gpu_apps: usize,
    pub closed_windows: usize,
    pub desktop_snap: Option<DesktopSnap>,
    pub engaged_gamemode: bool,
    pub ram_reclaim_note: String,
    pub cache_reclaimed_mb: i64,
}

#[derive(Debug, Clone)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    pub start_ticks: u64,
    pub rss_kb: u64,
    pub uses_gpu: bool,
    pub comm: String,
    pub argv: Vec<String>,
    pub app_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowDisposition {
    WillFreeze,
    Frozen,
    Excluded,
    Protected,
}

#[derive(Debug, Clone)]
pub struct AppRow {
    pub app_key: String,
    pub pids: Vec<(u32, u64)>,
    pub rss_mb: u64,
    pub uses_gpu: bool,
    pub frozen_count: usize,
    pub disposition: RowDisposition,
}

#[derive(Debug, Clone)]
pub struct ActionReport {
    pub ok: bool,
    pub summary: String,
}

fn config_home() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
}

pub fn config_path() -> PathBuf {
    config_home().join("nfua/potato/config.json")
}

pub fn state_path() -> PathBuf {
    let base = env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local/state"));
    base.join("nfua/potato/state.json")
}

fn home_dir() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn desktop_config_path() -> PathBuf {
    config_home().join("nfua/desktop/config.json")
}

/// Helper binaries; overridable so tests never touch the real desktop.
fn desktop_bin() -> String {
    env::var("NFUA_POTATO_DESKTOP_BIN").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "nfua-desktop".into())
}

fn gamemode_bin() -> String {
    env::var("NFUA_POTATO_GAMEMODE_BIN").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "nfua-gamemode".into())
}

fn osd_bin() -> String {
    env::var("NFUA_POTATO_OSD_BIN").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "nfua-osd".into())
}

pub fn load_config() -> PotatoConfig {
    fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_config(cfg: &PotatoConfig) -> Result<(), String> {
    write_json_atomic(&config_path(), cfg)
}

pub fn load_state() -> PotatoState {
    fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_state(st: &PotatoState) -> Result<(), String> {
    write_json_atomic(&state_path(), st)
}

fn write_json_atomic<T: Serialize>(path: &Path, val: &T) -> Result<(), String> {
    let dir = path.parent().ok_or("invalid path")?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let body = serde_json::to_string_pretty(val).map_err(|e| e.to_string())?;
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("state.json");
    let tmp = dir.join(format!(".{fname}.tmp.{}", std::process::id()));
    {
        let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        f.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
        f.write_all(b"\n").map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

/// Current kernel boot id (empty when unreadable).
pub fn current_boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Boot time in Unix seconds (`btime` in `/proc/stat`).
fn boot_time_unix() -> Option<u64> {
    let txt = fs::read_to_string("/proc/stat").ok()?;
    txt.lines()
        .find_map(|l| l.strip_prefix("btime "))
        .and_then(|v| v.trim().parse().ok())
}

/// True when an active Potato state belongs to an earlier boot and must be undone.
///
/// States written before the boot id was stored fall back to the activation time vs boot time.
pub fn needs_recovery(st: &PotatoState, cur_boot_id: &str, boot_time: Option<u64>) -> bool {
    if !st.active {
        return false;
    }
    if !st.boot_id.is_empty() && !cur_boot_id.is_empty() {
        return st.boot_id != cur_boot_id;
    }
    boot_time.is_some_and(|b| st.activated_at < b)
}

pub fn read_mem_snap() -> MemSnap {
    let txt = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let mut kv: HashMap<&str, u64> = HashMap::new();
    for line in txt.lines() {
        if let Some((k, rest)) = line.split_once(':') {
            if let Some(num) = rest.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()) {
                kv.insert(k.trim(), num);
            }
        }
    }
    let total_kb = *kv.get("MemTotal").unwrap_or(&0);
    let avail_kb = *kv.get("MemAvailable").unwrap_or(&0);
    let buffers_kb = *kv.get("Buffers").unwrap_or(&0);
    let cached_kb = *kv.get("Cached").unwrap_or(&0);
    let sreclaim_kb = *kv.get("SReclaimable").unwrap_or(&0);
    let swap_total = *kv.get("SwapTotal").unwrap_or(&0);
    let swap_free = *kv.get("SwapFree").unwrap_or(&0);
    MemSnap {
        total_mb: total_kb / 1024,
        used_mb: total_kb.saturating_sub(avail_kb) / 1024,
        available_mb: avail_kb / 1024,
        cached_mb: (buffers_kb + cached_kb + sreclaim_kb) / 1024,
        swap_used_mb: swap_total.saturating_sub(swap_free) / 1024,
    }
}

/// Parse `(state, ppid, start_ticks)` from `/proc/<pid>/stat` safely even when `comm` holds spaces or `)`.
pub fn parse_proc_stat(stat_txt: &str) -> Option<(char, u32, u64)> {
    let rparen = stat_txt.rfind(')')?;
    let after = stat_txt.get(rparen + 2..)?;
    let mut parts = after.split_whitespace();
    let state = parts.next()?.chars().next()?;
    let ppid = parts.next()?.parse::<u32>().ok()?;
    // Fields after `state` (field 3): ppid is field 4 (index 1); starttime is field 22 (index 19 after state -> skip 17 more).
    let start_ticks = parts.nth(17)?.parse::<u64>().ok()?;
    Some((state, ppid, start_ticks))
}

pub fn read_pid_start_ticks(pid: u32) -> Option<u64> {
    let txt = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat(&txt).map(|(_, _, st)| st)
}

fn read_pid_uid_and_rss(pid: u32) -> Option<(u32, u64)> {
    let txt = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let mut uid = None;
    let mut rss = 0u64;
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            uid = rest.split_whitespace().next().and_then(|s| s.parse::<u32>().ok());
        } else if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        }
    }
    Some((uid?, rss))
}

fn derive_app_key(comm: &str, argv: &[String]) -> String {
    let lower = comm.to_ascii_lowercase();
    if lower.starts_with("chrome") || lower.starts_with("chromium") || argv.iter().any(|a| a.contains("/chrome")) {
        return "chrome".into();
    }
    if lower.starts_with("firefox") || lower == "web content" || lower == "isolated web co" {
        return "firefox".into();
    }
    if lower.contains("discord") {
        return "discord".into();
    }
    if lower.contains("telegram") {
        return "telegram".into();
    }
    // The CLI runs as a version-named binary (`…/claude/versions/2.1.330`): match the path too.
    if lower.contains("claude")
        || lower.starts_with("cowork-")
        || argv.first().is_some_and(|a| a.contains("/claude/versions/"))
    {
        return "claude".into();
    }
    if lower.contains("antigravity") || lower.starts_with("language_server") {
        return "antigravity".into();
    }
    if lower.starts_with("code") || argv.first().is_some_and(|a| a.contains("/vscode")) {
        return "vscode".into();
    }
    if lower.starts_with("obs") {
        return "obs".into();
    }
    if lower.starts_with("mpv") || lower.contains("supermpv") {
        return "mpv".into();
    }
    if lower.contains("qbittorrent") {
        return "qbittorrent".into();
    }
    if !comm.is_empty() {
        comm.to_string()
    } else if let Some(a0) = argv.first() {
        Path::new(a0)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".into())
    } else {
        "unknown".into()
    }
}

fn ancestor_chain(start_pid: u32, ppid_map: &HashMap<u32, u32>) -> HashSet<u32> {
    let mut set = HashSet::new();
    let mut cur = start_pid;
    for _ in 0..64 {
        if cur <= 1 || !set.insert(cur) {
            break;
        }
        match ppid_map.get(&cur).copied() {
            Some(p) if p > 1 => cur = p,
            _ => break,
        }
    }
    set
}

fn is_game_or_core(comm: &str, argv: &[String]) -> bool {
    let low = comm.to_ascii_lowercase();
    let argv0_base = argv
        .first()
        .and_then(|a| Path::new(a).file_name())
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if PROTECTED_PREFIXES.iter().any(|&p| low.starts_with(p) || argv0_base.starts_with(p)) {
        return true;
    }
    if low.ends_with(".exe") || argv0_base.ends_with(".exe") {
        return true;
    }
    argv.iter().any(|a| {
        let al = a.to_ascii_lowercase();
        al.contains("/steamapps/")
            || al.contains("/steam-runtime")
            || al.contains("/ubuntu12_32/")
            || al.contains("/ubuntu12_64/")
            || al.contains("pressure-vessel")
            || al.contains("proton")
            || al.contains("gamescope")
            || al.contains("antigravity-dot-theme")
            || al.contains("/claude/versions/")
            || al.contains("snip-print-watch")
    })
}

/// True for GPU device nodes: NVIDIA (`/dev/nvidia*`, incl. `nvidia-rs` nodes) and DRM
/// render or primary nodes (`/dev/dri/renderD*`, `/dev/dri/card*`).
fn is_gpu_node(target: &str) -> bool {
    target.starts_with("/dev/nvidia")
        || target.starts_with("/dev/dri/renderD")
        || target.starts_with("/dev/dri/card")
}

/// Fast, zero-subprocess check whether `pid` holds an open GPU device node. Every open file is
/// checked: browsers and games can hold thousands of descriptors before their GPU node.
fn pid_uses_gpu(pid: u32) -> bool {
    let Ok(rd) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    rd.flatten().any(|ent| {
        fs::read_link(ent.path()).is_ok_and(|target| is_gpu_node(&target.to_string_lossy()))
    })
}

/// Collect every PID that is a descendant of any Steam / game-runtime root so child helpers
/// (`srt-*`, `bwrap`, `x86_64-linux-gnu-*`, shader compilers, wine/proton processes) are never frozen.
fn game_descendant_pids(procs: &[ProcEntry], ppid_map: &HashMap<u32, u32>) -> HashSet<u32> {
    let roots: HashSet<u32> = procs
        .iter()
        .filter(|p| {
            let low = p.comm.to_ascii_lowercase();
            low.starts_with("steam")
                || low.starts_with("reaper")
                || low.starts_with("pressure-vessel")
                || low.starts_with("gamescope")
                || low.starts_with("wineserver")
                || low.ends_with(".exe")
        })
        .map(|p| p.pid)
        .collect();
    let mut out = roots.clone();
    if roots.is_empty() {
        return out;
    }
    for p in procs {
        let mut cur = p.pid;
        for _ in 0..32 {
            if out.contains(&cur) {
                out.insert(p.pid);
                break;
            }
            match ppid_map.get(&cur).copied() {
                Some(parent) if parent > 1 && parent != cur => cur = parent,
                _ => break,
            }
        }
    }
    out
}

pub fn scan_user_procs() -> Vec<ProcEntry> {
    // SAFETY: geteuid is always safe.
    let my_uid = unsafe { libc::geteuid() };
    let Ok(rd) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid <= 2 {
            continue;
        }
        let Some((uid, rss_kb)) = read_pid_uid_and_rss(pid) else {
            continue;
        };
        if uid != my_uid {
            continue;
        }
        let Ok(stat_txt) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((state, ppid, start_ticks)) = parse_proc_stat(&stat_txt) else {
            continue;
        };
        if state == 'Z' {
            continue;
        }
        let (comm, argv) = protected::read_comm_and_cmdline(pid);
        let app_key = derive_app_key(&comm, &argv);
        let uses_gpu = pid_uses_gpu(pid);
        out.push(ProcEntry {
            pid,
            ppid,
            start_ticks,
            rss_kb,
            uses_gpu,
            comm,
            argv,
            app_key,
        });
    }
    out
}

/// Build grouped app rows sorted by RAM descending.
pub fn build_app_rows(cfg: &PotatoConfig, state: &PotatoState) -> Vec<AppRow> {
    let procs = scan_user_procs();
    let ppid_map: HashMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let my_ancestors = ancestor_chain(std::process::id(), &ppid_map);
    let game_tree = game_descendant_pids(&procs, &ppid_map);
    // Only what Potato itself froze counts as frozen: a shell job the user stopped with Ctrl+Z
    // is theirs, not ours.
    let frozen_set: HashSet<(u32, u64)> = state.frozen.iter().map(|f| (f.pid, f.start_ticks)).collect();

    struct Acc {
        pids: Vec<(u32, u64)>,
        rss_kb: u64,
        uses_gpu: bool,
        frozen_count: usize,
        any_protected: bool,
    }
    let mut groups: BTreeMap<String, Acc> = BTreeMap::new();
    for p in procs {
        let is_prot = my_ancestors.contains(&p.pid)
            || game_tree.contains(&p.pid)
            || PROTECTED_APP_KEYS.contains(&p.app_key.as_str())
            || protected::classify_by_names(p.pid, &p.comm, &p.argv) != Protection::None
            || is_game_or_core(&p.comm, &p.argv);
        let is_frozen = frozen_set.contains(&(p.pid, p.start_ticks));
        let acc = groups.entry(p.app_key).or_insert_with(|| Acc {
            pids: Vec::new(),
            rss_kb: 0,
            uses_gpu: false,
            frozen_count: 0,
            any_protected: false,
        });
        acc.pids.push((p.pid, p.start_ticks));
        acc.rss_kb = acc.rss_kb.saturating_add(p.rss_kb);
        acc.uses_gpu |= p.uses_gpu;
        if is_frozen {
            acc.frozen_count += 1;
        }
        if is_prot {
            acc.any_protected = true;
        }
    }

    let mut rows: Vec<AppRow> = groups
        .into_iter()
        .map(|(app_key, acc)| {
            let disposition = if acc.any_protected {
                RowDisposition::Protected
            } else if cfg.excluded.contains(&app_key) {
                RowDisposition::Excluded
            } else if acc.frozen_count > 0 && state.active {
                RowDisposition::Frozen
            } else {
                RowDisposition::WillFreeze
            };
            AppRow {
                app_key,
                pids: acc.pids,
                rss_mb: acc.rss_kb / 1024,
                uses_gpu: acc.uses_gpu,
                frozen_count: acc.frozen_count,
                disposition,
            }
        })
        .collect();

    rows.sort_by(|a, b| {
        let rank = |d: RowDisposition| match d {
            RowDisposition::Frozen => 0,
            RowDisposition::WillFreeze => 1,
            RowDisposition::Excluded => 2,
            RowDisposition::Protected => 3,
        };
        rank(a.disposition)
            .cmp(&rank(b.disposition))
            .then_with(|| b.uses_gpu.cmp(&a.uses_gpu))
            .then_with(|| b.rss_mb.cmp(&a.rss_mb))
            .then_with(|| a.app_key.cmp(&b.app_key))
    });
    rows
}

/// Snapshot the desktop's wallpaper object from its parsed config. Missing file, key or field
/// falls back to the desktop's own defaults, so OFF can always bring the desktop back.
pub fn snap_from_desktop_config(root: &serde_json::Map<String, Value>) -> DesktopSnap {
    let def = DesktopSnap::default();
    let s = |k: &str, d: &str| -> String {
        config::get_in(root, k)
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| d.to_string())
    };
    DesktopSnap {
        mode: s("wallpaper.mode", &def.mode),
        color: s("wallpaper.color", &def.color),
        image: s("wallpaper.image", &def.image),
        style: s("wallpaper.style", &def.style),
        live: s("wallpaper.live", &def.live),
        show_icons: config::get_in(root, "show_icons").and_then(Value::as_bool).unwrap_or(def.show_icons),
    }
}

fn read_desktop_snap() -> DesktopSnap {
    snap_from_desktop_config(&config::read(&desktop_config_path()))
}

fn is_hex_color(c: &str) -> bool {
    c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|ch| ch.is_ascii_hexdigit())
}

/// `nfua-desktop` argument lists that turn the desktop black and hide the icons. One atomic
/// `--set` keeps the picture path in the config untouched (only the mode changes to colour).
pub fn blackout_commands() -> Vec<Vec<String>> {
    vec![vec![
        "--set".into(),
        "wallpaper.live=off".into(),
        "wallpaper.mode=color".into(),
        "wallpaper.color=#000000".into(),
        "show_icons=false".into(),
    ]]
}

/// Older desktops without multi-key `--set`: the same result, step by step.
fn blackout_fallback_commands() -> Vec<Vec<String>> {
    vec![
        vec!["--set".into(), "wallpaper.live=off".into()],
        vec!["--color".into(), "#000000".into()],
        vec!["--icons".into(), "off".into()],
    ]
}

/// `nfua-desktop` argument lists that put `snap` back exactly.
///
/// Picture, slideshow and default (`""`) modes with a picture go through `--set-wallpaper FILE
/// --style S`; one atomic `--set` then restores every field (mode, picture, style, colour, live
/// engine, icons). That last step also works while the desktop is not running yet.
pub fn restore_commands(snap: &DesktopSnap) -> Vec<Vec<String>> {
    let mode = if WP_MODES.contains(&snap.mode.as_str()) { snap.mode.as_str() } else { DEFAULT_WP_MODE };
    let style = if WP_STYLES.contains(&snap.style.as_str()) { snap.style.as_str() } else { DEFAULT_WP_STYLE };
    let color = if is_hex_color(&snap.color) { snap.color.as_str() } else { DEFAULT_WP_COLOR };
    let live = if snap.live.trim().is_empty() { DEFAULT_WP_LIVE } else { snap.live.as_str() };
    let mut cmds = Vec::new();
    if !snap.image.is_empty() && matches!(mode, "picture" | "slideshow" | "") {
        cmds.push(vec![
            "--set-wallpaper".into(),
            snap.image.clone(),
            "--style".into(),
            style.to_string(),
        ]);
    }
    cmds.push(vec![
        "--set".into(),
        format!("wallpaper.mode={mode}"),
        format!("wallpaper.image={}", snap.image),
        format!("wallpaper.style={style}"),
        format!("wallpaper.color={color}"),
        format!("wallpaper.live={live}"),
        format!("show_icons={}", snap.show_icons),
    ]);
    cmds
}

fn run_cmd(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn run_desktop(cmds: &[Vec<String>]) -> bool {
    let bin = desktop_bin();
    let mut all_ok = true;
    for c in cmds {
        let args: Vec<&str> = c.iter().map(String::as_str).collect();
        all_ok &= run_cmd(&bin, &args);
    }
    all_ok
}

/// Show an OSD toast. The child is reaped by a short-lived thread, so the GUI never collects
/// zombie `nfua-osd` processes.
fn show_osd(title: &str, sub: &str) {
    let spawned = Command::new(osd_bin())
        .args(["text", title, "--sub", sub, "--ms", "1800"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = spawned {
        let _ = std::thread::Builder::new()
            .name("osd-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

fn apply_black_wallpaper() {
    if !run_desktop(&blackout_commands()) {
        let _ = run_desktop(&blackout_fallback_commands());
    }
}

fn restore_wallpaper(snap: &DesktopSnap) {
    let _ = run_desktop(&restore_commands(snap));
}

/// Wait (bounded) until the desktop answers on its socket, so a restore at session start lands
/// on the running desktop. `--refresh` is harmless and fails fast while nothing listens.
fn wait_for_desktop(limit: Duration) {
    let bin = desktop_bin();
    let deadline = std::time::Instant::now() + limit;
    while !run_cmd(&bin, &["--refresh"]) {
        if std::time::Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn is_gamemode_on() -> bool {
    Command::new(gamemode_bin())
        .args(["--status", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
        .and_then(|v| v.get("on").and_then(|x| x.as_bool()))
        .unwrap_or(false)
}

/// Canonical English notes stored in `state.json` (translated when shown).
const NOTE_RAM_DROPPED: &str = "Page cache dropped and memory compacted";
const NOTE_RAM_SKIPPED: &str = "Cache drop skipped (needs passwordless sudo)";
const NOTE_RAM_KEPT: &str = "Warm page cache kept (best for benchmarks)";

fn reclaim_kernel_ram() -> &'static str {
    // SAFETY: sync() is always safe and flushes dirty buffers before cache drop.
    unsafe { libc::sync() };
    let ok = Command::new("sudo")
        .args([
            "-n",
            "sh",
            "-c",
            "echo 3 > /proc/sys/vm/drop_caches && echo 1 > /proc/sys/vm/compact_memory",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok {
        NOTE_RAM_DROPPED
    } else {
        NOTE_RAM_SKIPPED
    }
}

/// Politely ask non-excluded background X11 windows to close (`WM_DELETE_WINDOW`).
fn close_background_windows(target_pids: &HashSet<u32>) -> usize {
    if target_pids.is_empty() {
        return 0;
    }
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return 0;
    };
    let root = conn.setup().roots[screen_num].root;
    let atom = |name: &[u8]| -> Option<u32> {
        conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom).filter(|&a| a != 0)
    };
    let Some(a_clients) = atom(b"_NET_CLIENT_LIST") else { return 0 };
    let Some(a_pid) = atom(b"_NET_WM_PID") else { return 0 };
    let Some(a_proto) = atom(b"WM_PROTOCOLS") else { return 0 };
    let Some(a_del) = atom(b"WM_DELETE_WINDOW") else { return 0 };

    let Ok(Ok(rep)) = conn.get_property(false, root, a_clients, AtomEnum::WINDOW, 0, 1024).map(|c| c.reply()) else {
        return 0;
    };
    let wins: Vec<Window> = rep.value32().map(|it| it.collect()).unwrap_or_default();
    let mut closed = 0usize;
    for win in wins {
        let pid = conn
            .get_property(false, win, a_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32()?.next());
        if let Some(p) = pid {
            if target_pids.contains(&p) {
                let msg = ClientMessageEvent {
                    response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                    format: 32,
                    sequence: 0,
                    window: win,
                    type_: a_proto,
                    data: ClientMessageData::from([a_del, x11rb::CURRENT_TIME, 0, 0, 0]),
                };
                if conn.send_event(false, win, EventMask::NO_EVENT, msg).is_ok() {
                    closed += 1;
                }
            }
        }
    }
    let _ = conn.flush();
    closed
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Safely `SIGCONT` only PIDs whose `/proc/<pid>/stat` `start_ticks` still match our snapshot.
/// Processes stopped by anyone else (e.g. a Ctrl+Z shell job) are never touched.
pub fn thaw_recorded(frozen: &[FrozenPid]) -> usize {
    let mut thawed = 0usize;
    for f in frozen {
        if read_pid_start_ticks(f.pid) == Some(f.start_ticks) {
            // SAFETY: sending SIGCONT to verified same-process PID owned by current user.
            if unsafe { libc::kill(f.pid as libc::pid_t, libc::SIGCONT) } == 0 {
                thawed += 1;
            }
        }
    }
    thawed
}

fn agent_blocked() -> Option<ActionReport> {
    nfua_common_rs::agent_gate::current_env_is_agent().then(|| ActionReport {
        ok: false,
        summary: t("Blocked inside an agent session (run it yourself)").into(),
    })
}

pub fn engage(cfg: &PotatoConfig) -> ActionReport {
    if let Some(r) = agent_blocked() {
        return r;
    }
    let prev = load_state();
    if prev.active {
        return ActionReport {
            ok: true,
            summary: tf(
                "Potato Mode is already on ({n} processes frozen)",
                &[("n", &prev.frozen.len().to_string())],
            ),
        };
    }

    let before_mem = read_mem_snap();
    let rows = build_app_rows(cfg, &prev);
    let mut to_freeze: Vec<FrozenPid> = Vec::new();
    let mut target_pids: HashSet<u32> = HashSet::new();
    let mut frozen_gpu_apps = 0usize;
    for r in &rows {
        if r.disposition == RowDisposition::WillFreeze {
            if r.uses_gpu && cfg.freeze_bg_apps {
                frozen_gpu_apps += 1;
            }
            for &(pid, st) in &r.pids {
                target_pids.insert(pid);
                if cfg.freeze_bg_apps {
                    to_freeze.push(FrozenPid {
                        pid,
                        start_ticks: st,
                        app: r.app_key.clone(),
                    });
                }
            }
        }
    }

    // 1. Persist the full undo record BEFORE changing anything: a crash from here on can always
    //    be undone by `--off` / `--recover`. Game Mode is recorded only when we are the ones
    //    turning it on.
    let engage_gamemode = cfg.game_mode && !is_gamemode_on();
    let mut st = PotatoState {
        active: true,
        activated_at: now_unix(),
        boot_id: current_boot_id(),
        before_mem,
        after_mem: before_mem,
        frozen: Vec::new(),
        frozen_gpu_apps,
        closed_windows: 0,
        desktop_snap: cfg.wallpaper_black.then(read_desktop_snap),
        engaged_gamemode: engage_gamemode,
        ram_reclaim_note: String::new(),
        cache_reclaimed_mb: 0,
    };
    if let Err(e) = save_state(&st) {
        return ActionReport {
            ok: false,
            summary: tf("Could not save the state before changes: {e}", &[("e", &e)]),
        };
    }

    // 2. Optional polite window close BEFORE freezing (frozen windows cannot handle WM_DELETE_WINDOW).
    if cfg.close_bg_windows {
        st.closed_windows = close_background_windows(&target_pids);
        if st.closed_windows > 0 {
            std::thread::sleep(Duration::from_millis(350));
        }
    }

    // 3. Wallpaper -> #000000 + icons hidden.
    if st.desktop_snap.is_some() {
        apply_black_wallpaper();
    }

    // 4. Game Mode / nfua-sched isolation.
    if engage_gamemode {
        st.engaged_gamemode = run_cmd(&gamemode_bin(), &["--on"]);
    }

    // 5. Record the PIDs about to be stopped BEFORE sending SIGSTOP so a crash can thaw every one.
    st.frozen = to_freeze.clone();
    if let Err(e) = save_state(&st) {
        return ActionReport {
            ok: false,
            summary: tf("Could not save the state before changes: {e}", &[("e", &e)]),
        };
    }

    // 6. SIGSTOP background apps (verify starttime right before signalling).
    let mut actually_frozen = Vec::with_capacity(to_freeze.len());
    for f in to_freeze {
        if read_pid_start_ticks(f.pid) == Some(f.start_ticks) {
            // SAFETY: sending SIGSTOP to verified same-user non-protected PID.
            if unsafe { libc::kill(f.pid as libc::pid_t, libc::SIGSTOP) } == 0 {
                actually_frozen.push(f);
            }
        }
    }
    st.frozen = actually_frozen;

    // 7. Optional RAM clean (OFF by default so warm pagecache stays hot for benchmarks).
    let ram_note = if cfg.clean_ram { reclaim_kernel_ram() } else { NOTE_RAM_KEPT };
    let after_mem = read_mem_snap();
    st.after_mem = after_mem;
    st.cache_reclaimed_mb = before_mem.cached_mb as i64 - after_mem.cached_mb as i64;
    st.ram_reclaim_note = ram_note.into();
    let _ = save_state(&st);

    let n = st.frozen.len().to_string();
    let g = st.frozen_gpu_apps.to_string();
    show_osd(t("POTATO MODE ON"), &tf("{n} processes frozen ({g} GPU)", &[("n", &n), ("g", &g)]));
    ActionReport {
        ok: true,
        summary: tf(
            "Potato Mode on: {n} processes frozen ({g} GPU apps) · {note}",
            &[("n", &n), ("g", &g), ("note", t(ram_note))],
        ),
    }
}

/// Undo everything recorded in `st`. `thaw` is false after a reboot: the recorded PIDs belong
/// to a previous boot and must not be signalled.
fn undo(st: &PotatoState, thaw: bool) -> usize {
    let thawed = if thaw { thaw_recorded(&st.frozen) } else { 0 };
    if let Some(ref snap) = st.desktop_snap {
        restore_wallpaper(snap);
    }
    if st.engaged_gamemode {
        let _ = run_cmd(&gamemode_bin(), &["--off"]);
    }
    let _ = save_state(&PotatoState::default());
    thawed
}

pub fn disengage() -> ActionReport {
    if let Some(r) = agent_blocked() {
        return r;
    }
    let thawed = undo(&load_state(), true);
    let n = thawed.to_string();
    show_osd(t("POTATO MODE OFF"), &tf("{n} processes resumed", &[("n", &n)]));
    ActionReport {
        ok: true,
        summary: tf("Normal desktop restored ({n} processes resumed)", &[("n", &n)]),
    }
}

/// Thaw All: resume every process Potato froze (never other stopped processes) and restore.
pub fn emergency_thaw_all() -> ActionReport {
    if let Some(r) = agent_blocked() {
        return r;
    }
    let resumed = undo(&load_state(), true);
    ActionReport {
        ok: true,
        summary: tf("Thaw complete ({n} processes resumed)", &[("n", &resumed.to_string())]),
    }
}

/// Session-start recovery: when the saved state is from an earlier boot, put the desktop and
/// Game Mode back. Does nothing otherwise (a live Potato session in this boot stays engaged).
pub fn recover() -> ActionReport {
    let st = load_state();
    if !needs_recovery(&st, &current_boot_id(), boot_time_unix()) {
        return ActionReport { ok: true, summary: t("Nothing to recover").into() };
    }
    if let Some(r) = agent_blocked() {
        return r;
    }
    if st.desktop_snap.is_some() {
        wait_for_desktop(Duration::from_secs(10));
    }
    undo(&st, false);
    ActionReport {
        ok: true,
        summary: t("Restored after a restart: desktop and Game Mode are back to normal").into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serialises tests that change process-wide environment variables.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn parse_proc_stat_handles_spaces_and_parens_in_comm() {
        let line = "4242 (Web Content (2)) S 1234 4242 1234 0 -1 4194304 100 0 0 0 10 5 0 0 20 0 4 0 987654 1000 50";
        let (state, ppid, st) = parse_proc_stat(line).expect("parsed");
        assert_eq!(state, 'S');
        assert_eq!(ppid, 1234);
        assert_eq!(st, 987654);
    }

    fn spawn_sleep() -> std::process::Child {
        Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep")
    }

    fn state_char(pid: u32) -> char {
        let txt = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        parse_proc_stat(&txt).map(|(s, _, _)| s).unwrap_or('?')
    }

    fn wait_state(pid: u32, want_stopped: bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let stopped = matches!(state_char(pid), 'T' | 't');
            if stopped == want_stopped {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn freeze_and_thaw_child_respects_starttime_guard() {
        let mut child = spawn_sleep();
        let pid = child.id();
        let st = read_pid_start_ticks(pid).expect("start_ticks");
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) }, 0);
        let wrong = vec![FrozenPid { pid, start_ticks: st + 999, app: "sleep".into() }];
        assert_eq!(thaw_recorded(&wrong), 0);
        let right = vec![FrozenPid { pid, start_ticks: st, app: "sleep".into() }];
        assert_eq!(thaw_recorded(&right), 1);
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn thaw_only_resumes_what_potato_froze() {
        let mut ours = spawn_sleep();
        let mut users_job = spawn_sleep();
        let (p1, p2) = (ours.id(), users_job.id());
        // SAFETY: stopping our own direct children.
        unsafe {
            libc::kill(p1 as libc::pid_t, libc::SIGSTOP);
            libc::kill(p2 as libc::pid_t, libc::SIGSTOP);
        }
        assert!(wait_state(p1, true) && wait_state(p2, true));
        let recorded = vec![FrozenPid { pid: p1, start_ticks: read_pid_start_ticks(p1).unwrap(), app: "sleep".into() }];
        assert_eq!(thaw_recorded(&recorded), 1);
        assert!(wait_state(p1, false), "recorded PID must be resumed");
        std::thread::sleep(Duration::from_millis(50));
        assert!(matches!(state_char(p2), 'T' | 't'), "a stopped process Potato did not freeze stays stopped");

        // The list view counts only recorded PIDs as frozen.
        let st = PotatoState { active: true, frozen: recorded, ..Default::default() };
        let rows = build_app_rows(&PotatoConfig::default(), &st);
        let frozen_total: usize = rows.iter().map(|r| r.frozen_count).sum();
        assert!(frozen_total <= 1, "user-stopped job must not be counted as frozen");

        // SAFETY: resuming our own direct child before killing it.
        unsafe { libc::kill(p2 as libc::pid_t, libc::SIGCONT) };
        for c in [&mut ours, &mut users_job] {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    #[test]
    fn self_and_games_are_always_protected() {
        let cfg = PotatoConfig::default();
        let st = PotatoState::default();
        let rows = build_app_rows(&cfg, &st);
        let my_pid = std::process::id();
        let me = rows.iter().find(|r| r.pids.iter().any(|&(p, _)| p == my_pid));
        assert!(me.is_some(), "current process must appear in rows");
        assert_eq!(me.unwrap().disposition, RowDisposition::Protected);
        assert!(is_game_or_core("Overwatch.exe", &[]));
        assert!(is_game_or_core("dota2", &[]));
        assert!(is_game_or_core("nfua-wm", &[]));
        assert!(is_game_or_core("nfua-polkit-age", &[]));
        assert!(is_game_or_core("srt-client-cont", &[]));
        assert!(is_game_or_core("gvfsd-fuse", &[]));
        assert!(is_game_or_core("xdg-document-po", &[]));
        assert!(!is_game_or_core("chrome", &[]));
        assert!(!is_game_or_core("telegram-deskto", &[]));
    }

    #[test]
    fn every_nfua_process_and_agent_apps_are_protected() {
        for comm in [
            "nfua-searchd",
            "nfua-filedialog",
            "nfua-remote",
            "nfua-phonelink",
            "nfua-anything-n",
            "claude",
            "cowork-linux-he",
            "antigravity",
            "language_server",
            "ibus-daemon",
            "ibus-engine-sim",
            "fcitx5",
        ] {
            assert!(is_game_or_core(comm, &[]), "{comm} must be protected");
        }
        // argv0 alone (comm renamed by the app) is enough.
        assert!(is_game_or_core("MainThread", &["/opt/nfua/bin/nfua-filedialog".into()]));
        assert!(is_game_or_core("electron", &["/usr/lib/claude-desktop/claude".into()]));
        assert!(is_game_or_core("Antigravity", &["/usr/share/antigravity/antigravity".into()]));
        // Version-named CLI binary.
        let cli = ["/home/u/.local/share/claude/versions/2.1.330".to_string(), "-p".to_string()];
        assert!(is_game_or_core("2.1.330", &cli));
        assert_eq!(derive_app_key("2.1.330", &cli), "claude");
        // Whole groups.
        assert_eq!(derive_app_key("cowork-linux-he", &[]), "claude");
        assert_eq!(derive_app_key("language_server_linux_x64", &[]), "antigravity");
        assert!(PROTECTED_APP_KEYS.contains(&"claude") && PROTECTED_APP_KEYS.contains(&"antigravity"));
    }

    #[test]
    fn gpu_nodes_include_drm_primary_nodes() {
        assert!(is_gpu_node("/dev/nvidia0"));
        assert!(is_gpu_node("/dev/nvidiactl"));
        assert!(is_gpu_node("/dev/nvidia-rs-0"));
        assert!(is_gpu_node("/dev/dri/renderD128"));
        assert!(is_gpu_node("/dev/dri/card0"));
        assert!(is_gpu_node("/dev/dri/card1"));
        assert!(!is_gpu_node("/dev/null"));
        assert!(!is_gpu_node("/dev/dri/by-path"));
    }

    #[test]
    fn gpu_detection_sees_a_node_past_the_first_256_files() {
        // Hold 300 descriptors, then check the scan walks all of them (no early cap).
        let held: Vec<fs::File> = (0..300).filter_map(|_| fs::File::open("/dev/null").ok()).collect();
        assert!(held.len() >= 300);
        let count = fs::read_dir(format!("/proc/{}/fd", std::process::id())).unwrap().count();
        assert!(count > 256);
        let card_node = fs::read_dir("/dev/dri")
            .ok()
            .and_then(|mut rd| rd.find_map(|e| e.ok().map(|e| e.path()).filter(|p| p.to_string_lossy().contains("card"))));
        if let Some(node) = card_node {
            if let Ok(f) = fs::File::open(&node) {
                assert!(pid_uses_gpu(std::process::id()), "opened {node:?} after 300 fds");
                drop(f);
            }
        }
        drop(held);
    }

    #[test]
    fn desktop_snapshot_reads_full_wallpaper_and_falls_back_to_defaults() {
        let root: serde_json::Map<String, Value> = serde_json::from_value(serde_json::json!({
            "show_icons": false,
            "wallpaper": {
                "mode": "picture",
                "image": "/home/u/Pictures/lake.png",
                "style": "fit",
                "color": "#07090c",
                "live": "aurora-silk"
            }
        }))
        .unwrap();
        let s = snap_from_desktop_config(&root);
        assert_eq!(
            s,
            DesktopSnap {
                mode: "picture".into(),
                color: "#07090c".into(),
                image: "/home/u/Pictures/lake.png".into(),
                style: "fit".into(),
                live: "aurora-silk".into(),
                show_icons: false,
            }
        );
        // Missing config / missing wallpaper key -> desktop defaults, never "nothing to restore".
        let empty = serde_json::Map::new();
        assert_eq!(snap_from_desktop_config(&empty), DesktopSnap::default());
        assert_eq!(DesktopSnap::default().mode, "");
        assert_eq!(DesktopSnap::default().live, "off");
        assert!(DesktopSnap::default().show_icons);
        // An old state.json without `style` still parses.
        let old: DesktopSnap =
            serde_json::from_str(r##"{"mode":"color","color":"#112233","image":"","live":"off","show_icons":true}"##).unwrap();
        assert_eq!(old.style, "fill");
    }

    fn sv(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn restore_commands_cover_picture_slideshow_default_and_color() {
        let pic = DesktopSnap {
            mode: "picture".into(),
            image: "/w/a b.png".into(),
            style: "fit".into(),
            color: "#07090c".into(),
            live: "off".into(),
            show_icons: true,
        };
        assert_eq!(
            restore_commands(&pic),
            vec![
                sv(&["--set-wallpaper", "/w/a b.png", "--style", "fit"]),
                sv(&[
                    "--set",
                    "wallpaper.mode=picture",
                    "wallpaper.image=/w/a b.png",
                    "wallpaper.style=fit",
                    "wallpaper.color=#07090c",
                    "wallpaper.live=off",
                    "show_icons=true",
                ]),
            ]
        );

        let slide = DesktopSnap { mode: "slideshow".into(), ..pic.clone() };
        let c = restore_commands(&slide);
        assert_eq!(c[0][0], "--set-wallpaper");
        assert!(c[1].contains(&"wallpaper.mode=slideshow".to_string()));

        let default_mode = DesktopSnap { mode: String::new(), style: "bogus".into(), ..pic.clone() };
        let c = restore_commands(&default_mode);
        assert_eq!(c[0], sv(&["--set-wallpaper", "/w/a b.png", "--style", "fill"]));
        assert!(c[1].contains(&"wallpaper.mode=".to_string()));

        let color = DesktopSnap {
            mode: "color".into(),
            image: "/w/remembered.png".into(),
            color: "#123456".into(),
            live: "hue-shift".into(),
            show_icons: false,
            style: "fill".into(),
        };
        let c = restore_commands(&color);
        assert_eq!(c.len(), 1, "colour mode needs no --set-wallpaper");
        assert_eq!(
            c[0],
            sv(&[
                "--set",
                "wallpaper.mode=color",
                "wallpaper.image=/w/remembered.png",
                "wallpaper.style=fill",
                "wallpaper.color=#123456",
                "wallpaper.live=hue-shift",
                "show_icons=false",
            ])
        );

        // Default snapshot (no desktop config) restores the desktop's defaults.
        let c = restore_commands(&DesktopSnap::default());
        assert_eq!(c.len(), 1);
        assert!(c[0].contains(&"wallpaper.mode=".to_string()));
        assert!(c[0].contains(&"show_icons=true".to_string()));

        // Picture mode without a picture: no --set-wallpaper with an empty path.
        let broken = DesktopSnap { image: String::new(), ..pic };
        assert_eq!(restore_commands(&broken).len(), 1);

        // Blackout never clears the picture path.
        let b = blackout_commands();
        assert!(b.iter().flatten().all(|a| !a.starts_with("wallpaper.image")));
        assert!(b[0].contains(&"wallpaper.mode=color".to_string()));
        assert!(b[0].contains(&"show_icons=false".to_string()));
    }

    #[test]
    fn recovery_runs_only_for_a_previous_boot() {
        let mut st = PotatoState { active: true, boot_id: "aaa".into(), activated_at: 1000, ..Default::default() };
        assert!(needs_recovery(&st, "bbb", Some(500)));
        assert!(!needs_recovery(&st, "aaa", Some(5000)), "same boot: a live session stays engaged");
        st.boot_id.clear();
        assert!(needs_recovery(&st, "bbb", Some(2000)), "legacy state from before this boot");
        assert!(!needs_recovery(&st, "bbb", Some(500)), "legacy state from this boot");
        assert!(!needs_recovery(&st, "bbb", None));
        st.active = false;
        assert!(!needs_recovery(&st, "bbb", Some(2000)));
        assert!(!current_boot_id().is_empty());
        assert!(boot_time_unix().is_some());
    }

    /// Minimal model of `nfua-desktop`'s CLI semantics applied to a config map
    /// (`--set-wallpaper`, `--color`, `--icons`, multi-key `--set`).
    fn apply_desktop_args(root: &mut serde_json::Map<String, Value>, args: &[String]) {
        match args.first().map(String::as_str) {
            Some("--set-wallpaper") => {
                config::set_in(root, "wallpaper.image", Value::String(args[1].clone()));
                config::set_in(root, "wallpaper.mode", Value::String("picture".into()));
                if args.get(2).map(String::as_str) == Some("--style") {
                    config::set_in(root, "wallpaper.style", Value::String(args[3].clone()));
                }
            }
            Some("--color") => {
                config::set_in(root, "wallpaper.image", Value::String(String::new()));
                config::set_in(root, "wallpaper.mode", Value::String("color".into()));
                config::set_in(root, "wallpaper.color", Value::String(args[1].clone()));
            }
            Some("--icons") => {
                config::set_in(root, "show_icons", Value::Bool(args[1] == "on"));
            }
            Some("--set") => {
                for kv in &args[1..] {
                    let (k, v) = kv.split_once('=').unwrap();
                    let val = match v {
                        "true" => Value::Bool(true),
                        "false" => Value::Bool(false),
                        _ => Value::String(v.to_string()),
                    };
                    config::set_in(root, k, val);
                }
            }
            _ => {}
        }
    }

    /// Picture wallpaper on -> Potato ON -> OFF round-trips under a private XDG_CONFIG_HOME,
    /// using a stub `nfua-desktop` that only records its arguments (the real desktop is never
    /// touched).
    #[test]
    fn picture_wallpaper_on_off_round_trip_in_private_config() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let base = PathBuf::from(format!("/var/tmp/nfua-potato-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let xdg = base.join("config");
        fs::create_dir_all(xdg.join("nfua/desktop")).unwrap();
        let log = base.join("desktop-calls.log");
        let stub = base.join("nfua-desktop-stub");
        fs::write(
            &stub,
            format!("#!/bin/sh\nfor a in \"$@\"; do printf '%s\\037' \"$a\"; done >> '{}'\nprintf '\\n' >> '{}'\n", log.display(), log.display()),
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

        let original = serde_json::json!({
            "show_icons": true,
            "icon_size": 48,
            "wallpaper": {
                "mode": "picture",
                "image": "/home/u/Pictures/lake.png",
                "style": "fit",
                "color": "#07090c",
                "live": "off",
                "slideshow": {"folder": "/home/u/wp"}
            }
        });
        let cfg_path = xdg.join("nfua/desktop/config.json");
        fs::write(&cfg_path, serde_json::to_string_pretty(&original).unwrap()).unwrap();

        let old_xdg = env::var_os("XDG_CONFIG_HOME");
        let old_bin = env::var_os("NFUA_POTATO_DESKTOP_BIN");
        // SAFETY: guarded by ENV_LOCK; restored below.
        unsafe {
            env::set_var("XDG_CONFIG_HOME", &xdg);
            env::set_var("NFUA_POTATO_DESKTOP_BIN", &stub);
        }

        let replay = |root: &mut serde_json::Map<String, Value>| {
            let txt = fs::read_to_string(&log).unwrap_or_default();
            for line in txt.lines() {
                let args: Vec<String> = line.split('\u{1f}').filter(|s| !s.is_empty()).map(str::to_string).collect();
                apply_desktop_args(root, &args);
            }
            let _ = fs::remove_file(&log);
        };

        // ON: snapshot first (as engage does), then black out.
        let snap = read_desktop_snap();
        assert_eq!(snap.mode, "picture");
        assert_eq!(snap.image, "/home/u/Pictures/lake.png");
        apply_black_wallpaper();
        let mut root = config::read(&cfg_path);
        replay(&mut root);
        assert_eq!(config::get_in(&root, "wallpaper.mode"), Some(&Value::String("color".into())));
        assert_eq!(config::get_in(&root, "wallpaper.color"), Some(&Value::String("#000000".into())));
        assert_eq!(config::get_in(&root, "show_icons"), Some(&Value::Bool(false)));
        config::atomic_write_json(&cfg_path, &root).unwrap();

        // Simulate the desktop also clearing the picture (old --color path) to prove restore
        // does not depend on the config still holding it.
        let mut root = config::read(&cfg_path);
        config::set_in(&mut root, "wallpaper.image", Value::String(String::new()));
        config::atomic_write_json(&cfg_path, &root).unwrap();

        // The snapshot goes through state.json and back.
        let via_state: DesktopSnap = serde_json::from_str(&serde_json::to_string(&snap).unwrap()).unwrap();

        // OFF
        restore_wallpaper(&via_state);
        let mut root = config::read(&cfg_path);
        replay(&mut root);
        let back: Value = Value::Object(root);
        assert_eq!(back, original, "desktop config must round-trip exactly");

        // Missing desktop config: defaults snapshot, restore puts the desktop defaults back.
        fs::remove_file(&cfg_path).unwrap();
        let def = read_desktop_snap();
        assert_eq!(def, DesktopSnap::default());

        // SAFETY: guarded by ENV_LOCK.
        unsafe {
            match old_xdg {
                Some(v) => env::set_var("XDG_CONFIG_HOME", v),
                None => env::remove_var("XDG_CONFIG_HOME"),
            }
            match old_bin {
                Some(v) => env::set_var("NFUA_POTATO_DESKTOP_BIN", v),
                None => env::remove_var("NFUA_POTATO_DESKTOP_BIN"),
            }
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn osd_children_are_reaped() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = env::var_os("NFUA_POTATO_OSD_BIN");
        // SAFETY: guarded by ENV_LOCK.
        unsafe { env::set_var("NFUA_POTATO_OSD_BIN", "/bin/true") };
        for _ in 0..5 {
            show_osd("T", "S");
        }
        let me = std::process::id();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let zombies = || {
            fs::read_dir("/proc")
                .unwrap()
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                .filter(|pid| {
                    fs::read_to_string(format!("/proc/{pid}/stat"))
                        .ok()
                        .and_then(|s| parse_proc_stat(&s))
                        .is_some_and(|(st, ppid, _)| st == 'Z' && ppid == me)
                })
                .count()
        };
        while zombies() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(zombies(), 0, "OSD children must not linger as zombies");
        // SAFETY: guarded by ENV_LOCK.
        unsafe {
            match old {
                Some(v) => env::set_var("NFUA_POTATO_OSD_BIN", v),
                None => env::remove_var("NFUA_POTATO_OSD_BIN"),
            }
        }
    }
}
