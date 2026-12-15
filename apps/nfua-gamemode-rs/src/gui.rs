//! Native C6 — Titanium Neon Desktop GUI for `nfua-gamemode-rs`.
//!
//! 5-page sidebar application matching `nfua-gamemode/app.py`:
//!   0. Overview         — Master toggle, live telemetry cards (CPU governor, compositor,
//!      GPU power, active game, MangoHud), 1-click Apply/Restore.
//!   1. Games & Apps     — Detected Steam & running/custom games with per-game toggle
//!      and Launch Options helper (`nfua-gamemode --run %command%` / `nfua-games --run`).
//!   2. CPU Core Affinity — Interactive CPU core tile grid from `/proc/cpuinfo`, click to toggle
//!      game affinity mask, presets: Auto / All / First Half / Physical.
//!   3. Benchmarks       — MangoHud / GameMode CSV runs, FPS & frametime summary cards,
//!      Game Mode vs Normal comparison verdict, and frametime chart.
//!   4. Settings         — Compositor disable, CPU governor, process nice, MangoHud preset,
//!      notifications/OSD, auto-start, stop-with-game, off-on-lock, focus assist.

use crate::{core, guard, mangolog, topo};
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeTarget};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const TITLE: &str = "Game Mode";
const CLASS: &str = "nfua-gamemode";
const DEFAULT_W: f32 = 960.0;
const DEFAULT_H: f32 = 660.0;
const MIN_W: f32 = 760.0;
const MIN_H: f32 = 520.0;
const SIDEBAR_W: f32 = 210.0;

const NICE_LEVELS: [i64; 4] = [0, -5, -10, -15];
const MANGOHUD_PRESETS: [&str; 4] = ["off", "minimal", "compact", "full"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Overview = 0,
    Games = 1,
    CpuAffinity = 2,
    Benchmarks = 3,
    Settings = 4,
}

impl Page {
    pub const ALL: [Self; 5] = [
        Self::Overview,
        Self::Games,
        Self::CpuAffinity,
        Self::Benchmarks,
        Self::Settings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => i18n::tr("Overview"),
            Self::Games => i18n::tr("Games & Apps"),
            Self::CpuAffinity => i18n::tr("CPU Core Affinity"),
            Self::Benchmarks => i18n::tr("Benchmarks"),
            Self::Settings => i18n::tr("Settings"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HitRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl HitRect {
    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitAction {
    Nav(Page),
    ToggleMaster,
    ApplyRestore,
    RefreshAll,
    ToggleGame(usize),
    CopyLaunchOpt,
    ToggleCore(usize),
    CpuPreset(&'static str),
    SelectRun(usize),
    ToggleSetting(&'static str),
    CycleSetting(&'static str),
}

#[derive(Debug, Clone)]
pub struct DetectedGame {
    pub name: String,
    pub key: String,
    pub source: String,
    pub enabled: bool,
    pub running: bool,
}

#[derive(Debug, Clone)]
pub struct BenchRunView {
    /// Stable run id from `mangolog::runs` (log file name, or the typed run's id).
    pub id: String,
    pub file: PathBuf,
    pub game: String,
    pub mode: String,
    pub avg_fps: f64,
    pub low1_fps: f64,
    pub low01_fps: f64,
    pub worst_ms: f64,
    pub stutters: u64,
    pub frames: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Telemetry {
    pub cpu_governor: String,
    pub compositor: String,
    pub gpu_power: String,
    pub active_game: String,
    pub mangohud: String,
}

/// Detect real logical CPU count from `/proc/cpuinfo` (fallback: available_parallelism).
pub fn detect_cpu_count() -> usize {
    if let Ok(txt) = fs::read_to_string("/proc/cpuinfo") {
        let count = txt
            .lines()
            .filter(|l| l.starts_with("processor") && l.contains(':'))
            .count();
        if count > 0 {
            return count;
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

/// First thread of every physical core. `siblings(cpu)` returns that CPU's sibling
/// list text (e.g. `"0,16"` or `"3"`).
pub fn physical_cores_from(
    ncpu: usize,
    siblings: impl Fn(usize) -> Option<String>,
) -> BTreeSet<usize> {
    let mut phys = BTreeSet::new();
    let mut seen_groups: BTreeSet<String> = BTreeSet::new();
    for cpu in 0..ncpu {
        if let Some(raw) = siblings(cpu) {
            let key = raw.trim().to_string();
            if seen_groups.insert(key.clone()) {
                let first = topo::parse_list(&key).into_iter().next().unwrap_or(cpu);
                if first < ncpu {
                    phys.insert(first);
                }
            }
        }
    }
    if phys.is_empty() || phys.len() == ncpu {
        // No SMT siblings (or no sysfs): every CPU counts as physical, which would leave
        // nothing for the background. Fall back to the even CPUs instead (replace, not add).
        phys = (0..ncpu).step_by(2).collect();
    }
    if phys.is_empty() && ncpu > 0 {
        phys.insert(0);
    }
    phys
}

/// Columns for the CPU tile grid: at most 8 (4 for small CPUs), and never so many that
/// tiles of `min_tile` width overflow the content column `cw`.
pub fn cpu_grid_cols(ncpu: usize, cw: i32, gap: i32, min_tile: i32) -> usize {
    let want: usize = if ncpu <= 8 { 4 } else { 8 };
    let fit = ((cw + gap) / (min_tile + gap).max(1)).max(1) as usize;
    want.min(fit).max(1)
}

/// The sibling-thread group (physical core) that `cpu` belongs to; `{cpu}` if unknown.
pub fn sibling_group(cores: &[BTreeSet<usize>], cpu: usize) -> BTreeSet<usize> {
    cores
        .iter()
        .find(|g| g.contains(&cpu))
        .cloned()
        .unwrap_or_else(|| BTreeSet::from([cpu]))
}

/// A manual game mask is only a real split when it keeps at least one CPU for the
/// background (the core's own rule: "untick at least one core").
pub fn manual_mask_ok(cores: &BTreeSet<usize>, ncpu: usize) -> bool {
    !cores.is_empty() && cores.iter().all(|&c| c < ncpu) && cores.len() < ncpu
}

pub fn read_cpu_governor() -> String {
    cpu_governor_label(std::path::Path::new("/sys/devices/system/cpu/cpu0/cpufreq"))
}

/// The Overview's "CPU Governor" card for one cpufreq folder (`…/cpu0/cpufreq`; a test
/// passes its own stand-in folder). Never answers "unknown":
/// - a plain governor (`performance`, `schedutil`, …) is shown as is;
/// - on `amd-pstate` / `intel_pstate` active mode the governor is only `powersave` or
///   `performance` and the real policy is the Energy Performance Preference, so a
///   `powersave` (or unreadable) governor is shown with its EPP:
///   `powersave (EPP: balance_performance)` or `EPP: performance`;
/// - no cpufreq at all (clock fixed in firmware, a VM) reads `Fixed (firmware-managed)`.
pub fn cpu_governor_label(cpufreq: &std::path::Path) -> String {
    let read = |name: &str| {
        fs::read_to_string(cpufreq.join(name))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let governor = read("scaling_governor");
    let epp = read("energy_performance_preference");
    match (governor, epp) {
        (Some(g), Some(e)) if g == "powersave" => format!("{g} (EPP: {e})"),
        (Some(g), _) => g,
        (None, Some(e)) => format!("EPP: {e}"),
        (None, None) => match read("scaling_driver") {
            Some(d) => d,
            None => "Fixed (firmware-managed)".into(),
        },
    }
}

pub fn read_compositor_state() -> String {
    if nfua_common_rs::session::nfua_wm_active() {
        return "Disabled (low latency)".into();
    }
    if let Ok(out) = Command::new("xfconf-query")
        .args(["-c", "xfwm4", "-p", "/general/use_compositing"])
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase();
            return match s.as_str() {
                "true" => "Enabled".into(),
                "false" => "Disabled (low latency)".into(),
                _ => s,
            };
        }
    }
    "Unknown".into()
}

pub fn read_gpu_power() -> String {
    // Try sysfs hwmon first (fast, zero-process, works for AMD/Intel/open drivers)
    if let Ok(cards) = fs::read_dir("/sys/class/drm") {
        for ent in cards.flatten() {
            let hwmon_dir = ent.path().join("device/hwmon");
            if let Ok(hws) = fs::read_dir(hwmon_dir) {
                for hw in hws.flatten() {
                    let avg_p = hw.path().join("power1_average");
                    let cap_p = hw.path().join("power1_cap");
                    if let Ok(raw) = fs::read_to_string(&avg_p) {
                        if let Ok(uw) = raw.trim().parse::<u64>() {
                            let w = uw as f64 / 1_000_000.0;
                            if let Ok(cap_raw) = fs::read_to_string(&cap_p) {
                                if let Ok(cap_uw) = cap_raw.trim().parse::<u64>() {
                                    return format!("{w:.0} W / {:.0} W", cap_uw as f64 / 1_000_000.0);
                                }
                            }
                            return format!("{w:.0} W");
                        }
                    }
                }
            }
        }
    }
    // Fallback: nvidia-smi when NVIDIA driver is active
    if Path::new("/proc/driver/nvidia/gpus").is_dir() {
        if let Ok(out) = Command::new("nvidia-smi")
            .args(["--query-gpu=power.draw,power.limit", "--format=csv,noheader,nounits"])
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout);
                if let Some(first) = s.lines().next() {
                    let parts: Vec<&str> = first.split(',').map(str::trim).collect();
                    if let Some(txt) = format_gpu_power(&parts) {
                        return txt;
                    }
                }
            }
        }
    }
    "N/A".into()
}

/// Format `nvidia-smi` `power.draw,power.limit` fields as whole watts like the sysfs
/// path does (`13.47, 240.00` -> `13 W / 240 W`); non-numeric fields (`[N/A]`) are
/// shown as they are.
pub fn format_gpu_power(parts: &[&str]) -> Option<String> {
    let fmt = |v: &str| match v.trim().parse::<f64>() {
        Ok(n) if n.is_finite() => format!("{n:.0} W"),
        _ => format!("{} W", v.trim()),
    };
    match parts {
        [draw, limit, ..] if !draw.trim().is_empty() => Some(format!("{} / {}", fmt(draw), fmt(limit))),
        _ => None,
    }
}

/// Text shown on the Overview when no game is running.
pub const NO_GAME: &str = "None detected";

/// Cheap change signature of the recordings folder: (name, size, mtime) of every file.
/// The 3-second refresh re-parses the recordings only when this changes.
pub fn logs_signature(dir: &Path) -> Vec<(std::ffi::OsString, u64, Option<std::time::SystemTime>)> {
    let mut sig: Vec<_> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let m = e.metadata().ok()?;
                    Some((e.file_name(), m.len(), m.modified().ok()))
                })
                .collect()
        })
        .unwrap_or_default();
    sig.sort();
    sig
}

pub fn detect_mangohud_status() -> String {
    if let Ok(path) = std::env::var("PATH") {
        for d in std::env::split_paths(&path) {
            if d.join("mangohud").is_file() {
                return "Installed".into();
            }
        }
    }
    for dir in [
        PathBuf::from("/usr/share/vulkan/implicit_layer.d"),
        nfua_common_rs::paths::home_dir().join(".local/share/vulkan/implicit_layer.d"),
    ] {
        if let Ok(rd) = fs::read_dir(dir) {
            for ent in rd.flatten() {
                if ent
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .starts_with("mangohud")
                {
                    return "Installed (Vulkan layer)".into();
                }
            }
        }
    }
    "Not installed".into()
}

/// Parse Valve ACF (`appmanifest_*.acf`) name/appid fields cleanly.
pub fn parse_steam_manifest(text: &str) -> Option<(String, String)> {
    let mut appid = String::new();
    let mut name = String::new();
    for line in text.lines() {
        let mut parts = line.split('"');
        let _ = parts.next();
        let Some(k) = parts.next() else { continue };
        let _ = parts.next();
        let Some(v) = parts.next() else { continue };
        match k {
            "appid" => appid = v.trim().to_string(),
            "name" => name = v.trim().to_string(),
            _ => {}
        }
    }
    if !name.is_empty() {
        Some((if appid.is_empty() { name.clone() } else { appid }, name))
    } else {
        None
    }
}

/// Scan Steam libraries + running games + user allowlist for the Games & Apps page.
pub fn discover_games(settings: &Value, running_games_json: &Value) -> Vec<DetectedGame> {
    let mut map: BTreeMap<String, DetectedGame> = BTreeMap::new();

    let allowlist: BTreeSet<String> = settings
        .get("game_allowlist")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let blocklist: BTreeSet<String> = settings
        .get("game_blocklist")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();

    // 1. Currently running games from core::list_games()
    if let Some(arr) = running_games_json.get("games").and_then(Value::as_array) {
        for g in arr {
            let name = g
                .get("comm")
                .and_then(Value::as_str)
                .or_else(|| g.get("name").and_then(Value::as_str))
                .unwrap_or("Running Game")
                .to_string();
            let key = name.to_ascii_lowercase();
            let enabled = !blocklist.contains(&key);
            map.insert(
                key.clone(),
                DetectedGame {
                    name,
                    key,
                    source: "Running".into(),
                    enabled,
                    running: true,
                },
            );
        }
    }

    // 2. Steam manifests in ~/.local/share/Steam/steamapps & ~/.steam/steam/steamapps
    let home = nfua_common_rs::paths::home_dir();
    let mut steamapps_dirs = vec![
        home.join(".local/share/Steam/steamapps"),
        home.join(".steam/steam/steamapps"),
    ];
    // Parse libraryfolders.vdf if present
    for base in steamapps_dirs.clone() {
        let vdf = base.join("libraryfolders.vdf");
        if let Ok(txt) = fs::read_to_string(&vdf) {
            for line in txt.lines() {
                let mut parts = line.split('"');
                let _ = parts.next();
                let Some(k) = parts.next() else { continue };
                let _ = parts.next();
                let Some(v) = parts.next() else { continue };
                if k == "path" && !v.is_empty() {
                    let p = PathBuf::from(v).join("steamapps");
                    if !steamapps_dirs.contains(&p) {
                        steamapps_dirs.push(p);
                    }
                }
            }
        }
    }
    for dir in steamapps_dirs {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let fname = ent.file_name().to_string_lossy().to_string();
            if !(fname.starts_with("appmanifest_") && fname.ends_with(".acf")) {
                continue;
            }
            if let Ok(txt) = fs::read_to_string(ent.path()) {
                if let Some((_appid, name)) = parse_steam_manifest(&txt) {
                    let low = name.to_ascii_lowercase();
                    // Skip Proton / Steam Linux Runtime utility entries
                    if low.contains("proton")
                        || low.contains("steam linux runtime")
                        || low.contains("steamworks common")
                    {
                        continue;
                    }
                    let enabled = !blocklist.contains(&low);
                    map.entry(low.clone()).or_insert(DetectedGame {
                        name,
                        key: low,
                        source: "Steam".into(),
                        enabled,
                        running: false,
                    });
                }
            }
        }
    }

    // 3. Custom allowlist entries
    for k in allowlist {
        // A custom entry the user switched off lives in the blocklist too: honour it,
        // or the row flips back to "on" at the next refresh.
        let enabled = !blocklist.contains(&k);
        map.entry(k.clone()).or_insert(DetectedGame {
            name: k.clone(),
            key: k,
            source: "Custom".into(),
            enabled,
            running: false,
        });
    }

    let mut out: Vec<DetectedGame> = map.into_values().collect();
    out.sort_by(|a, b| b.running.cmp(&a.running).then_with(|| a.name.cmp(&b.name)));
    out
}

/// Collect comprehensive diagnostics JSON (`--collect`).
pub fn collect_snapshot() -> Value {
    let st = core::status();
    let pl = core::plan(None);
    let lg = core::list_games();
    let res = core::results();
    let settings = core::read_settings();
    let ncpu = detect_cpu_count();
    let games = discover_games(&settings, &lg);
    json!({
        "ok": true,
        "status": st,
        "plan": pl,
        "running_games": lg,
        "detected_games": games.iter().map(|g| json!({
            "name": g.name,
            "key": g.key,
            "source": g.source,
            "enabled": g.enabled,
            "running": g.running,
        })).collect::<Vec<_>>(),
        "results": res,
        "telemetry": {
            "cpu_count": ncpu,
            "cpu_governor": read_cpu_governor(),
            "compositor": read_compositor_state(),
            "gpu_power": read_gpu_power(),
            "mangohud": detect_mangohud_status(),
        },
        "settings": settings,
    })
}

pub struct GuiState {
    pub page: Page,
    pub scroll_y: [i32; 5],
    pub max_scroll: [i32; 5],
    pub vscroll: Option<VScrollbar>,
    pub sb_drag_grab: Option<i32>,
    pub sb_hovered: bool,
    pub status_json: Value,
    pub plan_json: Value,
    pub settings: Value,
    pub telemetry: Telemetry,
    pub games: Vec<DetectedGame>,
    pub ncpu: usize,
    pub game_cores: BTreeSet<usize>,
    pub bench_runs: Vec<BenchRunView>,
    pub bench_compare: Value,
    pub selected_run: usize,
    /// Parsed frame times per log file, keyed by path and reused while (size, mtime) match,
    /// so the 3-second refresh does not re-parse every recording.
    pub frame_cache: BTreeMap<PathBuf, (u64, Option<std::time::SystemTime>, Vec<f64>)>,
    pub launch_opt: String,
    pub toast: String,
    pub toast_until: Option<Instant>,
    pub hovered: Option<HitAction>,
    pub hits: Vec<(HitRect, HitAction)>,
    pub may_act: bool,
    /// Recordings folder signature of the last parse (`None` = never parsed).
    pub logs_sig: Option<Vec<(std::ffi::OsString, u64, Option<std::time::SystemTime>)>>,
}

impl GuiState {
    pub fn load() -> Self {
        let mut st = Self {
            page: Page::Overview,
            scroll_y: [0; 5],
            max_scroll: [0; 5],
            vscroll: None,
            sb_drag_grab: None,
            sb_hovered: false,
            status_json: json!({}),
            plan_json: json!({}),
            settings: core::read_settings(),
            telemetry: Telemetry {
                cpu_governor: "Fixed (firmware-managed)".into(),
                compositor: "unknown".into(),
                gpu_power: "N/A".into(),
                active_game: "None".into(),
                mangohud: "Unknown".into(),
            },
            games: Vec::new(),
            ncpu: detect_cpu_count(),
            game_cores: BTreeSet::new(),
            bench_runs: Vec::new(),
            bench_compare: json!({}),
            selected_run: 0,
            frame_cache: BTreeMap::new(),
            launch_opt: String::new(),
            toast: String::new(),
            toast_until: None,
            hovered: None,
            hits: Vec::new(),
            may_act: core::may_act(),
            logs_sig: None,
        };
        st.refresh();
        st
    }

    /// Re-read everything the pages show. Returns `true` when anything visible changed,
    /// so the idle 3-second refresh redraws only on a real change.
    pub fn refresh(&mut self) -> bool {
        let before = self.view_fingerprint();
        self.may_act = core::may_act();
        self.settings = core::read_settings();
        self.status_json = core::status();
        self.plan_json = core::plan(Some(&self.settings));
        let lg = core::list_games();
        self.games = discover_games(&self.settings, &lg);

        let active_game = lg
            .get("games")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|g| g.get("comm").or_else(|| g.get("name")))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| NO_GAME.into());

        self.telemetry.active_game = active_game;
        // The other cards are only on the Overview and two of them run a process
        // (`xfconf-query`, `nvidia-smi`): probe them only while that page is shown.
        if self.page == Page::Overview {
            self.probe_telemetry();
        }

        let choice = core::cpu_choice(Some(&self.settings));
        // Tile grid = the CPUs the core splits (same layout as the saved manual map).
        self.ncpu = choice
            .cpus
            .iter()
            .max()
            .map(|m| m + 1)
            .unwrap_or_else(detect_cpu_count);
        if !choice.game.is_empty() {
            self.game_cores = choice.game;
        } else {
            self.game_cores = (0..self.ncpu).collect();
        }

        let folder = core::logs_dir();
        let wrapper = format!("{} --run", core::launcher_path());
        self.launch_opt = mangolog::launch_option(&folder.to_string_lossy(), 60, &wrapper);

        // A run's mode comes from the on/off history, so its change also forces a re-parse.
        let mut sig = logs_signature(&folder);
        let modes = fs::metadata(core::modes_path()).ok();
        sig.push((
            "\0modes".into(),
            modes.as_ref().map(|m| m.len()).unwrap_or(0),
            modes.and_then(|m| m.modified().ok()),
        ));
        if self.logs_sig.as_ref() != Some(&sig) {
            let raw_runs = mangolog::runs(&folder, core::mode_between);
            self.bench_compare = mangolog::compare(&raw_runs, None, "normal", "game");
            self.set_bench_runs(&raw_runs);
            self.logs_sig = Some(sig);
        }
        self.view_fingerprint() != before
    }

    /// Re-read the Overview's system cards (governor, compositor, GPU power, MangoHud).
    pub fn probe_telemetry(&mut self) {
        if should_isolate_probes() {
            self.telemetry.cpu_governor = "Fixed (isolated)".into();
            self.telemetry.compositor = "Disabled (low latency)".into();
            self.telemetry.gpu_power = "N/A".into();
            self.telemetry.mangohud = "Unknown".into();
            return;
        }
        self.telemetry.cpu_governor = read_cpu_governor();
        self.telemetry.compositor = read_compositor_state();
        self.telemetry.gpu_power = read_gpu_power();
        self.telemetry.mangohud = detect_mangohud_status();
    }

    /// Everything `render_gui` reads from the refreshed data (not hover/scroll/toast).
    fn view_fingerprint(&self) -> String {
        let games: Vec<_> = self
            .games
            .iter()
            .map(|g| (&g.name, &g.key, &g.source, g.enabled, g.running))
            .collect();
        let runs: Vec<_> = self.bench_runs.iter().map(|r| (&r.id, &r.mode, r.frames.len())).collect();
        format!(
            "{}|{}|{}|{:?}|{:?}|{}|{:?}|{:?}|{}|{}|{}|{}",
            self.status_json,
            self.plan_json,
            self.settings,
            self.telemetry,
            games,
            self.ncpu,
            self.game_cores,
            runs,
            self.bench_compare,
            self.selected_run,
            self.launch_opt,
            self.may_act,
        )
    }

    /// Turn `mangolog::runs` rows into page rows. The selection follows the same run
    /// (by id) when new recordings are inserted at the top of the newest-first list.
    pub fn set_bench_runs(&mut self, raw_runs: &[Value]) {
        let prev_id = self.bench_runs.get(self.selected_run).map(|r| r.id.clone());
        let mut cache = std::mem::take(&mut self.frame_cache);
        let mut next_cache = BTreeMap::new();
        self.bench_runs = raw_runs
            .iter()
            .map(|r| {
                // `runs()` reports the log as "path" (null for typed runs); accept the
                // older "file" spelling too.
                let path_str = r
                    .get("path")
                    .and_then(Value::as_str)
                    .or_else(|| r.get("file").and_then(Value::as_str))
                    .unwrap_or("");
                let fpath = PathBuf::from(path_str);
                let frames = if path_str.is_empty() {
                    Vec::new()
                } else {
                    let meta = fs::metadata(&fpath).ok();
                    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                    let mtime = meta.and_then(|m| m.modified().ok());
                    let frames = match cache.remove(&fpath) {
                        Some((sz, mt, fr)) if sz == size && mt == mtime => fr,
                        _ => mangolog::read_frames(&fpath),
                    };
                    next_cache.insert(fpath.clone(), (size, mtime, frames.clone()));
                    frames
                };
                let id = r
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| path_str.to_string());
                BenchRunView {
                    id,
                    file: fpath,
                    game: r.get("game").and_then(Value::as_str).unwrap_or("Unknown").into(),
                    mode: r.get("mode").and_then(Value::as_str).unwrap_or("normal").into(),
                    avg_fps: r.get("avg_fps").and_then(Value::as_f64).unwrap_or(0.0),
                    low1_fps: r.get("low1_fps").and_then(Value::as_f64).unwrap_or(0.0),
                    low01_fps: r.get("low01_fps").and_then(Value::as_f64).unwrap_or(0.0),
                    worst_ms: r.get("worst_ms").and_then(Value::as_f64).unwrap_or(0.0),
                    stutters: r.get("stutters").and_then(Value::as_u64).unwrap_or(0),
                    frames,
                }
            })
            .collect();
        self.frame_cache = next_cache;
        self.selected_run = prev_id
            .and_then(|id| self.bench_runs.iter().position(|r| r.id == id))
            .unwrap_or(0);
    }

    pub fn is_on(&self) -> bool {
        self.status_json
            .get("on")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = msg.into();
        self.toast_until = Some(Instant::now() + Duration::from_secs(3));
    }

    fn save_manual_cores(&mut self, cores: BTreeSet<usize>) {
        if !manual_mask_ok(&cores, self.ncpu) {
            self.set_toast(i18n::tr(
                "Leave at least 1 core for background tasks (or pick All Cores)",
            ));
            return;
        }
        let mut obj = self.settings.as_object().cloned().unwrap_or_default();
        obj.insert("cpu_mode".into(), json!("manual"));
        let mut mg = obj
            .get("manual_game")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        // Same key the core reads (model + CPU span); a bare CPU count was never read
        // back, so every manual pick was ignored and the view snapped back on refresh.
        let key = core::manual_key();
        let list: Vec<usize> = cores.iter().copied().collect();
        mg.insert(key, json!(list));
        obj.insert("manual_game".into(), Value::Object(mg));
        let candidate = Value::Object(obj);
        // The core keeps both threads of a core together; only save a pick that still
        // leaves background CPUs after that widening, and show what will really be used.
        let choice = core::cpu_choice(Some(&candidate));
        if !choice.split {
            self.set_toast(i18n::tr(
                "That leaves no CPU for background tasks (a core's threads stay together); use All Cores to share every CPU",
            ));
            return;
        }
        self.settings = candidate;
        let cores = choice.game;
        if self.may_act {
            core::write_settings(&self.settings);
            self.set_toast(format!(
                "{} ({} {})",
                i18n::tr("Saved"),
                cores.len(),
                i18n::tr("CPU")
            ));
        } else {
            self.set_toast(i18n::tr("Read-only in agent session"));
        }
        self.game_cores = cores;
    }

    pub fn apply_cpu_preset(&mut self, preset: &str) {
        match preset {
            "auto" => {
                if let Some(obj) = self.settings.as_object_mut() {
                    obj.insert("cpu_mode".into(), json!("auto"));
                }
                if self.may_act {
                    core::write_settings(&self.settings);
                    self.set_toast(i18n::tr("CPU split set to Auto"));
                } else {
                    self.set_toast(i18n::tr("Read-only in agent session"));
                }
                let ch = core::cpu_choice(Some(&self.settings));
                self.game_cores = if ch.game.is_empty() {
                    (0..self.ncpu).collect()
                } else {
                    ch.game
                };
            }
            "all" => {
                if let Some(obj) = self.settings.as_object_mut() {
                    obj.insert("cpu_mode".into(), json!("off"));
                }
                if self.may_act {
                    core::write_settings(&self.settings);
                    self.set_toast(i18n::tr("All CPU cores enabled for games"));
                } else {
                    self.set_toast(i18n::tr("Read-only in agent session"));
                }
                self.game_cores = (0..self.ncpu).collect();
            }
            "half" => {
                // First half of the physical cores, with all their threads.
                let groups = core::cpu_layout().cores;
                let cores: BTreeSet<usize> = if groups.is_empty() {
                    (0..(self.ncpu / 2).max(1)).collect()
                } else {
                    groups[..(groups.len() / 2).max(1)]
                        .iter()
                        .flatten()
                        .copied()
                        .collect()
                };
                self.save_manual_cores(cores);
            }
            "physical" => {
                // Sibling groups from the same layout the core splits on.
                let groups = core::cpu_layout().cores;
                let cores = physical_cores_from(self.ncpu, |cpu| {
                    groups.iter().find(|g| g.contains(&cpu)).map(|g| {
                        g.iter().map(usize::to_string).collect::<Vec<_>>().join(",")
                    })
                });
                self.save_manual_cores(cores);
            }
            _ => {}
        }
    }

    pub fn handle_action(&mut self, act: HitAction) {
        match act {
            HitAction::Nav(p) => {
                if p == Page::Overview && self.page != Page::Overview {
                    // Its cards were not probed while another page was shown.
                    self.probe_telemetry();
                }
                self.page = p;
            }
            HitAction::ToggleMaster | HitAction::ApplyRestore => {
                if !self.may_act {
                    self.set_toast(i18n::tr("Read-only inside agent/test session"));
                    return;
                }
                let r = if self.is_on() {
                    core::off("user", false)
                } else {
                    let res = core::on(Some(&self.settings), None, false);
                    if res.get("on").and_then(Value::as_bool).unwrap_or(false) {
                        guard::start_watcher();
                    }
                    res
                };
                let say = r
                    .get("say")
                    .and_then(Value::as_str)
                    .map(|s| i18n::tr_dyn(s).into_owned())
                    .unwrap_or_else(|| i18n::tr("Updated Game Mode").to_string());
                self.refresh();
                self.set_toast(say);
            }
            HitAction::RefreshAll => {
                self.refresh();
                self.set_toast(i18n::tr("Refreshed status & telemetry"));
            }
            HitAction::ToggleGame(idx) => {
                if let Some((key, gname, now_on)) = self.games.get_mut(idx).map(|g| {
                    g.enabled = !g.enabled;
                    (g.key.clone(), g.name.clone(), g.enabled)
                }) {
                    let mut bl: Vec<String> = self
                        .settings
                        .get("game_blocklist")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                        .unwrap_or_default();
                    bl.retain(|x| !x.eq_ignore_ascii_case(&key));
                    if !now_on {
                        bl.push(key);
                    }
                    if let Some(obj) = self.settings.as_object_mut() {
                        obj.insert("game_blocklist".into(), json!(bl));
                    }
                    if self.may_act {
                        core::write_settings(&self.settings);
                        self.set_toast(format!(
                            "{}: {}",
                            gname,
                            if now_on {
                                i18n::tr("Game Mode enabled")
                            } else {
                                i18n::tr("Excluded")
                            }
                        ));
                    } else {
                        self.set_toast(i18n::tr("Read-only inside agent session"));
                    }
                }
            }
            HitAction::CopyLaunchOpt => {
                let text = self.launch_opt.clone();
                let ok = Command::new("xclip")
                    .args(["-selection", "clipboard"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .and_then(|mut c| {
                        use std::io::Write;
                        if let Some(ref mut sin) = c.stdin {
                            sin.write_all(text.as_bytes())?;
                        }
                        c.wait()
                    })
                    .map(|s| s.success())
                    .unwrap_or(false);
                if ok {
                    self.set_toast(i18n::tr("Copied launch option to clipboard"));
                } else {
                    self.set_toast(i18n::tr("Launch option ready: copy from box"));
                }
            }
            HitAction::ToggleCore(cpu) => {
                if cpu >= self.ncpu {
                    return;
                }
                // The core keeps sibling threads together, so a tile toggles its whole core.
                let group = sibling_group(&core::cpu_layout().cores, cpu);
                let mut next = self.game_cores.clone();
                if next.contains(&cpu) {
                    for c in &group {
                        next.remove(c);
                    }
                    if next.is_empty() {
                        self.set_toast(i18n::tr("At least 1 game core is required"));
                        return;
                    }
                } else {
                    next.extend(group.iter().copied());
                }
                self.save_manual_cores(next);
            }
            HitAction::CpuPreset(p) => self.apply_cpu_preset(p),
            HitAction::SelectRun(idx) => {
                if idx < self.bench_runs.len() {
                    self.selected_run = idx;
                }
            }
            HitAction::ToggleSetting(key) => {
                let cur = self
                    .settings
                    .get(key)
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(obj) = self.settings.as_object_mut() {
                    obj.insert(key.into(), json!(!cur));
                }
                if self.may_act {
                    core::write_settings(&self.settings);
                    if key == "cgroup_freeze" && cur {
                        let _ = crate::freezer::thaw_default_ledger();
                    }
                    self.set_toast(i18n::tr("Setting saved"));
                } else {
                    self.set_toast(i18n::tr("Read-only inside agent session"));
                }
            }
            HitAction::CycleSetting(key) => {
                if key == "process_nice" {
                    let cur = self
                        .settings
                        .get(key)
                        .and_then(Value::as_i64)
                        .unwrap_or(-10);
                    let idx = NICE_LEVELS.iter().position(|&v| v == cur).unwrap_or(0);
                    let next = NICE_LEVELS[(idx + 1) % NICE_LEVELS.len()];
                    if let Some(obj) = self.settings.as_object_mut() {
                        obj.insert(key.into(), json!(next));
                    }
                } else if key == "mangohud_preset" {
                    let cur = self
                        .settings
                        .get(key)
                        .and_then(Value::as_str)
                        .unwrap_or("compact");
                    let idx = MANGOHUD_PRESETS.iter().position(|&v| v == cur).unwrap_or(0);
                    let next = MANGOHUD_PRESETS[(idx + 1) % MANGOHUD_PRESETS.len()];
                    if let Some(obj) = self.settings.as_object_mut() {
                        obj.insert(key.into(), json!(next));
                    }
                }
                if self.may_act {
                    core::write_settings(&self.settings);
                    self.set_toast(i18n::tr("Setting saved"));
                } else {
                    self.set_toast(i18n::tr("Read-only inside agent session"));
                }
            }
        }
    }

    pub fn hit_test(&self, px: i32, py: i32) -> Option<HitAction> {
        for (rect, act) in self.hits.iter().rev() {
            if rect.contains(px, py) {
                return Some(act.clone());
            }
        }
        None
    }
}

struct ButtonDraw<'a> {
    rect: HitRect,
    label: &'a str,
    primary: bool,
    hovered: bool,
}

fn fit_font_and_elide(
    text: &mut TextEngine,
    label: &str,
    max_w: i32,
    pt: f32,
    min_pt: f32,
    scale: f32,
    role: FontRole,
) -> (String, f32, i32) {
    let lim = max_w.max(1);
    let mut cur_pt = pt;
    while cur_pt > min_pt + 0.05 {
        let w = text.layout_line(label, cur_pt, scale, role).width_phys;
        if w <= lim {
            return (label.to_string(), cur_pt, w);
        }
        cur_pt = (cur_pt - 1.0).max(min_pt);
    }
    let fitted = text.elide_right(label, lim, min_pt, scale, role);
    let fw = text.layout_line(&fitted, min_pt, scale, role).width_phys;
    (fitted, min_pt, fw)
}

fn wrap_text_lines(
    text: &mut TextEngine,
    msg: &str,
    max_w: i32,
    pt: f32,
    scale: f32,
    role: FontRole,
    max_lines: usize,
) -> Vec<String> {
    let lim = max_w.max(1);
    if max_lines <= 1 || text.layout_line(msg, pt, scale, role).width_phys <= lim {
        return vec![text.elide_right(msg, lim, pt, scale, role)];
    }
    let words: Vec<&str> = msg.split_whitespace().collect();
    if words.is_empty() {
        return vec![String::new()];
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut idx = 0usize;
    while idx < words.len() {
        let w = words[idx];
        let cand = if cur.is_empty() {
            w.to_string()
        } else {
            format!("{cur} {w}")
        };
        if text.layout_line(&cand, pt, scale, role).width_phys <= lim {
            cur = cand;
            idx += 1;
        } else if cur.is_empty() {
            lines.push(text.elide_right(w, lim, pt, scale, role));
            idx += 1;
            if lines.len() + 1 == max_lines && idx < words.len() {
                let tail = words[idx..].join(" ");
                lines.push(text.elide_right(&tail, lim, pt, scale, role));
                return lines;
            }
        } else {
            lines.push(std::mem::take(&mut cur));
            if lines.len() + 1 == max_lines {
                let tail = words[idx..].join(" ");
                lines.push(text.elide_right(&tail, lim, pt, scale, role));
                return lines;
            }
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

fn cpu_mode_label(raw: &str) -> &'static str {
    match raw {
        "auto" => i18n::tr("Auto"),
        "manual" => i18n::tr("Manual"),
        "off" => i18n::tr("Off"),
        _ => i18n::tr("Auto"),
    }
}

fn mangohud_preset_label(raw: &str) -> String {
    match raw {
        "off" => i18n::tr("Off").to_string(),
        "minimal" => i18n::tr("Minimal").to_string(),
        "compact" => i18n::tr("Compact").to_string(),
        "full" => i18n::tr("Full").to_string(),
        other => i18n::tr_dyn(other).into_owned(),
    }
}

fn localized_games_header(count: usize) -> String {
    let base = i18n::tr_dyn("Detected Games & Apps");
    let label = if base == "Detected Games & Apps" && i18n::current_locale() != "en" {
        i18n::tr("Games & Apps").to_string()
    } else {
        base.into_owned()
    };
    format!("{label} ({count})")
}

fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    btn: ButtonDraw<'_>,
    tok: &ModernTokens,
    scale: f32,
) {
    let ButtonDraw { rect, label, primary, hovered } = btn;
    let r = ModernTokens::radius_px(tok.r_input, rect.w, rect.h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let bg = if primary {
        if hovered {
            mix_rgb(tok.accent, (255, 255, 255), 0.14)
        } else {
            tok.accent
        }
    } else if hovered {
        tok.hover
    } else {
        tok.card2
    };
    fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r, bg);
    if !primary {
        stroke_rounded_rect(
            surf,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            r,
            bw,
            if hovered { tok.accent } else { tok.border_strong },
        );
    }
    let fg = if primary { tok.accent_ink } else { tok.text };
    let pad = (10.0 * scale).round() as i32;
    let (fitted, pt, tw) = fit_font_and_elide(
        text,
        label,
        (rect.w - pad).max(1),
        12.5,
        10.0,
        scale,
        FontRole::UiBold,
    );
    let base_y = text.optical_baseline_y(rect.y, rect.h, pt, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        rect.x + ((rect.w - tw) / 2).max(2),
        base_y,
        rect.x + rect.w - 3,
        &fitted,
        pt,
        scale,
        FontRole::UiBold,
        fg,
    );
}

fn should_isolate_probes() -> bool {
    cfg!(test)
        || nfua_common_rs::paths::in_test()
        || std::env::var_os("NFUA_GAMEMODE_ISOLATED").is_some()
}

/// Render the active page and re-render before presenting if resize/content change clamped scroll.
pub fn render_gui_and_clamp(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut GuiState,
    tok: &ModernTokens,
    scale: f32,
) {
    let idx = st.page as usize;
    let prev = st.scroll_y[idx];
    render_gui(surf, text, st, tok, scale);
    VScrollbar::clamp_to_optional(&mut st.scroll_y[idx], st.vscroll.as_ref());
    if st.scroll_y[idx] != prev {
        render_gui(surf, text, st, tok, scale);
    }
}

/// Pure offscreen-safe C6 Titanium Neon renderer for all 5 Game Mode pages.
pub fn render_gui(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut GuiState,
    tok: &ModernTokens,
    scale: f32,
) {
    let s = |v: f32| (v * scale).round() as i32;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let bw = s(1.0).max(1);
    st.hits.clear();

    // Background canvas + Sidebar
    surf.clear(tok.canvas);
    let sb_w = s(SIDEBAR_W);
    surf.fill_rect(0, 0, sb_w, h, tok.sidebar);
    surf.fill_rect(sb_w - bw, 0, bw, h, tok.border);

    // Sidebar Header
    let (hdr_fit, hdr_pt, _) = fit_font_and_elide(
        text,
        i18n::tr(TITLE),
        (sb_w - s(34.0)).max(1),
        17.0,
        12.5,
        scale,
        FontRole::UiBold,
    );
    let (a_h1, _, lh_h1) = text.line_metrics(hdr_pt, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        s(18.0),
        s(20.0) + a_h1,
        sb_w - s(16.0),
        &hdr_fit,
        hdr_pt,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    let status_pill: String = if st.is_on() {
        i18n::tr("ACTIVE").to_string()
    } else if i18n::current_locale() == "en" {
        "STANDBY".to_string()
    } else {
        i18n::tr("Standby").to_string()
    };
    let (pill_fit, pill_pt, _) = fit_font_and_elide(
        text,
        &status_pill,
        (sb_w - s(34.0)).max(1),
        11.0,
        9.5,
        scale,
        FontRole::UiBold,
    );
    let (a_sm, _, _) = text.line_metrics(pill_pt, scale, FontRole::UiRegular);
    let pill_col = if st.is_on() { tok.success } else { tok.muted };
    surf.draw_text(
        text,
        s(18.0),
        s(20.0) + lh_h1 + s(4.0) + a_sm,
        sb_w - s(16.0),
        &pill_fit,
        pill_pt,
        scale,
        FontRole::UiBold,
        pill_col,
    );

    // Sidebar Navigation Items
    let mut ny = s(76.0);
    let nav_h = s(38.0);
    let nav_r = ModernTokens::radius_px(tok.r_input, sb_w - s(20.0), nav_h, scale);
    for p in Page::ALL {
        let rect = HitRect {
            x: s(10.0),
            y: ny,
            w: sb_w - s(20.0),
            h: nav_h,
        };
        let active = st.page == p;
        let hov = st.hovered == Some(HitAction::Nav(p));
        if active {
            fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, nav_r, tok.accent_soft);
            let bar_w = s(tok.accent_bar_w as f32).max(3);
            fill_rounded_rect(
                surf,
                rect.x,
                rect.y + s(8.0),
                bar_w,
                rect.h - s(16.0),
                bar_w / 2,
                tok.accent,
            );
        } else if hov {
            fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, nav_r, tok.hover);
        }
        let nav_role = if active {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let (lbl_fit, lbl_pt, _) = fit_font_and_elide(
            text,
            p.label(),
            (rect.w - s(22.0)).max(1),
            13.0,
            10.0,
            scale,
            nav_role,
        );
        let nav_base = text.optical_baseline_y(rect.y, rect.h, lbl_pt, scale, nav_role);
        surf.draw_text(
            text,
            rect.x + s(14.0),
            nav_base,
            rect.x + rect.w - s(8.0),
            &lbl_fit,
            lbl_pt,
            scale,
            nav_role,
            if active { tok.text } else { tok.muted },
        );
        st.hits.push((rect, HitAction::Nav(p)));
        ny += nav_h + s(4.0);
    }

    // Bottom sidebar Refresh button
    let ref_rect = HitRect {
        x: s(14.0),
        y: h - s(48.0),
        w: sb_w - s(28.0),
        h: s(32.0),
    };
    draw_button(
        surf,
        text,
        ButtonDraw {
            rect: ref_rect,
            label: i18n::tr("Refresh"),
            primary: false,
            hovered: st.hovered == Some(HitAction::RefreshAll),
        },
        tok,
        scale,
    );
    st.hits.push((ref_rect, HitAction::RefreshAll));

    // Main Content Area
    let cx = sb_w + s(24.0);
    let cw = (w - sb_w - s(48.0)).max(1);
    let scroll = st.scroll_y[st.page as usize];
    let mut cy = s(22.0) - scroll;

    // Page Title
    let (pt_fit, pt_sz, _) = fit_font_and_elide(
        text,
        st.page.label(),
        cw,
        20.0,
        14.0,
        scale,
        FontRole::UiBold,
    );
    let (a_pt, _, lh_pt) = text.line_metrics(pt_sz, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        cx,
        cy + a_pt,
        cx + cw,
        &pt_fit,
        pt_sz,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    cy += lh_pt + s(14.0);

    // Optional Read-Only banner in agent/test sessions
    if !st.may_act {
        let warn_msg = i18n::tr(
            "Automation session detected: read-only preview mode (no live system changes).",
        );
        let (aw, _, lh_w) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let warn_lines = wrap_text_lines(
            text,
            warn_msg,
            cw - s(24.0),
            12.0,
            scale,
            FontRole::UiRegular,
            2,
        );
        let bh = (warn_lines.len() as i32 * lh_w + s(16.0)).max(s(34.0));
        let br = ModernTokens::radius_px(tok.r_input, cw, bh, scale);
        fill_rounded_rect(surf, cx, cy, cw, bh, br, mix_rgb(tok.card, tok.warning, 0.16));
        stroke_rounded_rect(surf, cx, cy, cw, bh, br, bw, tok.warning);
        let text_top = cy + (bh - warn_lines.len() as i32 * lh_w) / 2;
        for (li, line) in warn_lines.iter().enumerate() {
            surf.draw_text(
                text,
                cx + s(12.0),
                text_top + li as i32 * lh_w + aw,
                cx + cw - s(12.0),
                line,
                12.0,
                scale,
                FontRole::UiRegular,
                tok.warning,
            );
        }
        cy += bh + s(12.0);
    }

    let (a_h2, _, lh_h2) = text.line_metrics(14.5, scale, FontRole::UiBold);
    let (a_body, _, lh_body) = text.line_metrics(12.5, scale, FontRole::UiRegular);
    let (a_dim, _, lh_dim) = text.line_metrics(11.0, scale, FontRole::UiRegular);

    match st.page {
        Page::Overview => {
            // Hero Master Toggle Card
            let on = st.is_on();
            let title_str = if on {
                i18n::tr("Game Mode is Active")
            } else {
                i18n::tr("Game Mode is Off")
            };
            let sub_str = if on {
                i18n::tr("Background apps throttled and CPU cores dedicated to your game.")
            } else {
                i18n::tr("Turn on to free CPU cores, pause heavy background tasks, and cut latency.")
            };
            let btn_lbl = if on {
                i18n::tr("Restore Normal")
            } else {
                i18n::tr("Apply Game Mode")
            };
            let btn_tw = text
                .layout_line(btn_lbl, 12.5, scale, FontRole::UiBold)
                .width_phys;
            let btn_w = (btn_tw + s(26.0))
                .max(s(148.0))
                .min((cw * 3 / 5).max(s(148.0)));
            let btn_h = s(32.0);
            let sw_w = s(56.0);
            let sw_h = s(28.0);
            let title_max_w = (cw - sw_w - s(56.0)).max(s(80.0));
            let (hero_t, hero_t_pt, _) = fit_font_and_elide(
                text,
                title_str,
                title_max_w,
                16.0,
                12.5,
                scale,
                FontRole::UiBold,
            );
            let sub_max_w = (cw - btn_w - s(56.0)).max(s(80.0));
            let sub_lines = wrap_text_lines(
                text,
                sub_str,
                sub_max_w,
                12.5,
                scale,
                FontRole::UiRegular,
                3,
            );
            let hero_h = (s(48.0) + sub_lines.len() as i32 * lh_body + s(16.0)).max(s(104.0));
            draw_card(surf, cx, cy, cw, hero_h, scale, tok);

            surf.draw_text(
                text,
                cx + s(20.0),
                cy + s(20.0) + a_h2,
                cx + s(20.0) + title_max_w,
                &hero_t,
                hero_t_pt,
                scale,
                FontRole::UiBold,
                if on { tok.success } else { tok.text },
            );
            for (li, line) in sub_lines.iter().enumerate() {
                surf.draw_text(
                    text,
                    cx + s(20.0),
                    cy + s(48.0) + li as i32 * lh_body + a_body,
                    cx + s(20.0) + sub_max_w,
                    line,
                    12.5,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
            }

            // Big master toggle switch + 1-click Apply/Restore button
            let sw_rect = HitRect {
                x: cx + cw - s(20.0) - sw_w,
                y: cy + s(18.0),
                w: sw_w,
                h: sw_h,
            };
            draw_toggle_switch(surf, sw_rect.x, sw_rect.y, sw_rect.w, sw_rect.h, on, tok);
            st.hits.push((sw_rect, HitAction::ToggleMaster));

            let btn_rect = HitRect {
                x: cx + cw - s(20.0) - btn_w,
                y: cy + hero_h - s(14.0) - btn_h,
                w: btn_w,
                h: btn_h,
            };
            draw_button(
                surf,
                text,
                ButtonDraw {
                    rect: btn_rect,
                    label: btn_lbl,
                    primary: !on,
                    hovered: st.hovered == Some(HitAction::ApplyRestore),
                },
                tok,
                scale,
            );
            st.hits.push((btn_rect, HitAction::ApplyRestore));
            cy += hero_h + s(16.0);

            // Live Telemetry Status Cards Grid (2 columns x 3 rows)
            let gap = s(12.0);
            let col_w = (cw - gap) / 2;
            let tile_h = s(68.0);
            let gov_disp = i18n::tr_dyn(&st.telemetry.cpu_governor).into_owned();
            let comp_disp = i18n::tr_dyn(&st.telemetry.compositor).into_owned();
            let game_disp = if st.telemetry.active_game == NO_GAME {
                i18n::tr(NO_GAME).to_string()
            } else {
                st.telemetry.active_game.clone()
            };
            let mh_disp = i18n::tr_dyn(&st.telemetry.mangohud).into_owned();
            let mode_disp = cpu_mode_label(
                st.settings
                    .get("cpu_mode")
                    .and_then(Value::as_str)
                    .unwrap_or("auto"),
            )
            .to_string();
            let mh_lbl = i18n::tr_dyn("MangoHud");
            let cards = [
                (i18n::tr("CPU Governor"), gov_disp, tok.accent),
                (i18n::tr("Compositor"), comp_disp, tok.text),
                (i18n::tr("GPU Power"), st.telemetry.gpu_power.clone(), tok.text),
                (
                    i18n::tr("Active Game"),
                    game_disp,
                    if st.telemetry.active_game == NO_GAME { tok.muted } else { tok.success },
                ),
                (mh_lbl.as_ref(), mh_disp, tok.text),
                (i18n::tr("CPU Split Mode"), mode_disp, tok.accent),
            ];
            for (idx, (k, v, val_col)) in cards.iter().enumerate() {
                let col = (idx % 2) as i32;
                let row = (idx / 2) as i32;
                let tx = cx + col * (col_w + gap);
                let ty = cy + row * (tile_h + gap);
                draw_card(surf, tx, ty, col_w, tile_h, scale, tok);
                let (k_fit, k_pt, _) = fit_font_and_elide(
                    text,
                    k,
                    (col_w - s(28.0)).max(1),
                    11.0,
                    9.5,
                    scale,
                    FontRole::UiRegular,
                );
                surf.draw_text(
                    text,
                    tx + s(16.0),
                    ty + s(14.0) + a_dim,
                    tx + col_w - s(12.0),
                    &k_fit,
                    k_pt,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
                let (v_fit, v_pt, _) = fit_font_and_elide(
                    text,
                    v,
                    (col_w - s(28.0)).max(1),
                    14.0,
                    10.5,
                    scale,
                    FontRole::UiBold,
                );
                surf.draw_text(
                    text,
                    tx + s(16.0),
                    ty + s(34.0) + a_h2,
                    tx + col_w - s(12.0),
                    &v_fit,
                    v_pt,
                    scale,
                    FontRole::UiBold,
                    *val_col,
                );
            }
            cy += 3 * (tile_h + gap) + s(6.0);

            // Plan Summary Card
            let freeze_n = st
                .plan_json
                .get("freeze")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let lower_n = st
                .plan_json
                .get("lower")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let summary = format!(
                "{}: {} ({} {})   |   {}: {}   |   {}: {}",
                i18n::tr("CPU"),
                topo::span(&st.game_cores),
                st.game_cores.len(),
                i18n::tr("Cores"),
                i18n::tr("Apps"),
                freeze_n,
                i18n::tr("Priority"),
                lower_n
            );
            let summary_lines = wrap_text_lines(
                text,
                &summary,
                cw - s(32.0),
                12.5,
                scale,
                FontRole::UiRegular,
                2,
            );
            let plan_h = (s(42.0) + summary_lines.len() as i32 * lh_body + s(14.0)).max(s(76.0));
            draw_card(surf, cx, cy, cw, plan_h, scale, tok);
            surf.draw_text(
                text,
                cx + s(16.0),
                cy + s(14.0) + a_h2,
                cx + cw - s(16.0),
                i18n::tr("Action Plan"),
                14.0,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            for (li, line) in summary_lines.iter().enumerate() {
                surf.draw_text(
                    text,
                    cx + s(16.0),
                    cy + s(42.0) + li as i32 * lh_body + a_body,
                    cx + cw - s(16.0),
                    line,
                    12.5,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
            }
            cy += plan_h + s(16.0);
        }

        Page::Games => {
            // Launch Options Helper Card
            let helper_title = i18n::tr("Steam / Launcher Command Helper");
            let helper_sub = i18n::tr("Paste into Steam Launch Options (or run via nfua-games --run):");
            let sub_lines = wrap_text_lines(
                text,
                helper_sub,
                cw - s(32.0),
                11.0,
                scale,
                FontRole::UiRegular,
                2,
            );
            let extra_sub_h = (sub_lines.len() as i32 - 1).max(0) * lh_dim;
            let lh_card = s(108.0) + extra_sub_h;
            draw_card(surf, cx, cy, cw, lh_card, scale, tok);
            let (ht_fit, ht_pt, _) = fit_font_and_elide(
                text,
                helper_title,
                cw - s(32.0),
                14.0,
                11.0,
                scale,
                FontRole::UiBold,
            );
            surf.draw_text(
                text,
                cx + s(16.0),
                cy + s(14.0) + a_h2,
                cx + cw - s(16.0),
                &ht_fit,
                ht_pt,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            for (li, line) in sub_lines.iter().enumerate() {
                surf.draw_text(
                    text,
                    cx + s(16.0),
                    cy + s(38.0) + li as i32 * lh_dim + a_dim,
                    cx + cw - s(16.0),
                    line,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
            }
            let copy_lbl = i18n::tr("Copy Option");
            let copy_tw = text
                .layout_line(copy_lbl, 12.5, scale, FontRole::UiBold)
                .width_phys;
            let copy_w = (copy_tw + s(24.0)).max(s(80.0)).min((cw / 2).max(s(40.0)));
            let code_w = (cw - s(42.0) - copy_w).max(1);
            let code_h = s(32.0);
            let code_x = cx + s(16.0);
            let code_y = cy + s(62.0) + extra_sub_h;
            let code_r = ModernTokens::radius_px(tok.r_input, code_w, code_h, scale);
            fill_rounded_rect(surf, code_x, code_y, code_w, code_h, code_r, tok.card2);
            stroke_rounded_rect(surf, code_x, code_y, code_w, code_h, code_r, bw, tok.border);
            let opt_elided = text.elide_right(
                &st.launch_opt,
                (code_w - s(18.0)).max(1),
                11.0,
                scale,
                FontRole::Mono,
            );
            let code_base = text.optical_baseline_y(code_y, code_h, 11.0, scale, FontRole::Mono);
            surf.draw_text(
                text,
                code_x + s(10.0),
                code_base,
                code_x + code_w - s(8.0),
                &opt_elided,
                11.0,
                scale,
                FontRole::Mono,
                tok.accent,
            );
            let copy_rect = HitRect {
                x: code_x + code_w + s(10.0),
                y: code_y,
                w: copy_w,
                h: code_h,
            };
            draw_button(
                surf,
                text,
                ButtonDraw {
                    rect: copy_rect,
                    label: copy_lbl,
                    primary: true,
                    hovered: st.hovered == Some(HitAction::CopyLaunchOpt),
                },
                tok,
                scale,
            );
            st.hits.push((copy_rect, HitAction::CopyLaunchOpt));
            cy += lh_card + s(14.0);

            // Detected Games List
            surf.draw_text(
                text,
                cx,
                cy + a_h2,
                cx + cw,
                &localized_games_header(st.games.len()),
                14.5,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            cy += lh_h2 + s(10.0);

            if st.games.is_empty() {
                let empty_msg = i18n::tr(
                    "No Steam or running games detected yet. Launch a game or add launch options above.",
                );
                let empty_lines = wrap_text_lines(
                    text,
                    empty_msg,
                    cw - s(32.0),
                    12.5,
                    scale,
                    FontRole::UiRegular,
                    2,
                );
                let eh = (empty_lines.len() as i32 * lh_body + s(32.0)).max(s(64.0));
                draw_card(surf, cx, cy, cw, eh, scale, tok);
                let top = cy + (eh - empty_lines.len() as i32 * lh_body) / 2;
                for (li, line) in empty_lines.iter().enumerate() {
                    surf.draw_text(
                        text,
                        cx + s(16.0),
                        top + li as i32 * lh_body + a_body,
                        cx + cw - s(16.0),
                        line,
                        12.5,
                        scale,
                        FontRole::UiRegular,
                        tok.muted,
                    );
                }
                cy += eh + s(12.0);
            } else {
                let row_h = s(52.0);
                for (idx, g) in st.games.iter().enumerate() {
                    draw_card(surf, cx, cy, cw, row_h, scale, tok);
                    let badge_col = if g.running { tok.success } else { tok.muted };
                    let gname_raw = if g.name == "Running Game" {
                        i18n::tr("Running Game")
                    } else {
                        g.name.as_str()
                    };
                    let name = text.elide_right(
                        gname_raw,
                        (cw - s(16.0) - s(120.0)).max(1),
                        13.0,
                        scale,
                        FontRole::UiBold,
                    );
                    surf.draw_text(
                        text,
                        cx + s(16.0),
                        cy + s(10.0) + a_body,
                        (cx + cw - s(120.0)).max(cx + s(16.0)),
                        &name,
                        13.0,
                        scale,
                        FontRole::UiBold,
                        tok.text,
                    );
                    let sub = format!(
                        "{}{}",
                        i18n::tr_dyn(&g.source),
                        if g.running { i18n::tr("  •  Running now") } else { "" }
                    );
                    surf.draw_text(
                        text,
                        cx + s(16.0),
                        cy + s(30.0) + a_dim,
                        (cx + cw - s(120.0)).max(cx + s(16.0)),
                        &sub,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        badge_col,
                    );
                    let sw_w = s(46.0);
                    let sw_h = s(24.0);
                    let sw_r = HitRect {
                        x: cx + cw - s(16.0) - sw_w,
                        y: cy + (row_h - sw_h) / 2,
                        w: sw_w,
                        h: sw_h,
                    };
                    draw_toggle_switch(surf, sw_r.x, sw_r.y, sw_r.w, sw_r.h, g.enabled, tok);
                    st.hits.push((sw_r, HitAction::ToggleGame(idx)));
                    cy += row_h + s(8.0);
                }
            }
        }

        Page::CpuAffinity => {
            // Presets bar (measure & wrap buttons dynamically before drawing card)
            let mode_str = st
                .settings
                .get("cpu_mode")
                .and_then(Value::as_str)
                .unwrap_or("auto");
            let info_text = format!(
                "{}: {}   •   {} {}   •   {}",
                i18n::tr("CPU"),
                st.ncpu,
                i18n::tr("Mode:"),
                cpu_mode_label(mode_str),
                topo::span(&st.game_cores)
            );
            let (info_fit, info_pt, _) = fit_font_and_elide(
                text,
                &info_text,
                (cw - s(32.0)).max(1),
                13.0,
                10.5,
                scale,
                FontRole::UiBold,
            );
            let presets: [(&str, &str); 4] = [
                ("auto", i18n::tr("Auto")),
                ("all", i18n::tr("All Cores")),
                ("half", i18n::tr("First Half")),
                ("physical", i18n::tr("Physical")),
            ];
            let mut bx = cx + s(16.0);
            let mut by = cy + s(44.0);
            let bh = s(30.0);
            let max_bx = cx + cw - s(16.0);
            let mut btn_layouts: Vec<(&'static str, &'static str, HitRect)> = Vec::with_capacity(4);
            for (pid, label) in presets {
                let lw = text
                    .layout_line(label, 12.5, scale, FontRole::UiBold)
                    .width_phys;
                let max_bw = (cw - s(32.0)).max(1);
                let bw_btn = (lw + s(24.0)).max(s(94.0)).min(max_bw);
                if bx > cx + s(16.0) && bx + bw_btn > max_bx {
                    bx = cx + s(16.0);
                    by += bh + s(8.0);
                }
                btn_layouts.push((
                    pid,
                    label,
                    HitRect {
                        x: bx,
                        y: by,
                        w: bw_btn,
                        h: bh,
                    },
                ));
                bx += bw_btn + s(8.0);
            }
            let info_h = (by + bh + s(14.0) - cy).max(s(86.0));
            draw_card(surf, cx, cy, cw, info_h, scale, tok);
            surf.draw_text(
                text,
                cx + s(16.0),
                cy + s(14.0) + a_body,
                cx + cw - s(16.0),
                &info_fit,
                info_pt,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            for (pid, label, rect) in btn_layouts {
                let is_cur = (pid == "auto" && mode_str == "auto")
                    || (pid == "all" && mode_str == "off");
                draw_button(
                    surf,
                    text,
                    ButtonDraw {
                        rect,
                        label,
                        primary: is_cur,
                        hovered: st.hovered == Some(HitAction::CpuPreset(pid)),
                    },
                    tok,
                    scale,
                );
                st.hits.push((rect, HitAction::CpuPreset(pid)));
            }
            cy += info_h + s(14.0);

            // Interactive Core Tile Grid
            let inst = i18n::tr(
                "Click any CPU core tile to toggle between Game (green) and Background (slate):",
            );
            let inst_lines = wrap_text_lines(
                text,
                inst,
                cw,
                11.5,
                scale,
                FontRole::UiRegular,
                2,
            );
            for line in &inst_lines {
                surf.draw_text(
                    text,
                    cx,
                    cy + a_dim,
                    cx + cw,
                    line,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
                cy += lh_dim + s(4.0);
            }
            cy += s(6.0);

            let gap = s(8.0);
            let cols = cpu_grid_cols(st.ncpu, cw, gap, s(58.0));
            let tile_w = ((cw - gap * (cols as i32 - 1)) / cols as i32).max(1);
            let tile_h = s(56.0);
            let tile_r = ModernTokens::radius_px(tok.r_tile, tile_w, tile_h, scale);

            for cpu in 0..st.ncpu {
                let col = (cpu % cols) as i32;
                let row = (cpu / cols) as i32;
                let tx = cx + col * (tile_w + gap);
                let ty = cy + row * (tile_h + gap);
                let is_game = st.game_cores.contains(&cpu);
                let is_hov = st.hovered == Some(HitAction::ToggleCore(cpu));

                let fill = if is_game {
                    mix_rgb(tok.card, tok.success, if is_hov { 0.34 } else { 0.22 })
                } else if is_hov {
                    tok.hover
                } else {
                    tok.card2
                };
                let border = if is_game {
                    tok.success
                } else if is_hov {
                    tok.accent
                } else {
                    tok.border_strong
                };
                fill_rounded_rect(surf, tx, ty, tile_w, tile_h, tile_r, fill);
                stroke_rounded_rect(surf, tx, ty, tile_w, tile_h, tile_r, bw, border);

                let lbl = format!("CPU {cpu}");
                let (lbl_fit, lbl_pt, lw) = fit_font_and_elide(
                    text,
                    &lbl,
                    (tile_w - s(6.0)).max(1),
                    12.0,
                    9.5,
                    scale,
                    FontRole::UiBold,
                );
                surf.draw_text(
                    text,
                    tx + (tile_w - lw) / 2,
                    ty + s(12.0) + a_body,
                    tx + tile_w - 2,
                    &lbl_fit,
                    lbl_pt,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
                let role_lbl = if is_game {
                    i18n::tr("Game")
                } else {
                    "BG"
                };
                let (r_fit, r_pt, rw) = fit_font_and_elide(
                    text,
                    role_lbl,
                    (tile_w - s(6.0)).max(1),
                    10.0,
                    8.5,
                    scale,
                    FontRole::UiBold,
                );
                surf.draw_text(
                    text,
                    tx + (tile_w - rw) / 2,
                    ty + s(34.0) + a_dim,
                    tx + tile_w - 2,
                    &r_fit,
                    r_pt,
                    scale,
                    FontRole::UiBold,
                    if is_game { tok.success } else { tok.muted },
                );

                st.hits.push((
                    HitRect {
                        x: tx,
                        y: ty,
                        w: tile_w,
                        h: tile_h,
                    },
                    HitAction::ToggleCore(cpu),
                ));
            }
            let rows = st.ncpu.div_ceil(cols) as i32;
            cy += rows * (tile_h + gap) + s(16.0);
        }

        Page::Benchmarks => {
            if st.bench_runs.is_empty() {
                let eh = s(96.0);
                draw_card(surf, cx, cy, cw, eh, scale, tok);
                let (e_fit, e_pt, _) = fit_font_and_elide(
                    text,
                    i18n::tr("No benchmark recordings yet"),
                    cw - s(36.0),
                    14.5,
                    11.5,
                    scale,
                    FontRole::UiBold,
                );
                surf.draw_text(
                    text,
                    cx + s(18.0),
                    cy + s(20.0) + a_h2,
                    cx + cw - s(18.0),
                    &e_fit,
                    e_pt,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
                let log_line = text.elide_right(
                    &format!("{}: {}", i18n::tr("Logs"), core::logs_dir().display()),
                    cw - s(36.0),
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                surf.draw_text(
                    text,
                    cx + s(18.0),
                    cy + s(50.0) + a_body,
                    cx + cw - s(18.0),
                    &log_line,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
                cy += eh + s(16.0);
            } else {
                let run = &st.bench_runs[st.selected_run.min(st.bench_runs.len() - 1)];
                // Summary Cards (4 metrics)
                let gap = s(10.0);
                let card_w = (cw - gap * 3) / 4;
                let card_h = s(70.0);
                let metrics = [
                    (i18n::tr("Avg FPS"), format!("{:.1}", run.avg_fps), tok.accent),
                    (i18n::tr("1% Low"), format!("{:.1}", run.low1_fps), tok.success),
                    (i18n::tr("0.1% Low"), format!("{:.1}", run.low01_fps), tok.warning),
                    (i18n::tr("Worst ms"), format!("{:.1} ms", run.worst_ms), tok.danger),
                ];
                for (i, (lbl, val, col)) in metrics.iter().enumerate() {
                    let mx = cx + (i as i32) * (card_w + gap);
                    draw_card(surf, mx, cy, card_w, card_h, scale, tok);
                    let (m_fit, m_pt, _) = fit_font_and_elide(
                        text,
                        lbl,
                        (card_w - s(20.0)).max(1),
                        11.0,
                        9.0,
                        scale,
                        FontRole::UiRegular,
                    );
                    surf.draw_text(
                        text,
                        mx + s(12.0),
                        cy + s(12.0) + a_dim,
                        mx + card_w - s(8.0),
                        &m_fit,
                        m_pt,
                        scale,
                        FontRole::UiRegular,
                        tok.muted,
                    );
                    surf.draw_text(
                        text,
                        mx + s(12.0),
                        cy + s(34.0) + a_h2,
                        mx + card_w - s(8.0),
                        val,
                        16.0,
                        scale,
                        FontRole::UiBold,
                        *col,
                    );
                }
                cy += card_h + s(14.0);

                // Frametime Chart Card
                let chart_h = s(170.0);
                draw_card(surf, cx, cy, cw, chart_h, scale, tok);
                let verdict_raw = st
                    .bench_compare
                    .get("verdict")
                    .and_then(|v| v.get("avg_fps"))
                    .and_then(Value::as_str)
                    .unwrap_or("recorded");
                let verdict_disp = i18n::tr_dyn(verdict_raw);
                let fname = run
                    .file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                let gdisp = if run.game == "Unknown" {
                    i18n::tr("Unknown")
                } else {
                    run.game.as_str()
                };
                let mode_disp = match run.mode.as_str() {
                    "normal" => i18n::tr("Normal").to_string(),
                    "game" => i18n::tr("Game Mode").to_string(),
                    other => i18n::tr_dyn(other).into_owned(),
                };
                let header = text.elide_right(
                    &format!(
                        "{} ({})  •  {}  •  {} frames  •  {} stutters  •  {}",
                        gdisp,
                        mode_disp,
                        fname,
                        run.frames.len(),
                        run.stutters,
                        verdict_disp
                    ),
                    cw - s(28.0),
                    12.0,
                    scale,
                    FontRole::UiBold,
                );
                surf.draw_text(
                    text,
                    cx + s(14.0),
                    cy + s(12.0) + a_body,
                    cx + cw - s(14.0),
                    &header,
                    12.0,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
                let plot_x = cx + s(14.0);
                let plot_y = cy + s(38.0);
                let plot_w = (cw - s(28.0)).max(20);
                let plot_h = (chart_h - s(52.0)).max(20);
                fill_rounded_rect(surf, plot_x, plot_y, plot_w, plot_h, s(6.0), tok.canvas);

                if !run.frames.is_empty() {
                    let max_ft = run
                        .frames
                        .iter()
                        .copied()
                        .fold(16.7f64, f64::max)
                        .min(80.0);
                    let cols_n = (plot_w / s(3.0).max(2)).max(1) as usize;
                    let step = (run.frames.len() as f64 / cols_n as f64).max(1.0);
                    let bar_w = (plot_w / cols_n as i32).max(1);
                    for bi in 0..cols_n {
                        let start = (bi as f64 * step) as usize;
                        let end = (((bi + 1) as f64 * step) as usize)
                            .max(start + 1)
                            .min(run.frames.len());
                        if start >= run.frames.len() {
                            break;
                        }
                        let avg = run.frames[start..end].iter().sum::<f64>()
                            / (end - start) as f64;
                        let frac = (avg / max_ft).clamp(0.03, 1.0);
                        let bh = ((plot_h as f64) * frac).round() as i32;
                        let col = if avg > 20.0 {
                            tok.danger
                        } else if avg > 12.0 {
                            tok.warning
                        } else {
                            tok.accent
                        };
                        surf.fill_rect(
                            plot_x + (bi as i32) * bar_w,
                            plot_y + plot_h - bh,
                            (bar_w - 1).max(1),
                            bh,
                            col,
                        );
                    }
                }
                cy += chart_h + s(14.0);

                // Runs list
                let row_h = s(42.0);
                for (idx, r) in st.bench_runs.iter().enumerate() {
                    let is_sel = idx == st.selected_run;
                    let r_rad = ModernTokens::radius_px(tok.r_input, cw, row_h, scale);
                    fill_rounded_rect(
                        surf,
                        cx,
                        cy,
                        cw,
                        row_h,
                        r_rad,
                        if is_sel { tok.accent_soft } else { tok.card },
                    );
                    stroke_rounded_rect(
                        surf,
                        cx,
                        cy,
                        cw,
                        row_h,
                        r_rad,
                        bw,
                        if is_sel { tok.accent } else { tok.border },
                    );
                    let r_game = if r.game == "Unknown" {
                        i18n::tr("Unknown")
                    } else {
                        r.game.as_str()
                    };
                    let r_mode = match r.mode.as_str() {
                        "normal" => i18n::tr("Normal").to_string(),
                        "game" => i18n::tr("Game Mode").to_string(),
                        other => i18n::tr_dyn(other).into_owned(),
                    };
                    let run_role = if is_sel { FontRole::UiBold } else { FontRole::UiRegular };
                    let line = text.elide_right(
                        &format!(
                            "{}  [{}]   •   {}: {:.1}   •   {}: {:.1}   •   {}: {:.1}",
                            r_game,
                            r_mode,
                            i18n::tr("Avg FPS"),
                            r.avg_fps,
                            i18n::tr("1% Low"),
                            r.low1_fps,
                            i18n::tr("0.1% Low"),
                            r.low01_fps
                        ),
                        (cw - s(28.0)).max(1),
                        12.5,
                        scale,
                        run_role,
                    );
                    let run_base = text.optical_baseline_y(cy, row_h, 12.5, scale, run_role);
                    surf.draw_text(
                        text,
                        cx + s(14.0),
                        run_base,
                        cx + cw - s(14.0),
                        &line,
                        12.5,
                        scale,
                        run_role,
                        tok.text,
                    );
                    st.hits.push((
                        HitRect {
                            x: cx,
                            y: cy,
                            w: cw,
                            h: row_h,
                        },
                        HitAction::SelectRun(idx),
                    ));
                    cy += row_h + s(6.0);
                }
            }
        }

        Page::Settings => {
            let toggles: [(&str, &str, &str); 10] = [
                (
                    "disable_compositor",
                    "Disable desktop compositor while gaming",
                    "Reduces input latency and frame pacing jitter during fullscreen play.",
                ),
                (
                    "cpu_performance_governor",
                    "Prefer CPU Performance governor",
                    "Requests peak CPU frequency while Game Mode is active.",
                ),
                (
                    "osd",
                    "Show Game Mode notifications & OSD",
                    "Displays status popups when Game Mode turns on or off.",
                ),
                (
                    "auto_on",
                    "Auto-enable Game Mode when a game launches",
                    "Watches for Steam / Proton / native games automatically.",
                ),
                (
                    "stop_with_game",
                    "Restore automatically when game exits",
                    "Turns Game Mode off and thaws background apps after gaming.",
                ),
                (
                    "off_on_lock",
                    "Restore when screen locks",
                    "Immediately turns Game Mode off if the session locks.",
                ),
                (
                    "focus_assist",
                    "Focus Assist (pause non-critical notifications)",
                    "Suppresses desktop notification popups while gaming.",
                ),
                (
                    "auto_focus_dnd",
                    "Auto-Focus Do Not Disturb (Games & Creator Apps)",
                    "Engages Action Center Focus Mode for active games and fullscreen creator apps.",
                ),
                (
                    "auto_pause_wallpaper",
                    "Auto-pause live wallpaper in Focus Mode",
                    "Pauses animated desktop wallpapers while Focus Mode is active.",
                ),
                (
                    "cgroup_freeze",
                    "Freeze",
                    "Frees CPU cores for the active game and freezes selected background apps (Win+G).",
                ),
            ];
            let toggle_text_max_w = (cw - s(94.0)).max(s(80.0));
            for (key, title_en, desc_en) in toggles {
                let title = i18n::tr(title_en);
                let desc = i18n::tr(desc_en);
                let (t_fit, t_pt, _) = fit_font_and_elide(
                    text,
                    title,
                    toggle_text_max_w,
                    13.0,
                    10.5,
                    scale,
                    FontRole::UiBold,
                );
                let desc_lines = wrap_text_lines(
                    text,
                    desc,
                    toggle_text_max_w,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    3,
                );
                let row_h = (s(34.0) + desc_lines.len() as i32 * lh_dim + s(10.0)).max(s(58.0));
                draw_card(surf, cx, cy, cw, row_h, scale, tok);
                surf.draw_text(
                    text,
                    cx + s(16.0),
                    cy + s(11.0) + a_body,
                    cx + s(16.0) + toggle_text_max_w,
                    &t_fit,
                    t_pt,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
                for (li, line) in desc_lines.iter().enumerate() {
                    surf.draw_text(
                        text,
                        cx + s(16.0),
                        cy + s(32.0) + li as i32 * lh_dim + a_dim,
                        cx + s(16.0) + toggle_text_max_w,
                        line,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        tok.muted,
                    );
                }
                let on = st.settings.get(key).and_then(Value::as_bool).unwrap_or(false);
                let sw_w = s(46.0);
                let sw_h = s(24.0);
                let sw_r = HitRect {
                    x: cx + cw - s(16.0) - sw_w,
                    y: cy + (row_h - sw_h) / 2,
                    w: sw_w,
                    h: sw_h,
                };
                draw_toggle_switch(surf, sw_r.x, sw_r.y, sw_r.w, sw_r.h, on, tok);
                st.hits.push((sw_r, HitAction::ToggleSetting(key)));
                cy += row_h + s(8.0);
            }

            // Cycle settings: Process Priority / Nice + MangoHud Preset
            let nice_val = st
                .settings
                .get("process_nice")
                .and_then(Value::as_i64)
                .unwrap_or(-10);
            let mh_val = st
                .settings
                .get("mangohud_preset")
                .and_then(Value::as_str)
                .unwrap_or("compact");
            let cycles = [
                (
                    "process_nice",
                    i18n::tr("Game Process Priority (nice)"),
                    i18n::tr("Lower nice value gives game threads higher scheduler priority."),
                    format!("nice {nice_val}"),
                ),
                (
                    "mangohud_preset",
                    i18n::tr("MangoHud Overlay Preset"),
                    i18n::tr("Default HUD detail preset for Game Mode launches."),
                    mangohud_preset_label(mh_val),
                ),
            ];
            for (key, title, desc, val_lbl) in cycles {
                let val_tw = text
                    .layout_line(&val_lbl, 12.5, scale, FontRole::UiBold)
                    .width_phys;
                let btn_w = (val_tw + s(26.0))
                    .max(s(110.0))
                    .min((cw / 2).max(s(60.0)));
                let text_max_w = (cw - btn_w - s(46.0)).max(1);
                let (t_fit, t_pt, _) = fit_font_and_elide(
                    text,
                    title,
                    text_max_w,
                    13.0,
                    10.5,
                    scale,
                    FontRole::UiBold,
                );
                let desc_lines = wrap_text_lines(
                    text,
                    desc,
                    text_max_w,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    3,
                );
                let row_h = (s(34.0) + desc_lines.len() as i32 * lh_dim + s(10.0)).max(s(58.0));
                draw_card(surf, cx, cy, cw, row_h, scale, tok);
                surf.draw_text(
                    text,
                    cx + s(16.0),
                    cy + s(11.0) + a_body,
                    cx + s(16.0) + text_max_w,
                    &t_fit,
                    t_pt,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
                for (li, line) in desc_lines.iter().enumerate() {
                    surf.draw_text(
                        text,
                        cx + s(16.0),
                        cy + s(32.0) + li as i32 * lh_dim + a_dim,
                        cx + s(16.0) + text_max_w,
                        line,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        tok.muted,
                    );
                }
                let btn_r = HitRect {
                    x: cx + cw - s(16.0) - btn_w,
                    y: cy + (row_h - s(30.0)) / 2,
                    w: btn_w,
                    h: s(30.0),
                };
                draw_button(
                    surf,
                    text,
                    ButtonDraw {
                        rect: btn_r,
                        label: &val_lbl,
                        primary: false,
                        hovered: st.hovered == Some(HitAction::CycleSetting(key)),
                    },
                    tok,
                    scale,
                );
                st.hits.push((btn_r, HitAction::CycleSetting(key)));
                cy += row_h + s(8.0);
            }
        }
    }

    let content_end = cy + scroll + s(24.0);
    st.max_scroll[st.page as usize] = (content_end - h).max(0);
    let sy_cur = &mut st.scroll_y[st.page as usize];
    *sy_cur = (*sy_cur).clamp(0, st.max_scroll[st.page as usize]);
    let cur_sy = *sy_cur;
    let sb_w = s(6.0).max(4);
    let sb_pad = s(6.0);
    let track_h = (h - sb_pad * 2).max(1);
    let min_thumb = VScrollbar::min_thumb_px(sb_w, track_h).max(s(28.0).min(track_h));
    let min_hit_w = (16.0 * scale).round().max(16.0) as i32;
    st.vscroll = VScrollbar::compute(
        w - sb_w - s(4.0),
        sb_pad,
        sb_w,
        track_h,
        h,
        content_end,
        cur_sy,
        min_thumb,
        min_hit_w,
    );
    if let Some(sb) = st.vscroll {
        let dragging = st.sb_drag_grab.is_some();
        if dragging || st.sb_hovered {
            let tr_col = mix_rgb(tok.canvas, tok.border_strong, 0.25);
            fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, sb.track_w / 2, tr_col);
        }
        let col = if dragging {
            tok.accent
        } else if st.sb_hovered {
            mix_rgb(tok.border_strong, tok.accent, 0.5)
        } else {
            tok.border_strong
        };
        fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, sb.track_w / 2, col);
    }

    // Toast banner at bottom-right
    if let Some(until) = st.toast_until {
        if Instant::now() < until && !st.toast.is_empty() {
            let (toast_fit, toast_pt, tw) = fit_font_and_elide(
                text,
                &st.toast,
                (cw - s(28.0)).max(1),
                12.0,
                10.0,
                scale,
                FontRole::UiBold,
            );
            let bw_t = (tw + s(28.0)).min(cw);
            let bh_t = s(32.0);
            let tx = w - s(24.0) - bw_t;
            let ty = h - s(20.0) - bh_t;
            let tr = ModernTokens::radius_px(tok.r_input, bw_t, bh_t, scale);
            fill_rounded_rect(surf, tx, ty, bw_t, bh_t, tr, tok.card2);
            stroke_rounded_rect(surf, tx, ty, bw_t, bh_t, tr, bw, tok.accent);
            let toast_base = text.optical_baseline_y(ty, bh_t, toast_pt, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                tx + s(14.0),
                toast_base,
                tx + bw_t - s(8.0),
                &toast_fit,
                toast_pt,
                scale,
                FontRole::UiBold,
                tok.text,
            );
        }
    }
    let _ = lh_body;
}

/// Launch the native C6 — Titanium Neon Game Mode desktop window.
/// How often the pages re-read Game Mode's state while the window is shown.
const REFRESH_EVERY: Duration = Duration::from_secs(3);

/// `poll()` timeout (ms) until the nearest deadline: the next refresh (only while the
/// window is mapped) or the toast expiry. `-1` = sleep until an X event or a signal,
/// so a hidden window with no toast never wakes up on its own.
pub fn poll_timeout_ms(now: Instant, next_refresh: Option<Instant>, toast_until: Option<Instant>) -> i32 {
    match [next_refresh, toast_until].into_iter().flatten().min() {
        None => -1,
        Some(t) => {
            let ms = t.saturating_duration_since(now).as_millis();
            // Round up so the wakeup lands at/after the deadline, not 1 ms early.
            let ms = if t > now && ms == 0 { 1 } else { ms };
            ms.min(i32::MAX as u128) as i32
        }
    }
}

pub fn run_gui() -> i32 {
    i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    // SIGTERM / SIGINT / SIGHUP (logout, `kill PID`, Ctrl+C) leave the loop and save the
    // window geometry like Esc does; the handler only records the signal.
    crate::sys::install_signal_handlers(&[crate::sys::SIGTERM, crate::sys::SIGINT, crate::sys::SIGHUP]);
    // Keep them blocked except inside `ppoll`, so one arriving between the flag check
    // and the wait still wakes the wait (no lost signal with an infinite timeout).
    // SAFETY: plain sigset manipulation on locals; std resets the mask in spawned children.
    let wait_mask = unsafe {
        let mut block: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut block);
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut block, sig);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut old);
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigdelset(&mut old, sig);
        }
        old
    };
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: cannot open X11 display: {e}", core::APP);
            return 1;
        }
    };
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let mut text_eng = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("{}: no system font found", core::APP);
            return 1;
        }
    };
    let snap = theme::current_theme();
    text_eng.set_mode(match snap.font_smoothing {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });
    let tok = ModernTokens::current(ThemeTarget::Apps);

    let min_w = (MIN_W * scale).round() as u32;
    let min_h = (MIN_H * scale).round() as u32;
    let def_w = (DEFAULT_W * scale).round() as u32;
    let def_h = (DEFAULT_H * scale).round() as u32;

    let geom_store = WindowGeomStore::for_app(core::APP).ok();
    let saved = geom_store
        .as_ref()
        .and_then(|gs| gs.load("main", scale))
        .unwrap_or(SavedGeom {
            x: 120,
            y: 80,
            w: def_w,
            h: def_h,
            maximized: false,
            scale,
        });
    let (wx, wy, ww, wh) = window_geom::clamp_client_to_workarea(
        &conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h,
    );

    let Ok(win) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) else {
        eprintln!("{}: cannot create window", core::APP);
        return 1;
    };
    window_geom::set_window_title(&conn, win.window, i18n::tr(TITLE));
    window_geom::set_wm_class(&conn, win.window, CLASS, CLASS);

    let wm_delete = conn
        .intern_atom(false, b"WM_DELETE_WINDOW")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    let wm_protocols = conn
        .intern_atom(false, b"WM_PROTOCOLS")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    if wm_delete != 0 && wm_protocols != 0 {
        let bytes = wm_delete.to_ne_bytes();
        let _ = conn.change_property(
            x11rb::protocol::xproto::PropMode::REPLACE,
            win.window,
            wm_protocols,
            x11rb::protocol::xproto::AtomEnum::ATOM,
            32,
            1,
            &bytes,
        );
    }

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let mut state = GuiState::load();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(&conn);

    render_gui_and_clamp(&mut surf, &mut text_eng, &mut state, &tok, scale);
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut cur_x = wx;
    let mut cur_y = wy;
    let mut pressed: Option<HitAction> = None;
    let xfd = conn.stream().as_raw_fd();
    let mut locale_watcher = FileWatcher::new(&[i18n::locale_file()]).ok();
    let ifd = locale_watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let mut last_refresh = Instant::now();
    // Pointer position after a wheel scroll: the content moved under a still pointer,
    // so the hover highlight is re-derived from the fresh hit map after the redraw.
    let mut rehover_at: Option<(i32, i32)> = None;
    // Minimised / hidden: skip the telemetry refresh (it runs processes and scans /proc).
    let mut mapped = true;
    let sidebar_px = (SIDEBAR_W * scale).round() as i32;

    'evloop: loop {
        if crate::sys::caught_signal() != 0 {
            break 'evloop;
        }
        let mut dirty = false;
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(e) => {
                    // The X server went away: exiting beats spinning on a dead socket.
                    eprintln!("{}: X11 connection lost: {e}", core::APP);
                    break 'evloop;
                }
            };
            match ev {
                Event::MapNotify(_) => {
                    if !mapped {
                        mapped = true;
                        // Catch up at once on what changed while hidden.
                        last_refresh = Instant::now() - REFRESH_EVERY;
                    }
                }
                Event::UnmapNotify(_) => mapped = false,
                Event::Expose(_) => {
                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                }
                Event::ConfigureNotify(cfg) => {
                    let nw = (cfg.width as u32).max(1);
                    let nh = (cfg.height as u32).max(1);
                    cur_x = i32::from(cfg.x);
                    cur_y = i32::from(cfg.y);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        surf.ensure_size(&conn, cur_w, cur_h);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == wm_protocols && cm.data.as_data32()[0] == wm_delete {
                        break 'evloop;
                    }
                }
                Event::MotionNotify(m) => {
                    let (mx, my) = (i32::from(m.event_x), i32::from(m.event_y));
                    if let Some(grab) = state.sb_drag_grab {
                        if let Some(sb) = state.vscroll {
                            let idx = state.page as usize;
                            let ns = sb.drag_scroll(my, grab);
                            if ns != state.scroll_y[idx] {
                                state.scroll_y[idx] = ns;
                                dirty = true;
                            }
                        }
                    } else {
                        let nsb = state.vscroll.is_some_and(|sb| sb.hit_track(mx, my));
                        let nh = if nsb { None } else { state.hit_test(mx, my) };
                        if nh != state.hovered || nsb != state.sb_hovered {
                            state.hovered = nh;
                            state.sb_hovered = nsb;
                            cursors.set(
                                &conn,
                                win.window,
                                if state.hovered.is_some() {
                                    CursorKind::Pointer
                                } else {
                                    CursorKind::Arrow
                                },
                            );
                            dirty = true;
                        }
                    }
                }
                Event::LeaveNotify(_) => {
                    cursors.set(&conn, win.window, CursorKind::Arrow);
                    if state.sb_drag_grab.is_none() && (state.hovered.is_some() || state.sb_hovered) {
                        state.hovered = None;
                        state.sb_hovered = false;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    if (bp.detail == 4 || bp.detail == 5) && i32::from(bp.event_x) < sidebar_px {
                        // The sidebar does not scroll; don't move the page under it.
                    } else if bp.detail == 4 || bp.detail == 5 {
                        let step = (48.0 * scale).round() as i32;
                        let idx = state.page as usize;
                        let ms = state.max_scroll[idx];
                        if bp.detail == 4 {
                            state.scroll_y[idx] = (state.scroll_y[idx] - step).max(0);
                        } else {
                            state.scroll_y[idx] = (state.scroll_y[idx] + step).min(ms);
                        }
                        rehover_at = Some((i32::from(bp.event_x), i32::from(bp.event_y)));
                        dirty = true;
                    } else if bp.detail == 1 {
                        let (mx, my) = (i32::from(bp.event_x), i32::from(bp.event_y));
                        if let Some(sb) = state.vscroll {
                            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                                state.sb_drag_grab = Some(grab);
                                state.sb_hovered = true;
                                if let Some(ns) = jumped {
                                    let idx = state.page as usize;
                                    state.scroll_y[idx] = ns;
                                }
                                dirty = true;
                                continue;
                            }
                        }
                        pressed = state.hit_test(mx, my);
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    if state.sb_drag_grab.take().is_some() {
                        dirty = true;
                        pressed = None;
                        continue;
                    }
                    let rel = state.hit_test(i32::from(br.event_x), i32::from(br.event_y));
                    if rel.is_some() && rel == pressed {
                        if let Some(act) = rel {
                            state.handle_action(act);
                            dirty = true;
                        }
                    }
                    pressed = None;
                }
                Event::KeyPress(kp) => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        break 'evloop;
                    } else if ks == XK_RETURN && state.page == Page::Overview {
                        state.handle_action(HitAction::ToggleMaster);
                        dirty = true;
                    }
                }
                _ => {}
            }
        }

        if let Some(ref mut lw) = locale_watcher {
            if !lw.drain_changes().is_empty() {
                i18n::reload_active_locale();
                window_geom::set_window_title(&conn, win.window, i18n::tr(TITLE));
                dirty = true;
            }
        }

        // Expire toast or refresh telemetry every 3 seconds
        if let Some(until) = state.toast_until {
            if Instant::now() >= until {
                state.toast_until = None;
                state.toast.clear();
                dirty = true;
            }
        }
        if mapped && last_refresh.elapsed() >= REFRESH_EVERY {
            last_refresh = Instant::now();
            if state.refresh() {
                dirty = true;
            }
        }

        if dirty {
            render_gui_and_clamp(&mut surf, &mut text_eng, &mut state, &tok, scale);
            if let Some((mx, my)) = rehover_at.take() {
                let nh = if state.sb_hovered { None } else { state.hit_test(mx, my) };
                if nh != state.hovered {
                    state.hovered = nh;
                    cursors.set(
                        &conn,
                        win.window,
                        if state.hovered.is_some() {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        },
                    );
                    render_gui_and_clamp(&mut surf, &mut text_eng, &mut state, &tok, scale);
                }
            }
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }

        let timeout = poll_timeout_ms(
            Instant::now(),
            mapped.then(|| last_refresh + REFRESH_EVERY),
            state.toast_until,
        );
        let mut pfds = [
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: ifd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if ifd >= 0 { 2 } else { 1 };
        let ts = libc::timespec {
            tv_sec: libc::time_t::from(timeout.max(0) / 1000),
            tv_nsec: libc::c_long::from(timeout.max(0) % 1000) * 1_000_000,
        };
        // SAFETY: valid pollfds slice, valid timespec (or null = no timeout) and sigset;
        // a pending stop signal is delivered here and returns EINTR.
        unsafe {
            libc::ppoll(
                pfds.as_mut_ptr(),
                nfds,
                if timeout < 0 { std::ptr::null() } else { &ts },
                &wait_mask,
            );
        }
    }

    if let Some(gs) = geom_store {
        let _ = gs.save(
            "main",
            SavedGeom {
                x: cur_x,
                y: cur_y,
                w: cur_w,
                h: cur_h,
                maximized: false,
                scale,
            },
        );
    }
    surf.release(&conn);
    cursors.release(&conn);
    0
}

#[cfg(test)]
mod tests {

    fn cpufreq_stub(tag: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nfua-gm-cpufreq-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, body) in files {
            std::fs::write(dir.join(name), body).unwrap();
        }
        dir
    }

    #[test]
    fn governor_label_plain_governor() {
        let d = cpufreq_stub("plain", &[("scaling_governor", "schedutil\n")]);
        assert_eq!(cpu_governor_label(&d), "schedutil");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn governor_label_amd_pstate_powersave_shows_epp() {
        let d = cpufreq_stub(
            "amdpstate",
            &[
                ("scaling_driver", "amd-pstate-epp\n"),
                ("scaling_governor", "powersave\n"),
                ("energy_performance_preference", "balance_performance\n"),
            ],
        );
        assert_eq!(cpu_governor_label(&d), "powersave (EPP: balance_performance)");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn governor_label_unreadable_governor_falls_back_to_epp() {
        let d = cpufreq_stub("eponly", &[("energy_performance_preference", "performance\n")]);
        assert_eq!(cpu_governor_label(&d), "EPP: performance");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn governor_label_never_unknown() {
        let missing = std::env::temp_dir().join("nfua-gm-cpufreq-does-not-exist-xyz");
        let label = cpu_governor_label(&missing);
        assert_eq!(label, "Fixed (firmware-managed)");
        assert_ne!(label, "unknown");
        let d = cpufreq_stub("empty", &[("scaling_governor", "\n")]);
        assert_ne!(cpu_governor_label(&d), "unknown");
        let _ = std::fs::remove_dir_all(&d);
    }
    use super::*;

    #[test]
    fn test_parse_steam_manifest_and_cpu_detection() {
        let acf = "\"AppState\"\n{\n\t\"appid\"\t\t\"730\"\n\t\"name\"\t\t\"Counter-Strike 2\"\n}\n";
        let (id, name) = parse_steam_manifest(acf).expect("manifest parse");
        assert_eq!(id, "730");
        assert_eq!(name, "Counter-Strike 2");

        let ncpu = detect_cpu_count();
        assert!(ncpu >= 1);
        let groups = core::cpu_layout().cores;
        let phys = physical_cores_from(ncpu, |cpu| {
            groups.iter().find(|g| g.contains(&cpu)).map(|g| {
                g.iter().map(usize::to_string).collect::<Vec<_>>().join(",")
            })
        });
        assert!(!phys.is_empty());
    }

    #[test]
    fn test_physical_preset_no_smt_leaves_background_cores() {
        // SMT off (every CPU is its own sibling group): the old fallback added the even
        // CPUs to an already-full set and saved a 16-of-16 mask.
        let phys = physical_cores_from(16, |c| Some(format!("{c}\n")));
        assert_eq!(phys, (0..16).step_by(2).collect::<BTreeSet<usize>>());
        assert!(manual_mask_ok(&phys, 16));

        // SMT on, Linux numbering 0..15 + 16..31 siblings: one thread per core.
        let phys = physical_cores_from(32, |c| Some(format!("{},{}", c % 16, c % 16 + 16)));
        assert_eq!(phys, (0..16).collect::<BTreeSet<usize>>());

        // No sysfs at all.
        let phys = physical_cores_from(4, |_| None);
        assert_eq!(phys, [0usize, 2].into_iter().collect::<BTreeSet<usize>>());
        assert_eq!(physical_cores_from(1, |_| None).len(), 1);
    }

    #[test]
    fn test_manual_mask_must_keep_a_background_core() {
        let all: BTreeSet<usize> = (0..16).collect();
        assert!(!manual_mask_ok(&all, 16));
        assert!(!manual_mask_ok(&BTreeSet::new(), 16));
        assert!(!manual_mask_ok(&[0usize, 16].into_iter().collect(), 16));
        assert!(manual_mask_ok(&(0..15).collect(), 16));
        assert!(!manual_mask_ok(&[0usize].into_iter().collect(), 1));
    }

    #[test]
    fn test_cpu_grid_fits_min_width_content_column() {
        // 200 %: min window 760 - sidebar 210 - margins 48 = 502 logical = 1004 px.
        let (cw, gap, min_tile) = (1004, 16, 116);
        let cols = cpu_grid_cols(16, cw, gap, min_tile);
        assert!(cols < 8, "8 tiles of {min_tile}px cannot fit in {cw}px");
        let tile_w = (cw - gap * (cols as i32 - 1)) / cols as i32;
        assert!(tile_w >= min_tile);
        assert!(cols as i32 * tile_w + (cols as i32 - 1) * gap <= cw);
        // Default window keeps the 8-wide grid; small CPUs keep 4.
        assert_eq!(cpu_grid_cols(16, 2 * 702, gap, min_tile), 8);
        assert_eq!(cpu_grid_cols(4, 2 * 702, gap, min_tile), 4);
        assert_eq!(cpu_grid_cols(16, 10, gap, min_tile), 1);
    }

    #[test]
    fn test_poll_timeout_sleeps_until_the_nearest_deadline() {
        let now = Instant::now();
        // Hidden window, no toast: block until an X event or a signal (no idle wakeups).
        assert_eq!(poll_timeout_ms(now, None, None), -1);
        assert_eq!(poll_timeout_ms(now, Some(now + Duration::from_secs(3)), None), 3000);
        assert_eq!(
            poll_timeout_ms(
                now,
                Some(now + Duration::from_secs(3)),
                Some(now + Duration::from_millis(700))
            ),
            700
        );
        // Overdue deadlines poll without waiting; sub-millisecond ones round up, not to 0.
        assert_eq!(poll_timeout_ms(now + Duration::from_secs(5), Some(now), None), 0);
        assert_eq!(poll_timeout_ms(now, Some(now + Duration::from_micros(300)), None), 1);
        // Far-away deadlines never overflow into a negative (infinite) timeout.
        assert_eq!(
            poll_timeout_ms(now, Some(now + Duration::from_secs(10_000_000)), None),
            i32::MAX
        );
    }

    #[test]
    fn test_gpu_power_fallback_is_whole_watts_and_tolerates_junk() {
        assert_eq!(format_gpu_power(&["13.47", "240.00"]).as_deref(), Some("13 W / 240 W"));
        assert_eq!(format_gpu_power(&["[N/A]", "240.00"]).as_deref(), Some("[N/A] W / 240 W"));
        assert_eq!(format_gpu_power(&["NaN", "inf"]).as_deref(), Some("NaN W / inf W"));
        assert_eq!(format_gpu_power(&["12"]), None);
        assert_eq!(format_gpu_power(&[]), None);
        assert_eq!(format_gpu_power(&["", "240"]), None);
    }

    #[test]
    fn test_logs_signature_missing_dir_and_changes() {
        let base = std::env::temp_dir().join(format!("nfua-gm-sig-{}", std::process::id()));
        assert!(logs_signature(&base.join("missing")).is_empty());
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("b.csv"), "1").unwrap();
        fs::write(base.join("a.csv"), "1").unwrap();
        let s1 = logs_signature(&base);
        assert_eq!(s1.len(), 2);
        assert_eq!(s1[0].0, "a.csv", "sorted, so directory order never fakes a change");
        assert_eq!(logs_signature(&base), s1);
        fs::write(base.join("a.csv"), "12").unwrap();
        assert_ne!(logs_signature(&base), s1);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_custom_game_switched_off_stays_off() {
        let settings = json!({
            "game_allowlist": ["zz custom game", "other custom"],
            "game_blocklist": ["zz custom game"],
        });
        let games = discover_games(&settings, &json!({"games": []}));
        let g = games
            .iter()
            .find(|g| g.key == "zz custom game" && g.source == "Custom")
            .expect("custom entry listed");
        assert!(!g.enabled, "a blocklisted custom entry must show as off");
        let o = games.iter().find(|g| g.key == "other custom").unwrap();
        assert!(o.enabled);
    }

    #[test]
    fn w4_gamemode_optical_baseline_vscrollbar_and_resize_clamp() {
        assert!(should_isolate_probes(), "unit tests must isolate live telemetry probes");
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        text.set_mode(TextMode::HardPixel);

        // 1. Optical baseline centers glyphs across 100%-200% scales.
        for &scale in &[1.0_f32, 1.25, 1.5, 1.75, 2.0] {
            let bh = (32.0 * scale).round() as i32;
            let base = text.optical_baseline_y(40, bh, 12.5, scale, FontRole::UiBold);
            assert!(base > 40 && base < 40 + bh);
        }

        // 2. Interactive VScrollbar thumb drag, >=16px hit target, >=24px thumb floor, & resize-grow clamp.
        let mut st = GuiState::load();
        st.page = Page::Settings;
        let tok = ModernTokens::from_mode_accent(false, "#3399ff");
        let mut surf = ShmSurface::new_offscreen(760, 420);

        // Small viewport forces Settings scrollbar.
        render_gui_and_clamp(&mut surf, &mut text, &mut st, &tok, 1.0);
        let sb = st.vscroll.expect("small viewport must produce active scrollbar");
        assert!(sb.hit_w >= 16, "scrollbar hit_w={} < 16", sb.hit_w);
        assert!(sb.thumb_h >= VScrollbar::MIN_THUMB_PX);
        let (grab, _) = sb.on_press(sb.track_x, sb.thumb_y + sb.thumb_h / 2).expect("thumb press");
        st.scroll_y[Page::Settings as usize] = sb.drag_scroll(sb.track_y + sb.track_h, grab);
        assert!(st.scroll_y[Page::Settings as usize] > 0);

        // Grow height so content fits cleanly: pre-present render_gui_and_clamp resets stale scroll before presenting.
        let mut surf_tall = ShmSurface::new_offscreen(760, 1600);
        render_gui_and_clamp(&mut surf_tall, &mut text, &mut st, &tok, 1.0);
        assert_eq!(st.scroll_y[Page::Settings as usize], 0);
        assert!(st.vscroll.is_none());

        // Narrow window width does not overflow hits beyond surface width.
        st.page = Page::CpuAffinity;
        let mut surf_narrow = ShmSurface::new_offscreen(420, 600);
        render_gui_and_clamp(&mut surf_narrow, &mut text, &mut st, &tok, 1.0);
        for (hr, _) in &st.hits {
            assert!(hr.x >= 0 && hr.x + hr.w <= 420, "hit overflow at x={} w={}", hr.x, hr.w);
        }
    }
}
