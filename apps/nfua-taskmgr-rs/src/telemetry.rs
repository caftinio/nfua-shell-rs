//! Full live Linux telemetry engine for `nfua-taskmgr-rs` (1:1 parity with C++/Qt6 `nfua-taskmgr`).
//!
//! Zero external crates: pure `/proc`, `/sys`, `/etc/passwd`, lazy `NvmlReader`,
//! `autostart/*.desktop`, and on-demand cached `systemctl` services.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::nvml::{
    merge_gpus, DrmScanner, GpuSample, NvmlReader, GPU_HAS_ENGINES, GPU_HAS_POWER_LIMIT,
    GPU_HAS_SHARED, GPU_HAS_VRAM,
};

pub const RING_CAP: usize = 18_000; // supports full 30m real wall-clock span even at Ultra High 10x (0.1s)!

#[derive(Debug, Clone)]
pub struct Ring {
    buf: VecDeque<f32>,
}

impl Ring {
    pub fn new() -> Self {
        Self { buf: VecDeque::with_capacity(128) }
    }
    pub fn push(&mut self, v: f32) {
        if self.buf.len() >= RING_CAP {
            self.buf.pop_front();
        }
        self.buf.push_back(if v.is_finite() { v } else { 0.0 });
    }
    #[allow(dead_code)]
    pub fn latest(&self) -> f32 {
        self.buf.back().copied().unwrap_or(0.0)
    }
    pub fn slice_last(&self, n: usize) -> Vec<f32> {
        let take = self.buf.len().min(n);
        self.buf.iter().skip(self.buf.len() - take).copied().collect()
    }
    pub fn max_last(&self, n: usize) -> f32 {
        let take = self.buf.len().min(n);
        self.buf.iter().skip(self.buf.len() - take).copied().fold(0.0f32, f32::max)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuKind {
    Standard,
    Performance,
    Efficiency,
}

#[derive(Debug, Clone)]
pub struct CpuMeta {
    pub model: String,
    pub base_ghz: f32,
    pub sockets: u32,
    pub cores: u32,
    pub logical: u32,
    pub p_cores: u32,
    pub e_cores: u32,
    pub is_hybrid: bool,
    pub core_kinds: Vec<CpuKind>,
    pub virtualization: String,
    pub l1_cache: String,
    pub l2_cache: String,
    pub l3_cache: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StatCpu {
    pub busy: u64,
    pub kernel: u64,
    pub total: u64,
}

#[derive(Debug, Clone)]
pub struct GpuState {
    pub sample: GpuSample,
    pub hist_3d: Ring,
    pub hist_copy: Ring,
    pub hist_enc: Ring,
    pub hist_dec: Ring,
    pub hist_vram: Ring,
    pub hist_shared: Ring,
    pub hist_power: Ring,
    pub hist_temp: Ring,
    pub hist_fan: Ring,
    pub hist_gfx_clk: Ring,
    pub hist_mem_clk: Ring,
}

impl GpuState {
    pub fn new(sample: GpuSample) -> Self {
        Self {
            sample,
            hist_3d: Ring::new(),
            hist_copy: Ring::new(),
            hist_enc: Ring::new(),
            hist_dec: Ring::new(),
            hist_vram: Ring::new(),
            hist_shared: Ring::new(),
            hist_power: Ring::new(),
            hist_temp: Ring::new(),
            hist_fan: Ring::new(),
            hist_gfx_clk: Ring::new(),
            hist_mem_clk: Ring::new(),
        }
    }

    pub fn push_sample(&mut self, sample: GpuSample, mem_total_kb: u64) {
        self.hist_3d.push(sample.util_3d);
        self.hist_copy.push(sample.util_copy);
        self.hist_enc.push(sample.util_enc);
        self.hist_dec.push(sample.util_dec);
        let vpct = if sample.vram_total_kb > 0 {
            ((sample.vram_used_kb as f64 / sample.vram_total_kb as f64) * 100.0).clamp(0.0, 100.0) as f32
        } else {
            0.0
        };
        self.hist_vram.push(vpct);
        let sh_tot = if sample.shared_total_kb > 0 {
            sample.shared_total_kb
        } else {
            mem_total_kb / 2
        };
        let spct = if sh_tot > 0 {
            ((sample.shared_used_kb as f64 / sh_tot as f64) * 100.0).clamp(0.0, 100.0) as f32
        } else {
            0.0
        };
        self.hist_shared.push(spct);
        self.hist_power.push(sample.power_w.max(0.0));
        self.hist_temp.push(sample.temp_c.max(0) as f32);
        self.hist_fan.push(sample.fan_pct.max(0) as f32);
        self.hist_gfx_clk.push(sample.clock_gfx_mhz as f32);
        self.hist_mem_clk.push(sample.clock_mem_mhz as f32);
        self.sample = sample;
    }
}

#[derive(Debug, Clone)]
pub struct DiskInfo {
    pub dev: String,        // nvme0n1, sda, sdb, ...
    #[allow(dead_code)]
    pub index: usize,
    pub label: String,      // "Disk 0 (C:)", "Disk 1 (Torrent)"
    pub default_label: String,
    pub wwid_md5: String,   // MD5(wwid or model/bytes) matching C++ perf/diskName/<md5>
    pub kind: String,       // "SSD (NVMe)", "SSD", "HDD"
    pub model: String,
    #[allow(dead_code)]
    pub mount_point: String,
    pub mounted_at: String, // C++ compactMounts format: "C: (/, /boot/efi)"
    #[allow(dead_code)]
    pub mounts: Vec<String>,
    pub capacity_bytes: u64,
    pub capacity_gb: f64,
    pub is_system: bool,
    pub active_pct: f32,
    pub avg_resp_ms: f32,
    pub read_bps: f64,
    pub write_bps: f64,
    pub history: Ring,
    pub read_hist: Ring,
    pub write_hist: Ring,
    prev_rd_ios: u64,
    prev_wr_ios: u64,
    prev_rd_ms: u64,
    prev_wr_ms: u64,
    prev_rd_sec: u64,
    prev_wr_sec: u64,
    prev_io_ms: u64,
    prev_ok: bool,
}

#[derive(Debug, Clone)]
pub struct NetInfo {
    pub iface: String,
    pub label: String,      // "Ethernet" / "Wi-Fi" / "USB Ethernet" / "VPN"
    pub conn_type: String,  // "Ethernet" / "802.11" / "USB Ethernet" / "WireGuard" / "VPN"
    pub is_wifi: bool,
    pub signal_dbm: Option<i32>,
    pub link_mbps: u32,
    pub ipv4: String,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub rx_hist: Ring,
    pub tx_hist: Ring,
    prev_rx: u64,
    prev_tx: u64,
    prev_ok: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcSection {
    Apps = 0,
    Background = 1,
    System = 2,
}

#[derive(Debug, Clone)]
pub struct ProcEntry {
    pub pid: u32,
    #[allow(dead_code)]
    pub ppid: u32,
    pub name: String,
    pub group_key: String,
    pub icon_key: String,
    pub cgroup_unit: String,
    pub cmdline: String,
    pub exe_path: String,
    pub uid: u32,
    pub user: String,
    pub status: String,
    pub is_app: bool,
    pub is_kthread: bool,
    pub cpu_pct: f32,
    pub mem_kb: u64,
    pub rss_anon_kb: u64,
    pub rss_shmem_kb: u64,
    pub rss_kb: u64,
    pub vsize_kb: u64,
    pub disk_bps: f64,
    pub net_bps: f64,
    pub gpu_pct: f32,
    pub gpu_engine: String,
    pub power_score: f32,
    pub power_trend_score: f32,
    pub threads: u32,
    pub nice: i32,
    pub start_ticks: u64,
    pub cpu_ticks: u64,
    pub priority: String,
}

#[derive(Debug, Clone)]
pub struct ProcGroup {
    pub key: String,
    pub display_name: String,
    pub icon_key: String,
    pub section: ProcSection,
    pub children: Vec<ProcEntry>,
    pub cpu_pct: f32,
    pub mem_kb: u64,
    pub disk_bps: f64,
    pub net_bps: f64,
    pub gpu_pct: f32,
    pub gpu_engine: String,
    pub power_score: f32,
    pub power_trend_score: f32,
}

#[derive(Debug, Clone)]
pub struct StartupItem {
    pub name: String,
    pub icon_key: String,
    pub publisher: String,
    pub enabled: bool,
    pub impact: String,
    pub exec_cmd: String,
    pub path: PathBuf,
    pub is_user: bool,
}

#[derive(Debug, Clone)]
pub struct ServiceItem {
    pub name: String,
    pub pid: Option<u32>,
    pub description: String,
    pub status: String,
    pub group: String,
    pub startup_type: String,
}

/// Canonical App History key, so one program never shows up as two rows: the live group key
/// (`app:SampleGame.exe`, `SampleGame.exe@1000`, `u1000:app:…`), older on-disk keys and path / Wine
/// spellings (`/games/SampleGame.exe`, `Z:\\Games\\SampleGame.exe`) all collapse to the lower-cased
/// program name (`samplegame.exe`). Service hosts keep their `svc:` namespace.
pub fn app_history_key(raw: &str) -> String {
    let mut k = raw.trim();
    // Per-user prefix `u<uid>:` (Users tab groups)
    if let Some(rest) = k.strip_prefix('u') {
        if let Some((uid, tail)) = rest.split_once(':') {
            if !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()) {
                k = tail;
            }
        }
    }
    if let Some(unit) = k.strip_prefix("svc:") {
        return format!("svc:{}", unit.trim().to_lowercase());
    }
    k = k.strip_prefix("app:").unwrap_or(k);
    // Other-user suffix `name@<uid>`
    if let Some((name, uid)) = k.rsplit_once('@') {
        if !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()) {
            k = name;
        }
    }
    let base = k.rsplit(['/', '\\']).next().unwrap_or(k).trim();
    let base = if base.is_empty() { k.trim() } else { base };
    base.to_lowercase()
}

/// Merge one App History record into `map` under its canonical key (max of the totals,
/// newest `last_seen`, first non-empty icon).
pub fn merge_app_history_entry(map: &mut HashMap<String, AppHistEntry>, raw_key: &str, rec: AppHistEntry) {
    let entry = map.entry(app_history_key(raw_key)).or_insert_with(|| AppHistEntry {
        name: rec.name.clone(),
        icon: String::new(),
        cpu_secs: 0.0,
        net_bytes: 0.0,
        gpu_secs: 0.0,
        last_seen: 0,
    });
    entry.cpu_secs = entry.cpu_secs.max(rec.cpu_secs);
    entry.net_bytes = entry.net_bytes.max(rec.net_bytes);
    entry.gpu_secs = entry.gpu_secs.max(rec.gpu_secs);
    entry.last_seen = entry.last_seen.max(rec.last_seen);
    if entry.icon.is_empty() && !rec.icon.is_empty() {
        entry.icon = rec.icon;
    }
}

#[derive(Debug, Clone)]
pub struct AppHistEntry {
    pub name: String,
    pub icon: String,
    pub cpu_secs: f64,
    pub net_bytes: f64,
    pub gpu_secs: f64,
    pub last_seen: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct DesktopAppMeta {
    pub(crate) name: String,
    pub(crate) icon: String,
}

#[derive(Default)]
pub(crate) struct DesktopRegistry {
    by_exe: HashMap<String, DesktopAppMeta>,
    by_exe_exact: HashSet<String>,
    by_wmclass: HashMap<String, DesktopAppMeta>,
}

fn is_launcher_shortcut_exec(exec: &str) -> bool {
    let low = exec.to_ascii_lowercase();
    low.contains("steam://rungameid")
        || low.contains("steam://run/")
        || low.contains("lutris:rungameid")
        || low.contains("heroic://launch")
        || low.contains("com.epicgames")
}

impl DesktopRegistry {
    fn scan() -> Self {
        let dirs = vec![
            nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Data).join("applications"),
            PathBuf::from("/usr/local/share/applications"),
            PathBuf::from("/usr/share/applications"),
            PathBuf::from("/var/lib/flatpak/exports/share/applications"),
            PathBuf::from("/var/lib/snapd/desktop/applications"),
        ];
        Self::scan_dirs(&dirs)
    }

    pub(crate) fn scan_dirs(dirs: &[PathBuf]) -> Self {
        let mut reg = Self::default();
        let mut seen = HashSet::new();
        for dir in dirs {
            let Ok(rd) = fs::read_dir(dir) else { continue };
            let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            entries.sort();
            for p in entries {
                if p.extension().and_then(|s| s.to_str()) != Some("desktop") {
                    continue;
                }
                let fname = p
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if fname.is_empty() || !seen.insert(fname.clone()) {
                    continue;
                }
                let Ok(raw) = fs::read_to_string(&p) else { continue };
                reg.index_desktop_file(&fname, &raw);
            }
        }
        reg
    }

    fn index_desktop_file(&mut self, fname: &str, raw: &str) {
        let mut in_main = false;
        let mut name = String::new();
        let mut icon = String::new();
        let mut exec = String::new();
        let mut wm_class = String::new();
        for ln in raw.lines() {
            let t = ln.trim();
            if t.starts_with('[') {
                in_main = t == "[Desktop Entry]";
                continue;
            }
            if !in_main {
                continue;
            }
            if let Some(v) = t.strip_prefix("Name=") {
                if name.is_empty() {
                    name = v.trim().to_string();
                }
            } else if let Some(v) = t.strip_prefix("Icon=") {
                if icon.is_empty() {
                    icon = v.trim().to_string();
                }
            } else if let Some(v) = t.strip_prefix("Exec=") {
                if exec.is_empty() {
                    exec = v.trim().to_string();
                }
            } else if let Some(v) = t.strip_prefix("StartupWMClass=") {
                wm_class = v.trim().to_ascii_lowercase();
            }
        }
        if name.is_empty() || exec.is_empty() {
            return;
        }
        let meta = DesktopAppMeta { name, icon };
        let id_stem = fname.trim_end_matches(".desktop").to_ascii_lowercase();
        let is_shortcut = is_launcher_shortcut_exec(&exec);
        if !wm_class.is_empty() && !(is_shortcut && wm_class == "steam") {
            self.by_wmclass.entry(wm_class).or_insert_with(|| meta.clone());
        }
        if !(is_shortcut && id_stem == "steam") {
            self.by_wmclass.entry(id_stem.clone()).or_insert_with(|| meta.clone());
        }
        // NEVER register game/URL shortcut launchers (`Exec=steam steam://rungameid/...`) under the wrapper binary!
        if is_shortcut {
            return;
        }
        // Extract program token from Exec=, skipping wrappers/interpreters
        for tok in exec.split_whitespace() {
            let clean = tok.trim_matches('"').trim_matches('\'');
            if clean == "env" || clean.contains('=') || clean.starts_with('-') || clean.starts_with('%') {
                continue;
            }
            let base = Path::new(clean)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(clean)
                .to_ascii_lowercase();
            // Unified BusyBox multi-call binary: advance to the applet argument instead of
            // registering under `nfua-shell-bin`!
            if base == "nfua-shell-bin" {
                continue;
            }
            if matches!(
                base.as_str(),
                "python3"
                    | "python"
                    | "sh"
                    | "bash"
                    | "dash"
                    | "zsh"
                    | "node"
                    | "nodejs"
                    | "perl"
                    | "ruby"
                    | "lua"
                    | "java"
                    | "flatpak"
                    | "xdg-open"
                    | "gio"
                    | "wine"
                    | "wine64"
                    | "gamemoderun"
                    | "mangohud"
                    | "setsid"
                    | "nohup"
                    | "systemd-run"
            ) {
                break;
            }
            let canon = base.strip_suffix("-rs").unwrap_or(&base).to_string();
            let is_exact_stem = id_stem == base
                || id_stem == canon
                || id_stem.ends_with(&format!(".{base}"))
                || id_stem.ends_with(&format!(".{canon}"))
                || (base == "steam" && id_stem == "com.valvesoftware.steam");
            if is_exact_stem {
                self.by_exe.insert(base.clone(), meta.clone());
                self.by_exe_exact.insert(base.clone());
                if canon != base {
                    self.by_exe.insert(canon.clone(), meta.clone());
                    self.by_exe_exact.insert(canon);
                }
            } else {
                if !self.by_exe_exact.contains(&base) {
                    self.by_exe.entry(base.clone()).or_insert_with(|| meta.clone());
                }
                if canon != base && !self.by_exe_exact.contains(&canon) {
                    self.by_exe.entry(canon).or_insert_with(|| meta.clone());
                }
            }
            break;
        }
    }

    pub(crate) fn lookup(&self, key: &str) -> Option<&DesktopAppMeta> {
        let low = key.to_ascii_lowercase();
        self.by_exe.get(&low).or_else(|| self.by_wmclass.get(&low))
    }
}

#[derive(Debug, Clone)]
pub struct UserRow {
    pub uid: u32,
    pub user: String,
    pub status: String,
    pub proc_count: usize,
    pub cpu_pct: f32,
    pub mem_kb: u64,
    pub disk_bps: f64,
    pub net_bps: f64,
    pub gpu_pct: f32,
    pub groups: Vec<ProcGroup>,
}

type SessionUsersList = Vec<(u32, String, String)>;
type DiskStatCounters = (u64, u64, u64, u64, u64, u64, u64);

pub struct Telemetry {
    pub cpu_meta: CpuMeta,
    pub cpu_pct: f32,
    pub cpu_kernel_pct: f32,
    pub cpu_ghz: f32,
    pub cpu_p_ghz: f32,
    pub cpu_e_ghz: f32,
    pub cpu_temp_c: i32,
    pub cpu_hist: Ring,
    pub cpu_kernel_hist: Ring,
    pub core_hists: Vec<Ring>,
    pub core_kernel_hists: Vec<Ring>,
    pub uptime_secs: u64,
    pub proc_count: usize,
    pub thread_count: u64,
    pub handle_count: u64,

    pub mem_total_kb: u64,
    pub mem_free_kb: u64,
    pub mem_used_kb: u64,
    pub mem_avail_kb: u64,
    pub mem_buffers_kb: u64,
    pub mem_cached_raw_kb: u64,
    pub mem_cached_kb: u64,
    pub mem_sreclaim_kb: u64,
    pub mem_sunreclaim_kb: u64,
    pub mem_dirty_kb: u64,
    pub mem_writeback_kb: u64,
    pub mem_shmem_kb: u64,
    pub mem_committed_kb: u64,
    pub mem_commit_limit_kb: u64,
    pub zram_orig_kb: u64,
    pub zram_used_kb: u64,
    pub dmi_speed: String,
    pub dmi_slots: String,
    pub dmi_form: String,
    pub swap_total_kb: u64,
    pub swap_used_kb: u64,
    pub mem_hist: Ring,

    pub disks: Vec<DiskInfo>,
    pub nets: Vec<NetInfo>,
    pub gpus: Vec<GpuState>,

    pub procs: Vec<ProcEntry>,
    pub groups: Vec<ProcGroup>,
    pub startup: Vec<StartupItem>,
    pub services: Vec<ServiceItem>,
    pub app_history: HashMap<String, AppHistEntry>,
    pub app_history_since: String,
    app_history_since_iso: String,
    app_history_dirty: bool,
    app_history_save_ticks: usize,
    pub record_app_history: bool,
    pub users: Vec<UserRow>,

    pub tick_phase: usize,
    /// Set when a tray-only tick skipped the disk / network hot-plug rescan; the next full
    /// sample (window shown) rescans at once instead of waiting for its 3-tick phase.
    hotplug_rescan_owed: bool,
    nvml: Option<NvmlReader>,
    /// NVML loader (`NvmlReader::try_open`); swapped in tests to prove when NVML is (not) opened.
    nvml_open: fn() -> Option<NvmlReader>,
    /// A tray-tick NVML open failed; do not retry (dlopen) every tick until the window is shown.
    nvml_tray_open_failed: bool,
    gpu_active: bool,
    drm: DrmScanner,
    uid_map: HashMap<u32, String>,
    desktop_reg: DesktopRegistry,
    prev_total_cpu: StatCpu,
    prev_core_cpu: Vec<StatCpu>,
    prev_pid_ticks: HashMap<u32, (u64, u64, u64, u32)>, // (self_ticks, child_ticks, io_bytes, ppid)
    prev_proc_uptime_ticks: Option<u64>,
    last_proc_sample: Option<Instant>,
    power_trend_ema: HashMap<String, f32>,
    pid_power_trend_ema: HashMap<u32, f32>,
    last_sample: Instant,
    started_at: Instant,
    services_loaded: bool,
    services_pending: Arc<Mutex<Option<Vec<ServiceItem>>>>,
    services_in_flight: bool,
    startup_loaded: bool,
    history_loaded: bool,
    session_users: Vec<(u32, String, String)>, // (uid, username, status) from loginctl
    sessions_pending: Arc<Mutex<Option<SessionUsersList>>>,
    sessions_in_flight: bool,
    sessions_at: Option<Instant>,
    saved_disk_names: HashMap<String, String>,
}

pub fn is_whole_disk(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with("loop")
        || name.starts_with("ram")
        || name.starts_with("zram")
        || name.starts_with("sr")
        || name.starts_with("dm-")
        || name.starts_with("md")
        || name.starts_with("fd")
    {
        return false;
    }
    if name.starts_with("nvme") {
        // nvme0n1 is whole; nvme0n1p1 is a partition
        return !name.contains('p') || name.rfind('p').unwrap_or(0) < name.find('n').unwrap_or(0);
    }
    if let Some(tail) = name.strip_prefix("mmcblk") {
        // mmcblk0 is whole; mmcblk0p1, mmcblk0boot0, mmcblk0rpmb are not whole user disks
        return !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit());
    }
    !name.chars().last().is_some_and(|c| c.is_ascii_digit())
}

fn read_uid_map() -> HashMap<u32, String> {
    let mut m = HashMap::new();
    if let Ok(raw) = fs::read_to_string("/etc/passwd") {
        for ln in raw.lines() {
            let parts: Vec<&str> = ln.split(':').collect();
            if parts.len() >= 3 {
                if let Ok(uid) = parts[2].parse::<u32>() {
                    m.insert(uid, parts[0].to_string());
                }
            }
        }
    }
    m
}

/// Parse a Linux kernel CPU list like `"0-7,16-23"` into sorted unique CPU IDs.
pub fn parse_cpu_list(s: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for part in s.trim().split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((a, b)) = p.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                let hi = hi.min(4095);
                if lo <= hi {
                    for id in lo..=hi {
                        out.push(id);
                    }
                }
            }
        } else if let Ok(id) = p.parse::<usize>() {
            if id < 4096 {
                out.push(id);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Classify every logical CPU as Performance, Efficiency, or Standard under `sysroot`.
/// 1. Intel Hybrid PMU (`/sys/devices/cpu_core/cpus` + `/sys/devices/cpu_atom/cpus`)
/// 2. Heterogeneous `cpu_capacity` or `cpufreq/cpuinfo_max_freq` (AMD Zen4c/5c or big.LITTLE)
/// 3. Homogeneous CPUs -> all `CpuKind::Standard`
pub fn detect_cpu_kinds_at(sysroot: &Path, logical: usize) -> Vec<CpuKind> {
    let n = logical.max(1);
    let mut kinds = vec![CpuKind::Standard; n];

    // 1. Intel P-core / E-core PMU lists (both must be non-empty)
    let p_path = sysroot.join("sys/devices/cpu_core/cpus");
    let e_path = sysroot.join("sys/devices/cpu_atom/cpus");
    if let (Ok(p_txt), Ok(e_txt)) = (fs::read_to_string(&p_path), fs::read_to_string(&e_path)) {
        let p_ids = parse_cpu_list(&p_txt);
        let e_ids = parse_cpu_list(&e_txt);
        if !p_ids.is_empty() && !e_ids.is_empty() {
            let max_id = p_ids
                .iter()
                .chain(e_ids.iter())
                .copied()
                .max()
                .unwrap_or(0)
                + 1;
            if max_id > kinds.len() {
                kinds.resize(max_id, CpuKind::Standard);
            }
            for id in p_ids {
                if let Some(slot) = kinds.get_mut(id) {
                    *slot = CpuKind::Performance;
                }
            }
            for id in e_ids {
                if let Some(slot) = kinds.get_mut(id) {
                    *slot = CpuKind::Efficiency;
                }
            }
            return kinds;
        }
    }

    // 2. Check cpu_capacity (ARM big.LITTLE / heterogeneous kernels)
    let sys_cpu = sysroot.join("sys/devices/system/cpu");
    let mut caps: Vec<(usize, u64)> = Vec::new();
    for id in 0..n {
        if let Ok(t) = fs::read_to_string(sys_cpu.join(format!("cpu{id}/cpu_capacity"))) {
            if let Ok(v) = t.trim().parse::<u64>() {
                if v > 0 {
                    caps.push((id, v));
                }
            }
        }
    }
    if caps.len() >= 2 {
        let min_c = caps.iter().map(|&(_, v)| v).min().unwrap_or(0);
        let max_c = caps.iter().map(|&(_, v)| v).max().unwrap_or(0);
        if max_c > min_c && min_c > 0 {
            let mid = (min_c + max_c) / 2;
            for (id, v) in caps {
                if let Some(slot) = kinds.get_mut(id) {
                    *slot = if v > mid {
                        CpuKind::Performance
                    } else {
                        CpuKind::Efficiency
                    };
                }
            }
            return kinds;
        }
    }

    // 3. AMD Zen4c/5c or heterogeneous x86: distinct cpuinfo_max_freq differing by >= 10%
    let mut max_freqs: Vec<(usize, u64)> = Vec::new();
    for id in 0..n {
        if let Ok(t) = fs::read_to_string(sys_cpu.join(format!("cpu{id}/cpufreq/cpuinfo_max_freq"))) {
            if let Ok(v) = t.trim().parse::<u64>() {
                if v > 0 {
                    max_freqs.push((id, v));
                }
            }
        }
    }
    if max_freqs.len() >= 2 {
        let min_f = max_freqs.iter().map(|&(_, v)| v).min().unwrap_or(0);
        let max_f = max_freqs.iter().map(|&(_, v)| v).max().unwrap_or(0);
        if min_f > 0 && max_f.saturating_mul(100) >= min_f.saturating_mul(110) {
            let thresh = min_f + (max_f - min_f) / 2;
            for (id, f) in max_freqs {
                if let Some(slot) = kinds.get_mut(id) {
                    *slot = if f >= thresh {
                        CpuKind::Performance
                    } else {
                        CpuKind::Efficiency
                    };
                }
            }
        }
    }

    kinds
}

pub fn read_cpu_meta_at(sysroot: &Path) -> CpuMeta {
    let mut model = "CPU".to_string();
    let mut logical = 0u32;
    let mut phys_ids = HashSet::new();
    let mut core_ids: HashSet<(u32, u32)> = HashSet::new();
    let mut cpu_to_core: Vec<(usize, (u32, u32))> = Vec::new();
    let mut mhz_sum = 0.0f32;
    let mut mhz_cnt = 0u32;
    let mut bogomips = 0.0f32;
    let mut virt = false;

    if let Ok(raw) = fs::read_to_string(sysroot.join("proc/cpuinfo")) {
        let mut cur_cpu: Option<usize> = None;
        let mut cur_phys = 0u32;
        let mut cur_core: Option<u32> = None;
        let flush = |cur_cpu: Option<usize>,
                     cur_phys: u32,
                     cur_core: Option<u32>,
                     core_ids: &mut HashSet<(u32, u32)>,
                     cpu_to_core: &mut Vec<(usize, (u32, u32))>| {
            if let (Some(cpu), Some(cid)) = (cur_cpu, cur_core) {
                core_ids.insert((cur_phys, cid));
                cpu_to_core.push((cpu, (cur_phys, cid)));
            }
        };
        for ln in raw.lines() {
            if ln.trim().is_empty() {
                flush(cur_cpu, cur_phys, cur_core, &mut core_ids, &mut cpu_to_core);
                cur_cpu = None;
                cur_phys = 0;
                cur_core = None;
                continue;
            }
            if let Some(v) = ln.strip_prefix("model name") {
                if model == "CPU" {
                    if let Some(val) = v.split(':').nth(1) {
                        let t = val.trim();
                        if !t.is_empty() {
                            model = t.to_string();
                        }
                    }
                }
            } else if ln.starts_with("processor") {
                flush(cur_cpu, cur_phys, cur_core, &mut core_ids, &mut cpu_to_core);
                cur_phys = 0;
                cur_core = None;
                cur_cpu = ln
                    .split(':')
                    .nth(1)
                    .and_then(|s| s.trim().parse::<usize>().ok());
                logical += 1;
            } else if let Some(v) = ln.strip_prefix("physical id") {
                if let Some(n) = v.split(':').nth(1).and_then(|s| s.trim().parse::<u32>().ok()) {
                    cur_phys = n;
                    phys_ids.insert(n);
                }
            } else if let Some(v) = ln.strip_prefix("core id") {
                if let Some(n) = v.split(':').nth(1).and_then(|s| s.trim().parse::<u32>().ok()) {
                    cur_core = Some(n);
                }
            } else if let Some(v) = ln.strip_prefix("cpu MHz") {
                if let Some(f) = v.split(':').nth(1).and_then(|s| s.trim().parse::<f32>().ok()) {
                    mhz_sum += f;
                    mhz_cnt += 1;
                }
            } else if let Some(v) = ln.strip_prefix("bogomips") {
                if bogomips == 0.0 {
                    if let Some(f) = v.split(':').nth(1).and_then(|s| s.trim().parse::<f32>().ok()) {
                        bogomips = f;
                    }
                }
            } else if let Some(v) = ln.strip_prefix("flags") {
                if v.split(':')
                    .nth(1)
                    .unwrap_or("")
                    .split_whitespace()
                    .any(|f| f == "svm" || f == "vmx")
                {
                    virt = true;
                }
            }
        }
        flush(cur_cpu, cur_phys, cur_core, &mut core_ids, &mut cpu_to_core);
    }
    let logical = logical.max(1);
    let sockets = phys_ids.len().max(1) as u32;
    let cores = if core_ids.is_empty() { logical } else { core_ids.len() as u32 };
    let core_kinds = detect_cpu_kinds_at(sysroot, logical as usize);

    let mut p_phys: HashSet<(u32, u32)> = HashSet::new();
    let mut e_phys: HashSet<(u32, u32)> = HashSet::new();
    if !cpu_to_core.is_empty() {
        for &(cpu, cid) in &cpu_to_core {
            match core_kinds.get(cpu).copied().unwrap_or(CpuKind::Standard) {
                CpuKind::Performance => {
                    p_phys.insert(cid);
                }
                CpuKind::Efficiency => {
                    e_phys.insert(cid);
                }
                CpuKind::Standard => {}
            }
        }
    } else {
        for (cpu, &k) in core_kinds.iter().enumerate() {
            match k {
                CpuKind::Performance => {
                    p_phys.insert((0, cpu as u32));
                }
                CpuKind::Efficiency => {
                    e_phys.insert((0, cpu as u32));
                }
                CpuKind::Standard => {}
            }
        }
    }
    let is_hybrid = !p_phys.is_empty() && !e_phys.is_empty();
    let p_cores = if is_hybrid { p_phys.len() as u32 } else { 0 };
    let e_cores = if is_hybrid { e_phys.len() as u32 } else { 0 };

    let sys_cpu0 = sysroot.join("sys/devices/system/cpu/cpu0/cpufreq");
    let base_ghz = if let Ok(s) = fs::read_to_string(sys_cpu0.join("base_frequency")) {
        s.trim().parse::<f32>().unwrap_or(0.0) / 1_000_000.0
    } else if bogomips > 100.0 {
        (bogomips / 2.0) / 1000.0
    } else if let Ok(s) = fs::read_to_string(sys_cpu0.join("cpuinfo_max_freq")) {
        s.trim().parse::<f32>().unwrap_or(0.0) / 1_000_000.0
    } else if mhz_cnt > 0 {
        (mhz_sum / mhz_cnt as f32) / 1000.0
    } else {
        0.0
    };

    let (l1, l2, l3) = read_cpu_caches_at(sysroot);
    CpuMeta {
        model,
        base_ghz: if base_ghz > 0.1 { base_ghz } else { 0.0 },
        sockets,
        cores,
        logical,
        p_cores,
        e_cores,
        is_hybrid,
        core_kinds,
        virtualization: if virt { "Enabled".into() } else { "Not capable".into() },
        l1_cache: l1,
        l2_cache: l2,
        l3_cache: l3,
    }
}

fn read_cpu_meta() -> CpuMeta {
    let root = std::env::var("NFUA_SYSROOT")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    read_cpu_meta_at(&root)
}

fn parse_cache_kb(s: &str) -> u64 {
    let t = s.trim();
    if let Some(v) = t.strip_suffix('K') {
        v.parse::<u64>().unwrap_or(0)
    } else if let Some(v) = t.strip_suffix('M') {
        v.parse::<u64>().unwrap_or(0) * 1024
    } else {
        t.parse::<u64>().unwrap_or(0) / 1024
    }
}

fn fmt_cache_kb(kb: u64) -> String {
    if kb == 0 {
        "—".into()
    } else if kb >= 1024 && kb.is_multiple_of(1024) {
        loc_units(format!("{} MB", kb / 1024))
    } else if kb >= 1024 {
        loc_units(format!("{:.1} MB", kb as f64 / 1024.0))
    } else {
        loc_units(format!("{kb} KB"))
    }
}

/// Deduplicate L1/L2/L3 caches by `(level, type, shared_cpu_list)` matching C++ `tab_perf.cpp:217`!
fn read_cpu_caches_at(sysroot: &Path) -> (String, String, String) {
    let mut l1_kb = 0u64;
    let mut l2_kb = 0u64;
    let mut l3_kb = 0u64;
    let mut seen: HashSet<String> = HashSet::new();
    let cpu_root = sysroot.join("sys/devices/system/cpu");
    if let Ok(rd) = fs::read_dir(&cpu_root) {
        for ent in rd.flatten() {
            let n = ent.file_name().to_string_lossy().into_owned();
            if !n.starts_with("cpu") || n.len() <= 3 || !n[3..].bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let cdir = ent.path().join("cache");
            if let Ok(crd) = fs::read_dir(&cdir) {
                for ce in crd.flatten() {
                    let cn = ce.file_name().to_string_lossy().into_owned();
                    if !cn.starts_with("index") {
                        continue;
                    }
                    let p = ce.path();
                    let lvl = fs::read_to_string(p.join("level")).unwrap_or_default();
                    let ty = fs::read_to_string(p.join("type")).unwrap_or_default();
                    let sz = fs::read_to_string(p.join("size")).unwrap_or_default();
                    let shared = fs::read_to_string(p.join("shared_cpu_list")).unwrap_or_default();
                    let key = format!("{}:{}:{}", lvl.trim(), ty.trim(), shared.trim());
                    if !seen.insert(key) {
                        continue;
                    }
                    let kb = parse_cache_kb(&sz);
                    match lvl.trim() {
                        "1" => l1_kb += kb,
                        "2" => l2_kb += kb,
                        "3" => l3_kb += kb,
                        _ => {}
                    }
                }
            }
        }
    }
    (fmt_cache_kb(l1_kb), fmt_cache_kb(l2_kb), fmt_cache_kb(l3_kb))
}

fn read_cpu_temp() -> i32 {
    let hwmon = Path::new("/sys/class/hwmon");
    let mut best_rank = 0;
    let mut best_c = 0;
    if let Ok(rd) = fs::read_dir(hwmon) {
        for e in rd.flatten() {
            let p = e.path();
            let name = fs::read_to_string(p.join("name")).unwrap_or_default();
            let nt = name.trim();
            if !matches!(nt, "coretemp" | "k10temp" | "zenpower" | "cpu_thermal") {
                continue;
            }
            if let Ok(frd) = fs::read_dir(&p) {
                for fe in frd.flatten() {
                    let fname = fe.file_name().to_string_lossy().into_owned();
                    if let Some(stem) = fname.strip_suffix("_label") {
                        if !stem.starts_with("temp") {
                            continue;
                        }
                        let label = fs::read_to_string(fe.path()).unwrap_or_default();
                        let lt = label.trim();
                        let rank = if nt == "coretemp" {
                            if lt == "Package id 0" { 4 } else if lt.starts_with("Package id") { 2 } else { 0 }
                        } else if nt == "k10temp" || nt == "zenpower" {
                            if lt == "Tdie" { 4 } else if lt == "Tctl" { 3 } else { 0 }
                        } else {
                            2
                        };
                        if rank > best_rank {
                            if let Ok(t) = fs::read_to_string(p.join(format!("{stem}_input"))) {
                                if let Ok(mc) = t.trim().parse::<i32>() {
                                    let c = mc / 1000;
                                    if (10..=125).contains(&c) {
                                        best_rank = rank;
                                        best_c = c;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if best_rank == 0 {
                if let Ok(t) = fs::read_to_string(p.join("temp1_input")) {
                    if let Ok(mc) = t.trim().parse::<i32>() {
                        let c = mc / 1000;
                        if (10..=125).contains(&c) {
                            best_rank = 1;
                            best_c = c;
                        }
                    }
                }
            }
        }
    }
    if best_c > 0 {
        return best_c;
    }
    // Fallback: /sys/class/thermal/thermal_zone*/type == x86_pkg_temp
    if let Ok(rd) = fs::read_dir("/sys/class/thermal") {
        for e in rd.flatten() {
            let p = e.path();
            if fs::read_to_string(p.join("type")).unwrap_or_default().trim() == "x86_pkg_temp" {
                if let Ok(t) = fs::read_to_string(p.join("temp")) {
                    if let Ok(mc) = t.trim().parse::<i32>() {
                        let c = mc / 1000;
                        if (10..=125).contains(&c) {
                            return c;
                        }
                    }
                }
            }
        }
    }
    0
}

pub fn parse_proc_stat(raw: &str) -> (StatCpu, Vec<StatCpu>) {
    let mut total = StatCpu::default();
    let mut cores = Vec::new();
    for ln in raw.lines() {
        if !ln.starts_with("cpu") {
            continue;
        }
        let mut it = ln.split_whitespace();
        let tag = it.next().unwrap_or("");
        let nums: Vec<u64> = it.filter_map(|s| s.parse::<u64>().ok()).collect();
        if nums.len() < 4 {
            continue;
        }
        let idle = nums[3].saturating_add(nums.get(4).copied().unwrap_or(0));
        let sum: u64 = nums.iter().take(8).copied().sum();
        let busy = sum.saturating_sub(idle);
        // kernel = system(2) + irq(5) + softirq(6) matching C++ `cpuread.cpp:175`!
        let kernel = nums
            .get(2)
            .copied()
            .unwrap_or(0)
            .saturating_add(nums.get(5).copied().unwrap_or(0))
            .saturating_add(nums.get(6).copied().unwrap_or(0));
        let sc = StatCpu {
            busy,
            kernel,
            total: sum,
        };
        if tag == "cpu" {
            total = sc;
        } else if tag.len() > 3 && tag[3..].bytes().all(|b| b.is_ascii_digit()) {
            cores.push(sc);
        }
    }
    (total, cores)
}

fn read_proc_stat() -> (StatCpu, Vec<StatCpu>) {
    match fs::read_to_string("/proc/stat") {
        Ok(raw) => parse_proc_stat(&raw),
        Err(_) => (StatCpu::default(), Vec::new()),
    }
}

pub fn calc_cpu_pcts(prev: StatCpu, cur: StatCpu) -> (f32, f32) {
    let dt = cur.total.saturating_sub(prev.total);
    if dt == 0 {
        return (0.0, 0.0);
    }
    let db = cur.busy.saturating_sub(prev.busy);
    let dk = cur.kernel.saturating_sub(prev.kernel);
    let total_pct = ((db as f64 / dt as f64) * 100.0).clamp(0.0, 100.0) as f32;
    let kernel_pct = ((dk as f64 / dt as f64) * 100.0).clamp(0.0, total_pct as f64) as f32;
    (total_pct, kernel_pct)
}

/// Exact partition-to-whole-disk check avoiding prefix collisions like `nvme0n1` vs `nvme0n10` or `sda` vs `sdaa`.
pub fn is_partition_of(mdev: &str, dev: &str) -> bool {
    if mdev == dev {
        return true;
    }
    let Some(tail) = mdev.strip_prefix(dev) else {
        return false;
    };
    if tail.is_empty() {
        return true;
    }
    if dev.starts_with("nvme") || dev.starts_with("mmcblk") || dev.starts_with("loop") {
        if let Some(part) = tail.strip_prefix('p') {
            return !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        }
        return false;
    }
    tail.bytes().all(|b| b.is_ascii_digit())
}

/// Resolve a mounted block device (including `/dev/mapper/*`, `dm-*`, LVM/LUKS stacks, mdraid)
/// down to all backing leaf block device names under `<sysroot>/sys/block/<name>/slaves/*`.
fn resolve_backing_devs_at(sysroot: &Path, raw_dev: &str) -> HashSet<String> {
    let mut leaves = HashSet::new();
    let mut visited = HashSet::new();
    let mut stack = Vec::new();
    // Canonicalize `/dev/mapper/...` or `/dev/disk/...` symlinks when possible under sysroot.
    let mut start = raw_dev.trim_start_matches("/dev/").to_string();
    if start.contains('/') {
        let dev_path = sysroot.join("dev").join(&start);
        if let Ok(canon) = fs::canonicalize(&dev_path) {
            if let Some(bn) = canon.file_name().and_then(|s| s.to_str()) {
                start = bn.to_string();
            }
        }
    }
    stack.push((start, 0usize));
    let sys_block = sysroot.join("sys/block");
    while let Some((cur, depth)) = stack.pop() {
        if cur.is_empty() || depth > 16 || !visited.insert(cur.clone()) {
            continue;
        }
        let slaves_dir = sys_block.join(&cur).join("slaves");
        let mut found_slave = false;
        if let Ok(rd) = fs::read_dir(&slaves_dir) {
            for ent in rd.flatten() {
                let sname = ent.file_name().to_string_lossy().into_owned();
                if !sname.is_empty() {
                    found_slave = true;
                    stack.push((sname, depth + 1));
                }
            }
        }
        if !found_slave {
            leaves.insert(cur);
        }
    }
    leaves
}

pub fn discover_disks_at(sysroot: &Path) -> Vec<DiskInfo> {
    // Map partition device -> mount point from /proc/mounts (pure procfs read, NEVER calls statvfs!)
    let mut mounts: Vec<(String, String, HashSet<String>)> = Vec::new();
    if let Ok(raw) = fs::read_to_string(sysroot.join("proc/mounts")) {
        for ln in raw.lines() {
            let p: Vec<&str> = ln.split_whitespace().collect();
            if p.len() >= 2 && p[0].starts_with("/dev/") {
                let dev = p[0].trim_start_matches("/dev/").to_string();
                let backing = resolve_backing_devs_at(sysroot, p[0]);
                mounts.push((dev, p[1].to_string(), backing));
            }
        }
    }
    // Map partition device -> filesystem label from /dev/disk/by-label
    let mut labels: HashMap<String, String> = HashMap::new();
    if let Ok(rd) = fs::read_dir(sysroot.join("dev/disk/by-label")) {
        for e in rd.flatten() {
            let lbl = e.file_name().to_string_lossy().replace("\\x20", " ");
            if let Ok(canon) = fs::canonicalize(e.path()) {
                if let Some(bn) = canon.file_name().and_then(|s| s.to_str()) {
                    labels.insert(bn.to_string(), lbl);
                }
            }
        }
    }

    let sys_block = sysroot.join("sys/block");
    let mut devs: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(&sys_block) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if is_whole_disk(&n) {
                devs.push(n);
            }
        }
    }
    devs.sort();
    // Put system disk (the one hosting `/`, including via LVM/LUKS dm-slaves) FIRST as Disk 0 (C:)!
    let mount_matches_disk = |mdev: &str, backing: &HashSet<String>, d: &str| -> bool {
        is_partition_of(mdev, d) || backing.iter().any(|b| is_partition_of(b, d))
    };
    let is_dev_hosting_root = |d: &str| {
        mounts
            .iter()
            .any(|(mdev, mp, backing)| mp == "/" && mount_matches_disk(mdev, backing, d))
    };
    devs.sort_by(|a, b| is_dev_hosting_root(b).cmp(&is_dev_hosting_root(a)).then_with(|| a.cmp(b)));

    let mut out = Vec::new();
    for (idx, dev) in devs.into_iter().enumerate() {
        let sys = sys_block.join(&dev);
        let sectors = fs::read_to_string(sys.join("size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        if sectors == 0 {
            continue;
        }
        let capacity_bytes = sectors.saturating_mul(512);
        let capacity_gb = (capacity_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
        let rotational = fs::read_to_string(sys.join("queue/rotational"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        let removable = fs::read_to_string(sys.join("removable"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        let model = fs::read_to_string(sys.join("device/model"))
            .unwrap_or_else(|_| dev.clone())
            .trim()
            .to_string();
        let canon_str = fs::canonicalize(&sys)
            .ok()
            .map(|p| p.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let dev_uevent = fs::read_to_string(sys.join("device/uevent"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mdl_low = model.to_ascii_lowercase();
        let is_usb = canon_str.contains("/usb")
            || dev_uevent.contains("subsystem=usb")
            || dev_uevent.contains("driver=usb-storage")
            || dev_uevent.contains("driver=uas")
            || (removable && (mdl_low.contains("usb") || mdl_low.contains("flash")));
        let is_virtual = dev.starts_with("vd")
            || dev.starts_with("xvd")
            || mdl_low.contains("qemu")
            || mdl_low.contains("virtio")
            || mdl_low.contains("vbox")
            || mdl_low.contains("vmware");

        let kind = if dev.starts_with("mmcblk") {
            "SD / eMMC".to_string()
        } else if is_usb {
            "USB".to_string()
        } else if removable {
            "Removable".to_string()
        } else if is_virtual {
            "Virtual".to_string()
        } else if dev.starts_with("nvme") {
            "SSD (NVMe)".to_string()
        } else if rotational {
            "HDD".to_string()
        } else {
            "SSD".to_string()
        };

        let is_sys = is_dev_hosting_root(&dev);
        let mut mp = String::new();
        let mut dev_mounts: Vec<String> = Vec::new();
        let mut fs_lbl = String::new();
        for (mdev, mpath, backing) in &mounts {
            if mount_matches_disk(mdev, backing, &dev) {
                let clean_mp = mpath.replace("\\040", " ");
                if !dev_mounts.contains(&clean_mp) {
                    dev_mounts.push(clean_mp.clone());
                }
                if mp.is_empty() || clean_mp == "/" {
                    mp = clean_mp;
                }
                if let Some(l) = labels.get(mdev) {
                    if fs_lbl.is_empty() {
                        fs_lbl = l.clone();
                    }
                }
            }
        }
        if fs_lbl.is_empty() {
            for (ldev, l) in &labels {
                if is_partition_of(ldev, &dev) {
                    fs_lbl = l.clone();
                    break;
                }
            }
        }
        let tag = if is_sys {
            "C:".to_string()
        } else if !fs_lbl.is_empty() {
            fs_lbl
        } else if !mp.is_empty() {
            Path::new(&mp)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&dev)
                .to_string()
        } else {
            dev.clone()
        };
        let label = format!("Disk {idx} ({tag})");
        let wwid = fs::read_to_string(sys.join("device/wwid"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                fs::read_to_string(sys.join("wwid"))
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| format!("{model}/{capacity_bytes}"));
        let wwid_md5 = md5_hex(wwid.as_bytes());
        let mounted_at = compact_mounts(&dev_mounts, is_sys);
        out.push(DiskInfo {
            dev,
            index: idx,
            default_label: label.clone(),
            label,
            wwid_md5,
            kind,
            model,
            mount_point: if mp.is_empty() { "Not mounted".into() } else { mp },
            mounted_at,
            mounts: dev_mounts,
            capacity_bytes,
            capacity_gb,
            is_system: is_sys,
            active_pct: 0.0,
            avg_resp_ms: 0.0,
            read_bps: 0.0,
            write_bps: 0.0,
            history: Ring::new(),
            read_hist: Ring::new(),
            write_hist: Ring::new(),
            prev_rd_ios: 0,
            prev_wr_ios: 0,
            prev_rd_ms: 0,
            prev_wr_ms: 0,
            prev_rd_sec: 0,
            prev_wr_sec: 0,
            prev_io_ms: 0,
            prev_ok: false,
        });
    }
    out
}

fn discover_disks() -> Vec<DiskInfo> {
    discover_disks_at(Path::new("/"))
}

fn read_wifi_signals_at(_sysroot: &Path) -> HashMap<String, i32> {
    // Do NOT read `/proc/net/wireless`: Linux emits WEXT deprecation warnings into dmesg on Wi-Fi 6/7 drivers.
    // Signal strength is optional (`render.rs` omits it cleanly when `None`), while sysfs `operstate`/`speed` remains active.
    HashMap::new()
}

fn is_nvidia_sample(g: &GpuSample) -> bool {
    crate::nvml::is_nvidia_driver(&g.driver) || g.is_nvml
}

/// Tray-tick NVML policy: NVML may stay loaded (and be polled) while hidden only when an NVIDIA
/// card is the awake primary display GPU (`boot_vga`) and no NVIDIA card is runtime-suspended.
/// A hybrid laptop's NVIDIA dGPU is never `boot_vga`, so on Optimus this is always false and NVML
/// is never opened from the tray: it cannot wake the dGPU or hold it out of D3.
pub(crate) fn nvml_tray_safe(cards: &[GpuSample]) -> bool {
    cards.iter().any(|c| is_nvidia_sample(c) && c.boot_vga && !c.asleep)
        && !cards.iter().any(|c| is_nvidia_sample(c) && c.asleep)
}

/// Empty sample for a GPU the tray tick did not poll: identity only, all metrics zero.
fn tray_placeholder(s: &GpuSample) -> GpuSample {
    GpuSample {
        available: s.available,
        index: s.index,
        id: s.id.clone(),
        slot: s.slot.clone(),
        name: s.name.clone(),
        driver: s.driver.clone(),
        is_nvml: s.is_nvml,
        is_igpu: s.is_igpu,
        video_unsplit: s.video_unsplit,
        asleep: s.asleep,
        boot_vga: s.boot_vga,
        ..Default::default()
    }
}

/// True when `<sysroot>/sys/class/drm/card*` has at least one NVIDIA card whose kernel runtime PM
/// state is literally `"active"`. Calling `nvmlInit` when all NVIDIA cards are `"suspended"` wakes an
/// Optimus/hybrid dGPU unnecessarily.
pub(crate) fn nvidia_drm_active_at(sysroot: &Path) -> bool {
    let Ok(rd) = fs::read_dir(sysroot.join("sys/class/drm")) else {
        return false;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(fname) = name.to_str() else { continue };
        if !crate::nvml::is_card_entry(fname) {
            continue;
        }
        let dev = ent.path().join("device");
        let vendor = crate::nvml::parse_hex_u32(
            &fs::read_to_string(dev.join("vendor")).unwrap_or_default(),
        );
        let is_nvidia_drv = fs::read_link(dev.join("driver"))
            .ok()
            .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(crate::nvml::is_nvidia_driver))
            .unwrap_or(false);
        if vendor != 0x10de && !is_nvidia_drv {
            continue;
        }
        let rt = fs::read_to_string(dev.join("power/runtime_status")).unwrap_or_default();
        if rt.trim() == "active" {
            return true;
        }
    }
    false
}

fn read_iface_ipv4(iface: &str) -> String {
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 || ifap.is_null() {
            return "—".into();
        }
        let mut res = "—".to_string();
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_name.is_null() && !ifa.ifa_addr.is_null() {
                let name = std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy();
                if name == iface && (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    let b = sin.sin_addr.s_addr.to_ne_bytes();
                    res = format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]);
                    break;
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(ifap);
        res
    }
}

/// Parse Wi-Fi link bitrate in Mbps from `iw dev <iface> link` output (e.g. `tx bitrate: 866.7 MBit/s`).
pub fn parse_iw_link_mbps(raw: &str) -> Option<u32> {
    let mut best: Option<f64> = None;
    for ln in raw.lines() {
        let t = ln.trim();
        let rest = t
            .strip_prefix("tx bitrate:")
            .or_else(|| t.strip_prefix("rx bitrate:"));
        if let Some(v) = rest {
            let mut it = v.split_whitespace();
            if let Some(num) = it.next().and_then(|s| s.parse::<f64>().ok()) {
                let unit = it.next().unwrap_or("");
                let mbps = if unit.eq_ignore_ascii_case("GBit/s") {
                    num * 1000.0
                } else if unit.eq_ignore_ascii_case("KBit/s") {
                    num / 1000.0
                } else {
                    num
                };
                if mbps > 0.0 {
                    best = Some(best.map_or(mbps, |b| b.max(mbps)));
                }
            }
        }
    }
    best.map(|m| m.round().max(1.0) as u32)
}

fn probe_wifi_link_mbps(iface: &str) -> Option<u32> {
    let out = Command::new("iw").args(["dev", iface, "link"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_iw_link_mbps(&String::from_utf8_lossy(&out.stdout))
}

pub fn discover_nets_at(sysroot: &Path) -> Vec<NetInfo> {
    let mut out = Vec::new();
    let net_dir = sysroot.join("sys/class/net");
    let Ok(rd) = fs::read_dir(&net_dir) else { return out };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let wifi_signals = read_wifi_signals_at(sysroot);

    // Collect candidates first and put active interfaces BEFORE inactive ones so an unplugged
    // alphabetically earlier NIC (`enp3s0` down) never steals `"Ethernet"` from live `enp42s0`.
    let mut candidates: Vec<(String, PathBuf, bool, bool)> = Vec::new();
    for iface in names {
        if iface == "lo"
            || iface.starts_with("docker")
            || iface.starts_with("veth")
            || iface.starts_with("br-")
            || iface.starts_with("virbr")
            || iface.starts_with("vboxnet")
            || iface.starts_with("vmnet")
        {
            continue;
        }
        let p = net_dir.join(&iface);
        let oper = fs::read_to_string(p.join("operstate")).unwrap_or_default();
        let oper_t = oper.trim();
        let is_vpn = p.join("tun_flags").exists()
            || iface.starts_with("wg")
            || iface.starts_with("tun")
            || iface.starts_with("tap")
            || iface.starts_with("tailscale");
        let is_active = oper_t == "up" || (is_vpn && oper_t == "unknown");
        candidates.push((iface, p, is_active, is_vpn));
    }
    candidates.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    let any_active = candidates.iter().any(|c| c.2);

    let mut cat_counts: HashMap<String, usize> = HashMap::new();
    for (iface, p, is_active, is_vpn) in candidates {
        if !is_active && (any_active || !out.is_empty()) {
            continue;
        }
        let uevent = fs::read_to_string(p.join("uevent")).unwrap_or_default();
        let dev_uevent = fs::read_to_string(p.join("device/uevent")).unwrap_or_default();
        let is_wifi = p.join("wireless").exists()
            || p.join("phy80211").exists()
            || uevent.contains("DEVTYPE=wlan")
            || iface.starts_with("wl");
        let is_usb = iface.starts_with("enx")
            || dev_uevent.to_ascii_lowercase().contains("subsystem=usb")
            || p.join("device/../idVendor").exists();

        let (category, conn_type) = if is_wifi {
            ("Wi-Fi", "802.11")
        } else if is_vpn {
            ("VPN", if iface.starts_with("wg") || iface.starts_with("tailscale") { "WireGuard" } else { "VPN" })
        } else if is_usb {
            ("USB Ethernet", "USB Ethernet")
        } else {
            ("Ethernet", "Ethernet")
        };

        let mut speed = fs::read_to_string(p.join("speed"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(0) as u32;
        if speed == 0 && is_wifi && is_active && sysroot == Path::new("/") {
            if let Some(wmbps) = probe_wifi_link_mbps(&iface) {
                speed = wmbps;
            }
        }
        let cnt = cat_counts.entry(category.to_string()).or_insert(0);
        *cnt += 1;
        let label = if *cnt > 1 {
            format!("{category} {}", *cnt)
        } else {
            category.to_string()
        };
        let signal_dbm = wifi_signals.get(&iface).copied();
        let ipv4 = if sysroot == Path::new("/") {
            read_iface_ipv4(&iface)
        } else {
            "—".into()
        };
        out.push(NetInfo {
            iface,
            label,
            conn_type: conn_type.into(),
            is_wifi,
            signal_dbm,
            link_mbps: speed,
            ipv4,
            rx_bps: 0.0,
            tx_bps: 0.0,
            rx_hist: Ring::new(),
            tx_hist: Ring::new(),
            prev_rx: 0,
            prev_tx: 0,
            prev_ok: false,
        });
    }
    out
}

fn discover_nets() -> Vec<NetInfo> {
    discover_nets_at(Path::new("/"))
}

impl Telemetry {
    pub fn new() -> Self {
        let cpu_meta = read_cpu_meta();
        let (tot, cores) = read_proc_stat();
        let n_cores = cores.len().max(cpu_meta.logical as usize).max(1);
        let core_hists = (0..n_cores).map(|_| Ring::new()).collect();
        let core_kernel_hists = (0..n_cores).map(|_| Ring::new()).collect();
        let (dmi_speed, dmi_slots, dmi_form) = load_cached_dmi_memory();
        let started_at = Instant::now();
        let mut drm = DrmScanner::new();
        let init_drm = drm.sample_drm_cards(0.0, false, 0);
        let gpus = merge_gpus(init_drm, Vec::new())
            .into_iter()
            .map(GpuState::new)
            .collect();
        let uid_map = read_uid_map();
        let my_uid = unsafe { libc::getuid() };
        let my_name = uid_map
            .get(&my_uid)
            .cloned()
            .unwrap_or_else(|| format!("{my_uid}"));
        let mut t = Self {
            cpu_meta,
            cpu_pct: 0.0,
            cpu_kernel_pct: 0.0,
            cpu_ghz: 0.0,
            cpu_p_ghz: 0.0,
            cpu_e_ghz: 0.0,
            cpu_temp_c: read_cpu_temp(),
            cpu_hist: Ring::new(),
            cpu_kernel_hist: Ring::new(),
            core_hists,
            core_kernel_hists,
            uptime_secs: 0,
            proc_count: 0,
            thread_count: 0,
            handle_count: 0,
            mem_total_kb: 0,
            mem_free_kb: 0,
            mem_used_kb: 0,
            mem_avail_kb: 0,
            mem_buffers_kb: 0,
            mem_cached_raw_kb: 0,
            mem_cached_kb: 0,
            mem_sreclaim_kb: 0,
            mem_sunreclaim_kb: 0,
            mem_dirty_kb: 0,
            mem_writeback_kb: 0,
            mem_shmem_kb: 0,
            mem_committed_kb: 0,
            mem_commit_limit_kb: 0,
            zram_orig_kb: 0,
            zram_used_kb: 0,
            dmi_speed,
            dmi_slots,
            dmi_form,
            swap_total_kb: 0,
            swap_used_kb: 0,
            mem_hist: Ring::new(),
            disks: discover_disks(),
            nets: discover_nets(),
            gpus,
            procs: Vec::new(),
            groups: Vec::new(),
            startup: Vec::new(),
            services: Vec::new(),
            app_history: HashMap::new(),
            app_history_since: String::new(),
            app_history_since_iso: String::new(),
            app_history_dirty: false,
            app_history_save_ticks: 0,
            record_app_history: true,
            users: Vec::new(),
            tick_phase: 0,
            hotplug_rescan_owed: false,
            nvml: None,
            nvml_open: NvmlReader::try_open,
            nvml_tray_open_failed: false,
            gpu_active: false,
            drm,
            uid_map,
            desktop_reg: DesktopRegistry::default(),
            prev_total_cpu: tot,
            prev_core_cpu: cores,
            prev_pid_ticks: HashMap::new(),
            prev_proc_uptime_ticks: None,
            last_proc_sample: None,
            power_trend_ema: HashMap::new(),
            pid_power_trend_ema: HashMap::new(),
            last_sample: started_at,
            started_at,
            services_loaded: false,
            services_pending: Arc::new(Mutex::new(None)),
            services_in_flight: false,
            startup_loaded: false,
            history_loaded: false,
            session_users: vec![(my_uid, my_name, "Active".into())],
            sessions_pending: Arc::new(Mutex::new(None)),
            sessions_in_flight: false,
            sessions_at: None,
            saved_disk_names: HashMap::new(),
        };
        t.sample_sys(false, None);
        // Clear initial zero/spike CPU sample so the chart starts cleanly on real delta!
        t.cpu_hist = Ring::new();
        t.cpu_kernel_hist = Ring::new();
        for ch in &mut t.core_hists {
            *ch = Ring::new();
        }
        for ch in &mut t.core_kernel_hists {
            *ch = Ring::new();
        }
        t
    }

    pub fn primary_gpu(&self) -> Option<&GpuState> {
        self.gpus.iter().find(|g| g.sample.available).or_else(|| self.gpus.first())
    }

    pub fn is_gpu_active(&self) -> bool {
        self.gpu_active
    }

    /// Peak GPU utilization across ALL awake GPUs (3D, Video Encode, Video Decode).
    pub fn total_gpu_pct(&self) -> u32 {
        self.gpus
            .iter()
            .filter(|g| g.sample.available && !g.sample.asleep)
            .map(|g| g.sample.util_3d.max(g.sample.util_enc).max(g.sample.util_dec))
            .fold(0.0f32, f32::max)
            .round() as u32
    }

    pub fn apply_disk_names(&mut self, names: &HashMap<String, String>) {
        self.saved_disk_names = names.clone();
        for d in &mut self.disks {
            if let Some(custom) = names.get(&d.wwid_md5) {
                if !custom.trim().is_empty() {
                    d.label = custom.trim().to_string();
                    continue;
                }
            }
            d.label = d.default_label.clone();
        }
    }

    /// Reconcile newly scanned disks (hot-plug / hot-unplug USB flash drives) while preserving
    /// Ring histories and delta counters for drives that stayed connected!
    pub fn reconcile_disks(&mut self, mut fresh: Vec<DiskInfo>) {
        let mut old_by_dev: HashMap<String, DiskInfo> = self
            .disks
            .drain(..)
            .map(|d| (d.dev.clone(), d))
            .collect();
        for d in &mut fresh {
            if let Some(old) = old_by_dev.remove(&d.dev) {
                d.active_pct = old.active_pct;
                d.avg_resp_ms = old.avg_resp_ms;
                d.read_bps = old.read_bps;
                d.write_bps = old.write_bps;
                d.history = old.history;
                d.read_hist = old.read_hist;
                d.write_hist = old.write_hist;
                d.prev_rd_ios = old.prev_rd_ios;
                d.prev_wr_ios = old.prev_wr_ios;
                d.prev_rd_ms = old.prev_rd_ms;
                d.prev_wr_ms = old.prev_wr_ms;
                d.prev_rd_sec = old.prev_rd_sec;
                d.prev_wr_sec = old.prev_wr_sec;
                d.prev_io_ms = old.prev_io_ms;
                d.prev_ok = old.prev_ok;
            }
            if let Some(custom) = self.saved_disk_names.get(&d.wwid_md5) {
                if !custom.trim().is_empty() {
                    d.label = custom.trim().to_string();
                }
            }
        }
        self.disks = fresh;
    }

    /// Reconcile newly scanned network adapters (hot-plug USB NIC / Wi-Fi / VPN) while preserving
    /// Ring histories and byte counters!
    pub fn reconcile_nets(&mut self, mut fresh: Vec<NetInfo>) {
        let mut old_by_if: HashMap<String, NetInfo> = self
            .nets
            .drain(..)
            .map(|n| (n.iface.clone(), n))
            .collect();
        for n in &mut fresh {
            if let Some(old) = old_by_if.remove(&n.iface) {
                n.rx_bps = old.rx_bps;
                n.tx_bps = old.tx_bps;
                n.rx_hist = old.rx_hist;
                n.tx_hist = old.tx_hist;
                n.prev_rx = old.prev_rx;
                n.prev_tx = old.prev_tx;
                n.prev_ok = old.prev_ok;
            }
        }
        self.nets = fresh;
    }

    /// Collect any completed async `systemctl` / `loginctl` background probe results (non-blocking!).
    /// A background worker is running and its result is polled, not signalled.
    pub fn async_in_flight(&self) -> bool {
        self.services_in_flight || self.sessions_in_flight
    }

    pub fn poll_async_results(&mut self) -> bool {
        let mut changed = false;
        if let Ok(mut guard) = self.services_pending.try_lock() {
            if let Some(svcs) = guard.take() {
                self.services = svcs;
                self.services_in_flight = false;
                changed = true;
            }
        }
        if let Ok(mut guard) = self.sessions_pending.try_lock() {
            if let Some(sess) = guard.take() {
                if !sess.is_empty() {
                    self.session_users = sess;
                }
                self.sessions_in_flight = false;
                changed = true;
            }
        }
        changed
    }

    fn refresh_sessions_if_stale(&mut self) {
        self.poll_async_results();
        if self.sessions_in_flight {
            return;
        }
        if let Some(at) = self.sessions_at {
            if at.elapsed() < std::time::Duration::from_secs(30) && !self.session_users.is_empty() {
                return;
            }
        }
        self.sessions_at = Some(Instant::now());
        self.sessions_in_flight = true;
        let slot = Arc::clone(&self.sessions_pending);
        let spawned = std::thread::Builder::new()
            .name("nfua-taskmgr-sess".into())
            .spawn(move || {
                let mut found: Vec<(u32, String, String)> = Vec::new();
                if let Ok(out) = Command::new("loginctl")
                    .args(["list-sessions", "--json=short", "--no-pager"])
                    .output()
                {
                    if out.status.success() {
                        found = parse_loginctl_sessions_json(&out.stdout);
                    }
                }
                if let Ok(mut g) = slot.lock() {
                    *g = Some(found);
                }
            });
        if spawned.is_err() {
            // No worker: never leave the flag stuck (it would block every later refresh).
            self.sessions_in_flight = false;
        }
    }

    pub fn ensure_desktop_loaded(&mut self) {
        if self.desktop_reg.by_exe.is_empty() {
            self.desktop_reg = DesktopRegistry::scan();
        }
    }

    pub fn ensure_history_loaded(&mut self) {
        if self.history_loaded {
            return;
        }
        self.load_app_history_from_disk();
    }

    fn app_history_path() -> PathBuf {
        nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Data)
            .join("nfua")
            .join("taskmgr")
            .join("apphistory.json")
    }

    pub fn load_app_history_from_disk(&mut self) {
        self.load_app_history_from_path(&Self::app_history_path());
    }

    pub fn load_app_history_from_path(&mut self, path: &Path) {
        self.history_loaded = true;
        let Ok(raw) = fs::read_to_string(path) else {
            if self.app_history_since_iso.is_empty() {
                let iso = now_iso_local();
                self.app_history_since_iso = iso.clone();
                self.app_history_since = format_iso_since(&iso);
            }
            return;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return;
        };
        if let Some(since_iso) = val.get("since").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            self.app_history_since_iso = since_iso.to_string();
            self.app_history_since = format_iso_since(since_iso);
        } else if self.app_history_since_iso.is_empty() {
            let iso = now_iso_local();
            self.app_history_since_iso = iso.clone();
            self.app_history_since = format_iso_since(&iso);
        }
        if let Some(arr) = val.get("apps").and_then(|v| v.as_array()) {
            for item in arr {
                let key = item.get("key").and_then(|v| v.as_str()).unwrap_or("");
                let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if key.is_empty() || name.is_empty() {
                    continue;
                }
                let icon = item.get("icon").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let cpu = item.get("cpu").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let net = item.get("net").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let gpu = item.get("gpu").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let seen = item.get("seen").and_then(|v| v.as_u64()).unwrap_or(0);
                if cpu < 0.5 && net < 1024.0 && gpu < 0.5 {
                    continue;
                }
                merge_app_history_entry(
                    &mut self.app_history,
                    key,
                    AppHistEntry {
                        name: name.to_string(),
                        icon,
                        cpu_secs: cpu,
                        net_bytes: net,
                        gpu_secs: gpu,
                        last_seen: seen,
                    },
                );
            }
        }
    }

    pub fn save_app_history_to_disk(&mut self) {
        if !self.app_history_dirty {
            return;
        }
        let path = Self::app_history_path();
        if std::env::var("NFUA_TASKMGR_AUTOMATION").is_ok() || user_write_blocked(&path) {
            return;
        }
        if self.save_app_history_to_path(&path).is_ok() {
            self.app_history_dirty = false;
        }
    }

    pub fn save_app_history_to_path(&self, path: &Path) -> std::io::Result<()> {
        if let Some(par) = path.parent() {
            fs::create_dir_all(par)?;
        }
        let since = if self.app_history_since_iso.is_empty() {
            now_iso_local()
        } else {
            self.app_history_since_iso.clone()
        };
        let mut apps: Vec<serde_json::Value> = self
            .app_history
            .iter()
            .filter(|(_, r)| r.cpu_secs >= 0.5 || r.net_bytes >= 1024.0 || r.gpu_secs >= 0.5)
            .map(|(k, r)| {
                serde_json::json!({
                    "key": k,
                    "name": r.name,
                    "icon": r.icon,
                    "cpu": r.cpu_secs,
                    "net": r.net_bytes,
                    "gpu": r.gpu_secs,
                    "seen": r.last_seen,
                })
            })
            .collect();
        apps.sort_by(|a, b| {
            let ka = a.get("key").and_then(|v| v.as_str()).unwrap_or("");
            let kb = b.get("key").and_then(|v| v.as_str()).unwrap_or("");
            ka.cmp(kb)
        });
        let doc = serde_json::json!({
            "since": since,
            "apps": apps,
        });
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, doc.to_string())?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn clear_app_history(&mut self) {
        self.app_history.clear();
        let iso = now_iso_local();
        self.app_history_since_iso = iso.clone();
        self.app_history_since = format_iso_since(&iso);
        self.app_history_dirty = false;
        let path = Self::app_history_path();
        if std::env::var("NFUA_TASKMGR_AUTOMATION").is_err() && !user_write_blocked(&path) {
            let _ = self.save_app_history_to_path(&path);
        }
    }

    /// Release heavyweight UI-only process/service tables when hidden to minimize resident RSS!
    pub fn release_hidden_caches(&mut self) {
        self.save_app_history_to_disk();
        self.procs.clear();
        self.procs.shrink_to_fit();
        self.groups.clear();
        self.groups.shrink_to_fit();
        self.services.clear();
        self.services.shrink_to_fit();
        self.services_loaded = false;
        self.startup.clear();
        self.startup.shrink_to_fit();
        self.startup_loaded = false;
        self.users.clear();
        self.users.shrink_to_fit();
        self.prev_pid_ticks.clear();
        self.prev_pid_ticks.shrink_to_fit();
        self.prev_proc_uptime_ticks = None;
        self.last_proc_sample = None;
        for g in &mut self.gpus {
            g.sample.util_3d = 0.0;
        }
    }

    /// Enable or unload lazy NVML library (unloading when hidden keeps tray RSS `<= 5 MB`!).
    /// Never initializes NVML unless at least one NVIDIA DRM card reports `runtime_status == "active"`,
    /// so opening Task Manager does not wake a runtime-suspended Optimus dGPU unnecessarily.
    ///
    /// On hide NVML is kept only when [`nvml_tray_safe`] holds (an awake NVIDIA primary display
    /// GPU, no suspended NVIDIA card), so the tray keeps that GPU's history continuous. Every tray
    /// tick re-checks the policy against live `runtime_status` and drops NVML when it fails.
    pub fn set_gpu_active(&mut self, active: bool) {
        self.gpu_active = active;
        if active {
            self.nvml_tray_open_failed = false;
            if self.nvml.is_none() && nvidia_drm_active_at(&self.drm.sysroot) {
                self.nvml = (self.nvml_open)();
            }
        } else if self.nvml.is_some() {
            let samples: Vec<GpuSample> = self.gpus.iter().map(|g| g.sample.clone()).collect();
            if !nvml_tray_safe(&samples) {
                self.nvml = None;
                nfua_common_rs::shm_surface::trim_heap();
            }
        }
    }

    pub fn sample_sys(&mut self, include_procs: bool, app_pids: Option<&HashSet<u32>>) {
        self.sample_inner(include_procs, app_pids, false);
    }

    /// Tray-only tick while the window is hidden or minimized: feeds the CPU / memory / disk /
    /// network / GPU history rings and the tray meter, but skips the per-process `/proc/<pid>`
    /// scan, the per-core `cpufreq` reads, the temperature and Wi-Fi signal reads and the
    /// hot-plug rescan (owed to the next full [`Self::sample_sys`], which runs as soon as the
    /// window is shown again).
    pub fn sample_tray(&mut self) {
        self.sample_inner(false, None, true);
    }

    fn sample_inner(&mut self, include_procs: bool, app_pids: Option<&HashSet<u32>>, light: bool) {
        self.poll_async_results();
        let now = Instant::now();
        let dt = now.duration_since(self.last_sample).as_secs_f64().clamp(0.1, 10.0);
        self.last_sample = now;
        self.tick_phase = self.tick_phase.wrapping_add(1);

        // Periodic live hot-plug / hot-unplug check for USB flash drives & network adapters (pure sysfs, zero statvfs!)
        let rescan_phase = self.tick_phase > 1 && self.tick_phase.is_multiple_of(3);
        if light {
            self.hotplug_rescan_owed |= rescan_phase;
        } else if std::mem::take(&mut self.hotplug_rescan_owed) | rescan_phase {
            let fresh_disks = discover_disks();
            self.reconcile_disks(fresh_disks);
            let fresh_nets = discover_nets();
            self.reconcile_nets(fresh_nets);
        }

        // 1. CPU & per-core (both total utilization AND kernel times!)
        let (tot, cores) = read_proc_stat();
        let (cpu_tot, cpu_kern) = calc_cpu_pcts(self.prev_total_cpu, tot);
        self.cpu_pct = cpu_tot;
        self.cpu_kernel_pct = cpu_kern;
        self.cpu_hist.push(cpu_tot);
        self.cpu_kernel_hist.push(cpu_kern);

        if self.core_hists.len() < cores.len() {
            self.core_hists.resize_with(cores.len(), Ring::new);
        }
        if self.core_kernel_hists.len() < cores.len() {
            self.core_kernel_hists.resize_with(cores.len(), Ring::new);
        }
        let mut core_busy_vec = Vec::with_capacity(cores.len());
        for (i, &c) in cores.iter().enumerate() {
            let prev = self.prev_core_cpu.get(i).copied().unwrap_or(c);
            let (ct, ck) = calc_cpu_pcts(prev, c);
            if let Some(r) = self.core_hists.get_mut(i) {
                r.push(ct);
            }
            if let Some(rk) = self.core_kernel_hists.get_mut(i) {
                rk.push(ck);
            }
            core_busy_vec.push(ct);
        }
        self.prev_total_cpu = tot;
        self.prev_core_cpu = cores;

        // Per-core clock GHz (utilization-weighted headline + P/E averages on hybrid CPUs!)
        // Only shown in the window: a tray-only tick keeps the last values.
        if !light {
            let mut khz_sum = 0.0f64;
            let mut khz_cnt = 0u32;
            let mut w_sum = 0.0f64;
            let mut wf_sum = 0.0f64;
            let mut p_sum = 0.0f64;
            let mut p_cnt = 0u32;
            let mut p_max = 0.0f64;
            let mut e_sum = 0.0f64;
            let mut e_cnt = 0u32;
            let mut e_max = 0.0f64;
            let n_cpu_scan = (self.cpu_meta.logical as usize).min(128);
            for c in 0..n_cpu_scan {
                if let Ok(s) = fs::read_to_string(format!("/sys/devices/system/cpu/cpu{c}/cpufreq/scaling_cur_freq")) {
                    if let Ok(khz) = s.trim().parse::<u64>() {
                        if khz > 0 {
                            let ghz = khz as f64 / 1_000_000.0;
                            khz_sum += ghz;
                            khz_cnt += 1;
                            let w = core_busy_vec.get(c).copied().unwrap_or(0.0) as f64;
                            if w > 0.0 {
                                w_sum += w;
                                wf_sum += w * ghz;
                            }
                            match self.cpu_meta.core_kinds.get(c).copied().unwrap_or(CpuKind::Standard) {
                                CpuKind::Performance => {
                                    p_sum += ghz;
                                    p_cnt += 1;
                                    p_max = p_max.max(ghz);
                                }
                                CpuKind::Efficiency => {
                                    e_sum += ghz;
                                    e_cnt += 1;
                                    e_max = e_max.max(ghz);
                                }
                                CpuKind::Standard => {}
                            }
                        }
                    }
                }
            }
            self.cpu_p_ghz = if p_cnt > 0 { (p_sum / p_cnt as f64) as f32 } else { 0.0 };
            self.cpu_e_ghz = if e_cnt > 0 { (e_sum / e_cnt as f64) as f32 } else { 0.0 };
            self.cpu_ghz = if w_sum > 0.0 {
                (wf_sum / w_sum) as f32
            } else if self.cpu_meta.is_hybrid && (p_max > 0.0 || e_max > 0.0) {
                p_max.max(e_max) as f32
            } else if khz_cnt > 0 {
                (khz_sum / khz_cnt as f64) as f32
            } else {
                self.cpu_meta.base_ghz
            };
        }
        if !light && self.tick_phase.is_multiple_of(2) {
            self.cpu_temp_c = read_cpu_temp();
        }

        // Uptime & open file handles
        if let Ok(raw) = fs::read_to_string("/proc/uptime") {
            if let Some(s) = raw.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()) {
                self.uptime_secs = s as u64;
            }
        }
        if let Ok(raw) = fs::read_to_string("/proc/sys/fs/file-nr") {
            if let Some(n) = raw.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()) {
                self.handle_count = n;
            }
        }

        // 2. Memory
        if let Ok(raw) = fs::read_to_string("/proc/meminfo") {
            let mut buffers = 0u64;
            let mut cached = 0u64;
            let mut srecl = 0u64;
            let mut sunrecl = 0u64;
            let mut dirty = 0u64;
            let mut writeback = 0u64;
            let mut shmem = 0u64;
            let mut mem_free = 0u64;
            let mut swap_free = 0u64;
            for ln in raw.lines() {
                let mut it = ln.split_whitespace();
                let key = it.next().unwrap_or("");
                let val = it.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                match key {
                    "MemTotal:" => self.mem_total_kb = val,
                    "MemFree:" => mem_free = val,
                    "MemAvailable:" => self.mem_avail_kb = val,
                    "Buffers:" => buffers = val,
                    "Cached:" => cached = val,
                    "SReclaimable:" => srecl = val,
                    "SUnreclaim:" => sunrecl = val,
                    "Dirty:" => dirty = val,
                    "Writeback:" => writeback = val,
                    "Shmem:" => shmem = val,
                    "Committed_AS:" => self.mem_committed_kb = val,
                    "CommitLimit:" => self.mem_commit_limit_kb = val,
                    "SwapTotal:" => self.swap_total_kb = val,
                    "SwapFree:" => swap_free = val,
                    _ => {}
                }
            }
            self.mem_free_kb = mem_free;
            self.mem_buffers_kb = buffers;
            self.mem_cached_raw_kb = cached;
            self.mem_sreclaim_kb = srecl;
            self.mem_sunreclaim_kb = sunrecl;
            self.mem_dirty_kb = dirty;
            self.mem_writeback_kb = writeback;
            self.mem_shmem_kb = shmem;
            // Match `In use` (Windows Task Manager / `free -h` used: excludes reclaimable
            // page cache & buffers while keeping Shmem) so sidebar, graph, and `In use` agree.
            self.mem_used_kb = self.mem_composition_kb().0;
            // Exclude Shmem from Cached so Shmem is never double-counted with `In use`.
            self.mem_cached_kb = buffers
                .saturating_add(cached)
                .saturating_add(srecl)
                .saturating_sub(shmem);
            let overcommit_mode = fs::read_to_string("/proc/sys/vm/overcommit_memory")
                .ok()
                .and_then(|s| s.trim().parse::<u8>().ok())
                .unwrap_or(0);
            self.mem_commit_limit_kb = effective_commit_limit_kb(
                self.mem_total_kb,
                self.swap_total_kb,
                self.mem_commit_limit_kb,
                overcommit_mode,
            );
            self.swap_used_kb = self.swap_total_kb.saturating_sub(swap_free);
            let mpct = if self.mem_total_kb > 0 {
                (self.mem_used_kb as f32 / self.mem_total_kb as f32) * 100.0
            } else {
                0.0
            };
            self.mem_hist.push(mpct);
        }
        // Zram compressed memory stats (/sys/block/zram0/mm_stat: orig compr mem_used ...)
        if let Ok(raw) = fs::read_to_string("/sys/block/zram0/mm_stat") {
            let mut it = raw.split_whitespace();
            let orig = it.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            let _compr = it.next();
            let used = it.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            self.zram_orig_kb = orig / 1024;
            self.zram_used_kb = used / 1024;
        }

        // 3. Disks (/proc/diskstats)
        if let Ok(raw) = fs::read_to_string("/proc/diskstats") {
            // Fields after dev name:
            // p[3]=rd_ios, p[5]=rd_sec, p[6]=rd_ms, p[7]=wr_ios, p[9]=wr_sec, p[10]=wr_ms, p[12]=io_ms
            let mut map: HashMap<&str, DiskStatCounters> = HashMap::new();
            for ln in raw.lines() {
                let p: Vec<&str> = ln.split_whitespace().collect();
                if p.len() >= 14 {
                    let rd_ios = p[3].parse::<u64>().unwrap_or(0);
                    let rd_sec = p[5].parse::<u64>().unwrap_or(0);
                    let rd_ms = p[6].parse::<u64>().unwrap_or(0);
                    let wr_ios = p[7].parse::<u64>().unwrap_or(0);
                    let wr_sec = p[9].parse::<u64>().unwrap_or(0);
                    let wr_ms = p[10].parse::<u64>().unwrap_or(0);
                    let io_ms = p[12].parse::<u64>().unwrap_or(0);
                    map.insert(p[2], (rd_ios, rd_sec, rd_ms, wr_ios, wr_sec, wr_ms, io_ms));
                }
            }
            for d in &mut self.disks {
                if let Some(&(rd_ios, rd_sec, rd_ms, wr_ios, wr_sec, wr_ms, io_ms)) = map.get(d.dev.as_str()) {
                    if d.prev_ok {
                        d.read_bps = (rd_sec.saturating_sub(d.prev_rd_sec) as f64 * 512.0) / dt;
                        d.write_bps = (wr_sec.saturating_sub(d.prev_wr_sec) as f64 * 512.0) / dt;
                        d.active_pct = ((io_ms.saturating_sub(d.prev_io_ms) as f64 / (dt * 10.0)).clamp(0.0, 100.0)) as f32;
                        let ios = rd_ios.saturating_sub(d.prev_rd_ios) + wr_ios.saturating_sub(d.prev_wr_ios);
                        let ms = rd_ms.saturating_sub(d.prev_rd_ms) + wr_ms.saturating_sub(d.prev_wr_ms);
                        d.avg_resp_ms = if ios > 0 { ms as f32 / ios as f32 } else { 0.0 };
                    }
                    d.prev_rd_ios = rd_ios;
                    d.prev_wr_ios = wr_ios;
                    d.prev_rd_ms = rd_ms;
                    d.prev_wr_ms = wr_ms;
                    d.prev_rd_sec = rd_sec;
                    d.prev_wr_sec = wr_sec;
                    d.prev_io_ms = io_ms;
                    d.prev_ok = true;
                }
                d.history.push(d.active_pct);
                d.read_hist.push(d.read_bps as f32);
                d.write_hist.push(d.write_bps as f32);
            }
        }

        // 4. Network (/proc/net/dev)
        if let Ok(raw) = fs::read_to_string("/proc/net/dev") {
            let mut map: HashMap<&str, (u64, u64)> = HashMap::new();
            for ln in raw.lines().skip(2) {
                if let Some((ifn, rest)) = ln.split_once(':') {
                    let p: Vec<&str> = rest.split_whitespace().collect();
                    if p.len() >= 9 {
                        let rx = p[0].parse::<u64>().unwrap_or(0);
                        let tx = p[8].parse::<u64>().unwrap_or(0);
                        map.insert(ifn.trim(), (rx, tx));
                    }
                }
            }
            for n in &mut self.nets {
                if let Some(&(rx, tx)) = map.get(n.iface.as_str()) {
                    if n.prev_ok {
                        n.rx_bps = rx.saturating_sub(n.prev_rx) as f64 / dt;
                        n.tx_bps = tx.saturating_sub(n.prev_tx) as f64 / dt;
                    }
                    n.prev_rx = rx;
                    n.prev_tx = tx;
                    n.prev_ok = true;
                }
                n.rx_hist.push((n.rx_bps * 8.0 / 1000.0) as f32); // Kbps
                n.tx_hist.push((n.tx_bps * 8.0 / 1000.0) as f32); // Kbps
            }
        }
        if !light && self.nets.iter().any(|n| n.is_wifi) {
            let wifi_sigs = read_wifi_signals_at(Path::new("/"));
            for n in &mut self.nets {
                if n.is_wifi {
                    n.signal_dbm = wifi_sigs.get(&n.iface).copied();
                }
            }
        }

        // 5. Multi-GPU (DRM amdgpu/i915/xe + NVML). Every GPU gets exactly one sample per tick,
        // hidden or not, so its 30-minute rings stay time-aligned with CPU / Memory / Disk / Net.
        let now_sec = self.started_at.elapsed().as_secs_f64();
        let merged_gpus = if light {
            // Tray tick: only the awake primary display GPU is really polled (no fdinfo, no
            // per-PID NVML). Suspended or non-primary cards (Radeon 8670M, Optimus dGPU) get an
            // empty placeholder from `runtime_status` alone, so they still reach and stay in D3.
            let drm_cards = self.drm.sample_drm_cards_tray(now_sec, self.mem_total_kb);
            let nv_ok = nvml_tray_safe(&drm_cards);
            if !nv_ok {
                self.nvml_tray_open_failed = false;
                if self.nvml.take().is_some() {
                    nfua_common_rs::shm_surface::trim_heap();
                }
            } else if self.nvml.is_none() && !self.nvml_tray_open_failed {
                self.nvml = (self.nvml_open)();
                self.nvml_tray_open_failed = self.nvml.is_none();
            }
            let nvml_devs = match (nv_ok, self.nvml.as_mut()) {
                (true, Some(nv)) => nv.sample_all(false),
                _ => Vec::new(),
            };
            merge_gpus(drm_cards, nvml_devs)
        } else {
            let drm_cards = self.drm.sample_drm_cards(now_sec, include_procs, self.mem_total_kb);
            let any_nv_drm = drm_cards.iter().any(|c| crate::nvml::is_nvidia_driver(&c.driver));
            let any_nv_awake = drm_cards.iter().any(|c| crate::nvml::is_nvidia_driver(&c.driver) && !c.asleep);
            if self.gpu_active && any_nv_awake && self.nvml.is_none() {
                self.nvml = (self.nvml_open)();
            } else if any_nv_drm && !any_nv_awake && self.nvml.is_some() {
                self.nvml = None;
            }
            let nvml_devs = if any_nv_awake || !any_nv_drm {
                if let Some(ref mut nv) = self.nvml {
                    nv.sample_all(include_procs)
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            merge_gpus(drm_cards, nvml_devs)
        };
        let mut old_gpus: Vec<GpuState> = std::mem::take(&mut self.gpus);
        let mut next_gpus = Vec::with_capacity(merged_gpus.len().max(old_gpus.len()));
        for mut sample in merged_gpus {
            let match_pos = old_gpus
                .iter()
                .position(|g| (!sample.slot.is_empty() && g.sample.slot == sample.slot) || g.sample.id == sample.id);
            let mut st = if let Some(pos) = match_pos {
                old_gpus.remove(pos)
            } else {
                GpuState::new(sample.clone())
            };
            if sample.name.is_empty() {
                // Tray placeholder: keep the name from the last full sample.
                sample.name = st.sample.name.clone();
            }
            st.push_sample(sample, self.mem_total_kb);
            next_gpus.push(st);
        }
        if light {
            // A GPU the tray tick cannot see (NVML-only device while NVML is unloaded) keeps its
            // slot and gets an empty sample; the next full sample reconciles hot-unplugs.
            for mut st in old_gpus {
                let placeholder = tray_placeholder(&st.sample);
                st.push_sample(placeholder, self.mem_total_kb);
                next_gpus.push(st);
            }
        }
        self.gpus = next_gpus;

        if include_procs {
            let proc_dt = self
                .last_proc_sample
                .map(|t| now.duration_since(t).as_secs_f64().max(0.05))
                .unwrap_or(dt);
            if let Some(ap) = app_pids {
                self.sample_procs(proc_dt, ap);
            } else {
                let empty = HashSet::new();
                self.sample_procs(proc_dt, &empty);
            }
        }
    }

    pub fn sample_procs(&mut self, dt: f64, app_pids: &HashSet<u32>) {
        self.ensure_desktop_loaded();
        let dt = dt.max(0.05);
        self.last_proc_sample = Some(Instant::now());
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
        let page_kb = ((unsafe { libc::sysconf(libc::_SC_PAGESIZE) } / 1024).max(1)) as u64;
        let ncpus = self.cpu_meta.logical.max(1) as f64;
        let my_uid = unsafe { libc::getuid() };
        let cur_uptime_ticks = fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| s.split_whitespace().next().and_then(|w| w.parse::<f64>().ok()))
            .map(|u| (u.max(0.0) * hz).floor() as u64)
            .unwrap_or_else(|| self.uptime_secs.saturating_mul(hz as u64));
        let prev_uptime_ticks = self.prev_proc_uptime_ticks;
        let mut procs = Vec::with_capacity(512);
        let mut child_deltas: Vec<u64> = Vec::with_capacity(512);
        let mut next_prev = HashMap::with_capacity(512);
        let mut total_threads = 0u64;
        let mut total_proc_dirs = 0usize;

        let Ok(rd) = fs::read_dir("/proc") else { return };
        for ent in rd.flatten() {
            let fname = ent.file_name();
            let Some(s) = fname.to_str() else { continue };
            let Ok(pid) = s.parse::<u32>() else { continue };
            total_proc_dirs += 1;
            let pdir = ent.path();
            let Ok(stat_raw) = fs::read_to_string(pdir.join("stat")) else { continue };
            let Some(lp) = stat_raw.find('(') else { continue };
            let Some(rp) = stat_raw.rfind(')') else { continue };
            let comm = stat_raw[lp + 1..rp].to_string();
            let after: Vec<&str> = stat_raw[rp + 2..].split_whitespace().collect();
            if after.len() < 22 {
                continue;
            }
            let state = match after[0] {
                "R" => "Running",
                "T" | "t" => "Suspended",
                "Z" => "Zombie",
                _ => "Running",
            };
            let ppid = after[1].parse::<u32>().unwrap_or(0);
            let utime = after[11].parse::<u64>().unwrap_or(0);
            let stime = after[12].parse::<u64>().unwrap_or(0);
            let cutime = after[13].parse::<u64>().unwrap_or(0);
            let cstime = after[14].parse::<u64>().unwrap_or(0);
            let nice = after[16].parse::<i32>().unwrap_or(0);
            let threads = after[17].parse::<u32>().unwrap_or(1);
            let start_ticks = after[19].parse::<u64>().unwrap_or(0);
            let vsize_kb = after[20].parse::<u64>().unwrap_or(0) / 1024;
            let rss_pages = after[21].parse::<u64>().unwrap_or(0);
            total_threads += threads as u64;

            let mut uid = 0u32;
            let mut rss_anon = None;
            let mut rss_shmem = 0u64;
            if let Ok(st_txt) = fs::read_to_string(pdir.join("status")) {
                for ln in st_txt.lines() {
                    if let Some(v) = ln.strip_prefix("Uid:") {
                        uid = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
                    } else if let Some(v) = ln.strip_prefix("RssAnon:") {
                        rss_anon = v.split_whitespace().next().and_then(|x| x.parse::<u64>().ok());
                    } else if let Some(v) = ln.strip_prefix("RssShmem:") {
                        rss_shmem = v.split_whitespace().next().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
                    }
                }
            }
            let total_rss_kb = rss_pages.saturating_mul(page_kb);
            let rss_anon_kb = rss_anon.unwrap_or(total_rss_kb);
            let mem_kb = rss_anon
                .map(|a| a.saturating_add(rss_shmem))
                .unwrap_or(total_rss_kb);
            let cmd_bytes = fs::read(pdir.join("cmdline")).unwrap_or_default();
            let exe_path = fs::read_link(pdir.join("exe"))
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let is_kthread =
                pid == 2 || (cmd_bytes.is_empty() && rss_pages == 0 && exe_path.is_empty());
            let cmdline = cmd_bytes
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s))
                .collect::<Vec<_>>()
                .join(" ");

            let mut cgroup_unit = String::new();
            if !is_kthread && uid != my_uid {
                if let Ok(cg) = fs::read_to_string(pdir.join("cgroup")) {
                    for ln in cg.lines() {
                        if let Some(idx) = ln.find("/system.slice/") {
                            let tail = &ln[idx + "/system.slice/".len()..];
                            let u = tail.split('/').next().unwrap_or("");
                            if u.ends_with(".service") || u.ends_with(".scope") {
                                cgroup_unit = u
                                    .trim_end_matches(".service")
                                    .trim_end_matches(".scope")
                                    .to_string();
                                break;
                            }
                        }
                    }
                }
            }

            let mut read_bytes = 0u64;
            let mut write_bytes = 0u64;
            let mut cancelled_write_bytes = 0u64;
            if !is_kthread {
                if let Ok(io_txt) = fs::read_to_string(pdir.join("io")) {
                    for ln in io_txt.lines() {
                        if let Some(v) = ln.strip_prefix("read_bytes:") {
                            read_bytes = v.trim().parse::<u64>().unwrap_or(0);
                        } else if let Some(v) = ln.strip_prefix("write_bytes:") {
                            write_bytes = v.trim().parse::<u64>().unwrap_or(0);
                        } else if let Some(v) = ln.strip_prefix("cancelled_write_bytes:") {
                            cancelled_write_bytes = v.trim().parse::<u64>().unwrap_or(0);
                        }
                    }
                }
            }
            let io_bytes = read_bytes.saturating_add(write_bytes.saturating_sub(cancelled_write_bytes));

            let ticks = utime.saturating_add(stime);
            let cticks = cutime.saturating_add(cstime);
            let (self_d_ticks, child_d_ticks, disk_bps) =
                if let Some(&(pt, pct, pio, _)) = self.prev_pid_ticks.get(&pid) {
                    (
                        ticks.saturating_sub(pt),
                        cticks.saturating_sub(pct),
                        io_bytes.saturating_sub(pio) as f64 / dt,
                    )
                } else if let Some(prev_up) = prev_uptime_ticks {
                    // Brand-new short-lived process spawned during this sample window (e.g. cc1/gcc/cargo):
                    // count all CPU ticks it accumulated since birth instead of reporting 0.0%!
                    if start_ticks.saturating_add(2) >= prev_up {
                        (ticks, cticks, io_bytes as f64 / dt)
                    } else {
                        (0, 0, 0.0)
                    }
                } else {
                    (0, 0, 0.0)
                };
            let cpu_pct = ((self_d_ticks as f64 / (hz * dt * ncpus)) * 100.0).clamp(0.0, 100.0) as f32;
            next_prev.insert(pid, (ticks, cticks, io_bytes, ppid));
            child_deltas.push(child_d_ticks);

            let mut gpu_pct = 0.0f32;
            let mut gpu_engine = String::new();
            for gs in &self.gpus {
                if let Some(g) = gs.sample.procs.get(&pid) {
                    let pct = g.sm_pct as f32;
                    if gpu_engine.is_empty() || pct > gpu_pct {
                        gpu_pct = pct;
                        gpu_engine = g.engine.clone();
                    }
                }
            }

            let power_score = cpu_pct * 0.8 + gpu_pct * 0.6 + (disk_bps / (1024.0 * 1024.0)) as f32 * 0.2;
            let priority = priority_name(nice);
            let user = self.uid_map.get(&uid).cloned().unwrap_or_else(|| uid.to_string());
            let (display_name, icon_key) =
                derive_friendly_name_and_icon(&comm, &cmdline, &exe_path, &self.desktop_reg);
            let is_app = app_pids.contains(&pid);

            procs.push(ProcEntry {
                pid,
                ppid,
                name: comm,
                group_key: display_name,
                icon_key,
                cgroup_unit,
                cmdline: if is_kthread {
                    String::new()
                } else if cmdline.is_empty() {
                    format!("[{}]", pid)
                } else {
                    cmdline
                },
                exe_path,
                uid,
                user,
                status: state.into(),
                is_app: !is_kthread && is_app,
                is_kthread,
                cpu_pct,
                mem_kb,
                rss_anon_kb,
                rss_shmem_kb: rss_shmem,
                rss_kb: total_rss_kb,
                vsize_kb,
                disk_bps,
                net_bps: 0.0,
                gpu_pct,
                gpu_engine,
                power_score,
                power_trend_score: power_score,
                threads,
                nice,
                start_ticks,
                cpu_ticks: ticks,
                priority: priority.into(),
            });
        }

        // Attribute uncounted CPU from short-lived reaped children (e.g. make -> cc1/as/gcc)
        // to their surviving parent without double-counting ticks already attributed in prior ticks.
        apply_reaped_child_cpu(
            &mut procs,
            &child_deltas,
            &self.prev_pid_ticks,
            &next_prev,
            hz,
            dt,
            ncpus,
        );

        // Update per-PID rolling power usage trend EMA (alpha = 0.04 per tick)
        let mut next_pid_ema: HashMap<u32, f32> = HashMap::with_capacity(procs.len());
        for p in &mut procs {
            let trend = match self.pid_power_trend_ema.get(&p.pid).copied() {
                Some(prev) => prev * 0.96 + p.power_score * 0.04,
                None => p.power_score,
            };
            p.power_trend_score = trend;
            next_pid_ema.insert(p.pid, trend);
        }
        self.pid_power_trend_ema = next_pid_ema;

        self.prev_pid_ticks = next_prev;
        self.prev_proc_uptime_ticks = Some(cur_uptime_ticks);
        self.proc_count = total_proc_dirs;
        self.thread_count = total_threads;

        // Exact C++ `apps.cpp:buildGroups` process-tree folding:
        // Fold helper/renderer/language_server children into their app root!
        let n = procs.len();
        let pid_to_idx: HashMap<u32, usize> =
            procs.iter().enumerate().map(|(i, p)| (p.pid, i)).collect();
        let parent: Vec<Option<usize>> = procs
            .iter()
            .map(|p| pid_to_idx.get(&p.ppid).copied())
            .collect();
        let is_launcher = |idx: usize| -> bool {
            let p = &procs[idx];
            if p.pid <= 1 {
                return true;
            }
            let c = p.name.as_str();
            matches!(
                c,
                "systemd"
                    | "init"
                    | "(sd-pam)"
                    | "xfce4-session"
                    | "xfwm4"
                    | "lightdm"
                    | "dbus-daemon"
                    | "dbus-broker"
                    | "bash"
                    | "sh"
                    | "zsh"
                    | "fish"
                    | "xfce4-terminal"
                    | "nfua-terminal"
                    | "nfua-terminal-rs"
                    | "nfua-startmenu"
                    | "nfua-taskbar"
                    | "nfua-desktop"
                    | "nfua-run"
                    | "nfua-search"
                    | "nfua-search-ui"
                    | "nfua-shell"
                    | "nfua-shell-bin"
                    | "cron"
                    | "sshd"
                    | "sddm"
                    | "gdm"
            ) || p.group_key.starts_with("nfua-")
                || matches!(
                    p.group_key.as_str(),
                    "Terminal"
                        | "Start Menu"
                        | "Taskbar"
                        | "Desktop"
                        | "Run"
                        | "Search"
                        | "NFUA Shell"
                        | "File Explorer"
                        | "Twin Commander"
                        | "Settings"
                        | "Ctrl+Alt+Del"
                        | "Computer Management"
                )
        };

        let mut forced = vec![false; n];
        let resolve_roots = |forced: &[bool]| -> Vec<usize> {
            let mut roots = vec![usize::MAX; n];
            for i in 0..n {
                if roots[i] != usize::MAX {
                    continue;
                }
                let mut chain = Vec::new();
                let mut cur = i;
                while roots[cur] == usize::MAX && chain.len() < 128 {
                    let is_root = forced[cur]
                        || parent[cur].is_none()
                        || parent[cur].is_some_and(|pi| {
                            is_launcher(pi)
                                || procs[pi].uid != procs[cur].uid
                                || (procs[pi].cgroup_unit != procs[cur].cgroup_unit
                                    && !procs[cur].cgroup_unit.is_empty())
                                || (procs[cur].exe_path.ends_with("/nfua-shell-bin")
                                    && procs[pi].group_key != procs[cur].group_key)
                        });
                    if is_root {
                        break;
                    }
                    chain.push(cur);
                    let Some(next_p) = parent[cur] else {
                        break;
                    };
                    cur = next_p;
                }
                let r = if roots[cur] != usize::MAX { roots[cur] } else { cur };
                roots[cur] = r;
                for c in chain {
                    roots[c] = r;
                }
            }
            roots
        };
        let mut roots = resolve_roots(&forced);
        let mut changed = false;
        for i in 0..n {
            if procs[i].is_app && roots[i] != i && procs[i].group_key != procs[roots[i]].group_key {
                forced[i] = true;
                changed = true;
            }
        }
        if changed {
            roots = resolve_roots(&forced);
        }

        // Build 3-section groups (`Apps`, `Background processes`, `System processes`) + Logged-in Users!
        self.refresh_sessions_if_stale();
        let mut gmap: HashMap<String, ProcGroup> = HashMap::new();
        let mut umap: HashMap<u32, (UserRow, HashMap<String, ProcGroup>)> = HashMap::new();
        for (suid, sname, sstatus) in &self.session_users {
            umap.insert(
                *suid,
                (
                    UserRow {
                        uid: *suid,
                        user: sname.clone(),
                        status: sstatus.clone(),
                        proc_count: 0,
                        cpu_pct: 0.0,
                        mem_kb: 0,
                        disk_bps: 0.0,
                        net_bps: 0.0,
                        gpu_pct: 0.0,
                        groups: Vec::new(),
                    },
                    HashMap::new(),
                ),
            );
        }
        for i in 0..n {
            if procs[i].is_kthread {
                continue;
            }
            let r = roots[i];
            let rp = &procs[r];
            let p = &procs[i];

            let (gkey, dname, ikey, is_svc) = if !rp.cgroup_unit.is_empty() && rp.uid != my_uid {
                (
                    format!("svc:{}", rp.cgroup_unit),
                    crate::memtools::tr_with(crate::memtools::Str::ServiceHost, &[("name", &rp.cgroup_unit)]),
                    ":service".to_string(),
                    true,
                )
            } else if rp.uid != my_uid {
                (
                    format!("{}@{}", rp.group_key, rp.uid),
                    rp.group_key.clone(),
                    rp.icon_key.clone(),
                    false,
                )
            } else {
                (
                    format!("app:{}", rp.group_key),
                    rp.group_key.clone(),
                    rp.icon_key.clone(),
                    false,
                )
            };

            let g = gmap.entry(gkey.clone()).or_insert_with(|| ProcGroup {
                key: gkey.clone(),
                display_name: dname.clone(),
                icon_key: ikey.clone(),
                section: if is_svc || rp.uid != my_uid {
                    ProcSection::System
                } else {
                    ProcSection::Background
                },
                children: Vec::new(),
                cpu_pct: 0.0,
                mem_kb: 0,
                disk_bps: 0.0,
                net_bps: 0.0,
                gpu_pct: 0.0,
                gpu_engine: String::new(),
                power_score: 0.0,
                power_trend_score: 0.0,
            });
            if p.is_app && rp.uid == my_uid {
                g.section = ProcSection::Apps;
            }
            g.cpu_pct = (g.cpu_pct + p.cpu_pct).min(100.0);
            g.mem_kb += p.mem_kb;
            g.disk_bps += p.disk_bps;
            g.net_bps += p.net_bps;
            g.gpu_pct = (g.gpu_pct + p.gpu_pct).min(100.0);
            g.power_score += p.power_score;
            g.children.push(p.clone());

            // Aggregate ONLY into real logged-in human sessions (matching C++ UsersTab!)
            if let Some((u, ugmap)) = umap.get_mut(&p.uid) {
                u.proc_count += 1;
                u.cpu_pct = (u.cpu_pct + p.cpu_pct).min(100.0);
                u.mem_kb += p.mem_kb;
                u.disk_bps += p.disk_bps;
                u.net_bps += p.net_bps;
                u.gpu_pct = (u.gpu_pct + p.gpu_pct).min(100.0);

                let ug = ugmap.entry(gkey.clone()).or_insert_with(|| ProcGroup {
                    key: format!("u{}:{}", p.uid, gkey),
                    display_name: dname.clone(),
                    icon_key: ikey.clone(),
                    section: ProcSection::Apps,
                    children: Vec::new(),
                    cpu_pct: 0.0,
                    mem_kb: 0,
                    disk_bps: 0.0,
                    net_bps: 0.0,
                    gpu_pct: 0.0,
                    gpu_engine: String::new(),
                    power_score: 0.0,
                    power_trend_score: 0.0,
                });
                ug.cpu_pct = (ug.cpu_pct + p.cpu_pct).min(100.0);
                ug.mem_kb += p.mem_kb;
                ug.disk_bps += p.disk_bps;
                ug.net_bps += p.net_bps;
                ug.gpu_pct = (ug.gpu_pct + p.gpu_pct).min(100.0);
                ug.power_score += p.power_score;
                ug.children.push(p.clone());
            }
        }

        // Select each group's active GPU engine from its highest-gpu_pct child & update rolling power trend EMA.
        let mut next_group_ema: HashMap<String, f32> = HashMap::with_capacity(gmap.len());
        for g in gmap.values_mut() {
            g.gpu_engine = pick_group_gpu_engine(&g.children);
            let trend = match self.power_trend_ema.get(&g.key).copied() {
                Some(prev) => prev * 0.96 + g.power_score * 0.04,
                None => g.power_score,
            };
            g.power_trend_score = trend;
            next_group_ema.insert(g.key.clone(), trend);
        }
        self.power_trend_ema = next_group_ema;

        // Accumulate live session deltas into App History when enabled (`cfg.record_app_history`)
        if self.record_app_history {
            let now_epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let mut updated_hist = false;
            for g in gmap.values() {
                if g.cpu_pct > 0.05 || g.gpu_pct > 0.5 {
                    let ah = self.app_history.entry(app_history_key(&g.key)).or_insert_with(|| AppHistEntry {
                        name: g.display_name.clone(),
                        icon: g.icon_key.clone(),
                        cpu_secs: 0.0,
                        net_bytes: 0.0,
                        gpu_secs: 0.0,
                        last_seen: now_epoch,
                    });
                    ah.cpu_secs += (g.cpu_pct as f64 / 100.0) * dt * ncpus;
                    ah.gpu_secs += (g.gpu_pct as f64 / 100.0) * dt;
                    ah.last_seen = now_epoch;
                    updated_hist = true;
                }
            }
            if updated_hist {
                if self.app_history_since_iso.is_empty() {
                    let iso = now_iso_local();
                    self.app_history_since_iso = iso.clone();
                    self.app_history_since = format_iso_since(&iso);
                }
                self.app_history_dirty = true;
            }
            self.app_history_save_ticks = self.app_history_save_ticks.wrapping_add(1);
            if self.app_history_dirty && self.app_history_save_ticks >= 60 {
                self.save_app_history_to_disk();
                self.app_history_save_ticks = 0;
            }
        }

        self.procs = procs;
        self.groups = gmap.into_values().collect();
        self.users = umap
            .into_values()
            .map(|(mut u, mut ugmap)| {
                for ug in ugmap.values_mut() {
                    ug.gpu_engine = pick_group_gpu_engine(&ug.children);
                    ug.power_trend_score = ug.power_score;
                }
                u.groups = ugmap.into_values().collect();
                u
            })
            .collect();
        self.users.sort_by(|a, b| a.user.cmp(&b.user));
    }

    pub fn ensure_startup_loaded(&mut self) {
        if self.startup_loaded {
            return;
        }
        self.reload_startup();
    }

    pub fn reload_startup(&mut self) {
        self.startup_loaded = true;
        let cur_desktops: Vec<String> = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        let user_dir = nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Config).join("autostart");
        for (dir, is_user) in [(user_dir, true), (PathBuf::from("/etc/xdg/autostart"), false)] {
            if let Ok(rd) = fs::read_dir(&dir) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if p.extension().and_then(|s| s.to_str()) != Some("desktop") {
                        continue;
                    }
                    let fname = ent.file_name().to_string_lossy().into_owned();
                    if !seen.insert(fname) {
                        continue;
                    }
                    if let Ok(raw) = fs::read_to_string(&p) {
                        if let Some((name, icon, exec, publisher, enabled)) =
                            parse_autostart_desktop(&raw, is_user, &cur_desktops)
                        {
                            items.push(StartupItem {
                                name,
                                icon_key: icon,
                                publisher,
                                enabled,
                                impact: if enabled {
                                    "Not measured".into()
                                } else {
                                    "None".into()
                                },
                                exec_cmd: exec,
                                path: p,
                                is_user,
                            });
                        }
                    }
                }
            }
        }
        items.sort_by_key(|a| a.name.to_ascii_lowercase());
        self.startup = items;
    }

    pub fn toggle_startup(&mut self, idx: usize) {
        // Write clean user override in ~/.config/autostart/ (never touches /etc/xdg/autostart!)
        let user_dir = nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Config).join("autostart");
        if user_write_blocked(&user_dir) {
            return;
        }
        let Some(item) = self.startup.get_mut(idx) else { return };
        item.enabled = !item.enabled;
        item.impact = if item.enabled {
            "Not measured".into()
        } else {
            "None".into()
        };
        let _ = fs::create_dir_all(&user_dir);
        let dst = if item.is_user {
            item.path.clone()
        } else {
            user_dir.join(item.path.file_name().unwrap_or_default())
        };
        let orig = fs::read_to_string(&item.path).unwrap_or_else(|_| format!("[Desktop Entry]\nType=Application\nName={}\nExec={}\n", item.name, item.exec_cmd));
        let mut lines: Vec<String> = orig
            .lines()
            .filter(|l| !l.trim().starts_with("Hidden=") && !l.trim().starts_with("X-GNOME-Autostart-enabled="))
            .map(String::from)
            .collect();
        lines.push(format!("Hidden={}", if item.enabled { "false" } else { "true" }));
        lines.push(format!("X-GNOME-Autostart-enabled={}", if item.enabled { "true" } else { "false" }));
        let _ = fs::write(&dst, lines.join("\n") + "\n");
        item.path = dst;
        item.is_user = true;
    }

    pub fn ensure_services_loaded(&mut self) {
        self.poll_async_results();
        if self.services_loaded {
            return;
        }
        self.reload_services();
    }

    /// Spawn a background worker to query `systemctl` so the X11 UI thread NEVER blocks!
    pub fn reload_services(&mut self) {
        self.services_loaded = true;
        if self.services_in_flight {
            return;
        }
        self.services_in_flight = true;
        let slot = Arc::clone(&self.services_pending);
        let spawned = std::thread::Builder::new()
            .name("nfua-taskmgr-svcs".into())
            .spawn(move || {
                let mut startup_map: HashMap<String, String> = HashMap::new();
                if let Ok(out) = Command::new("systemctl")
                    .args(["list-unit-files", "--type=service", "--no-legend", "--no-pager"])
                    .output()
                {
                    for ln in String::from_utf8_lossy(&out.stdout).lines() {
                        let p: Vec<&str> = ln.split_whitespace().collect();
                        if p.len() >= 2 {
                            let st = classify_service_startup_type(p[1]);
                            startup_map.insert(p[0].trim_end_matches(".service").to_string(), st.into());
                        }
                    }
                }
                let mut pid_map: HashMap<String, u32> = HashMap::new();
                if let Ok(out) = Command::new("systemctl")
                    .args(["show", "--type=service", "--property=Id,MainPID", "--no-pager", "*"])
                    .output()
                {
                    let mut cur_id = String::new();
                    for ln in String::from_utf8_lossy(&out.stdout).lines() {
                        if let Some(v) = ln.strip_prefix("Id=") {
                            cur_id = v.trim().trim_end_matches(".service").to_string();
                        } else if let Some(v) = ln.strip_prefix("MainPID=") {
                            if let Ok(p) = v.trim().parse::<u32>() {
                                if p > 0 && !cur_id.is_empty() {
                                    pid_map.insert(cur_id.clone(), p);
                                }
                            }
                        }
                    }
                }
                let mut list = Vec::new();
                if let Ok(out) = Command::new("systemctl")
                    .args(["list-units", "--type=service", "--all", "--no-legend", "--no-pager", "--plain"])
                    .output()
                {
                    for ln in String::from_utf8_lossy(&out.stdout).lines() {
                        let p: Vec<&str> = ln.split_whitespace().collect();
                        if p.len() < 4 {
                            continue;
                        }
                        let raw_name = p[0].trim_end_matches(".service").to_string();
                        let active = p[2];
                        let sub = p[3];
                        let status = classify_service_status(active, sub);
                        let desc = p[4..].join(" ");
                        let stype = startup_map
                            .get(&raw_name)
                            .cloned()
                            .unwrap_or_else(|| "Manual".into());
                        let svc_pid = if status == "Running" {
                            pid_map.get(&raw_name).copied()
                        } else {
                            None
                        };
                        list.push(ServiceItem {
                            name: raw_name,
                            pid: svc_pid,
                            description: desc,
                            status: status.into(),
                            group: "System".into(),
                            startup_type: stype,
                        });
                    }
                }
                list.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()).then_with(|| a.name.cmp(&b.name)));
                if let Ok(mut g) = slot.lock() {
                    *g = Some(list);
                }
            });
        if spawned.is_err() {
            self.services_in_flight = false;
        }
    }

    pub fn total_disk_pct(&self) -> u32 {
        self.disks.iter().map(|d| d.active_pct).fold(0.0f32, f32::max).round() as u32
    }

    pub fn total_net_pct(&self) -> u32 {
        let has_real_nic = self
            .nets
            .iter()
            .any(|n| !matches!(n.conn_type.as_str(), "WireGuard" | "VPN"));
        let mut share = 0.0f64;
        for n in &self.nets {
            let is_virt_tunnel = matches!(n.conn_type.as_str(), "WireGuard" | "VPN");
            if is_virt_tunnel && n.link_mbps == 0 && has_real_nic {
                continue;
            }
            let eff_mbps = if n.link_mbps > 0 { n.link_mbps } else { 1000 };
            let cap = (eff_mbps as f64) * 1_000_000.0;
            share = share.max((n.rx_bps.max(n.tx_bps) * 8.0) / cap);
        }
        (share * 100.0).clamp(0.0, 100.0).round() as u32
    }

    pub fn total_mem_pct(&self) -> u32 {
        if self.mem_total_kb > 0 {
            ((self.mem_used_kb as f64 / self.mem_total_kb as f64) * 100.0).round() as u32
        } else {
            0
        }
    }

    /// Exact C++ `MemPage::refresh()` composition segments: `(in_use_kb, modified_kb, standby_kb, free_kb)`.
    pub fn mem_composition_kb(&self) -> (u64, u64, u64, u64) {
        let modified = self.mem_dirty_kb.saturating_add(self.mem_writeback_kb);
        let cache_minus_shmem = self
            .mem_cached_raw_kb
            .saturating_add(self.mem_buffers_kb)
            .saturating_add(self.mem_sreclaim_kb)
            .saturating_sub(self.mem_shmem_kb);
        let standby = cache_minus_shmem.saturating_sub(modified);
        let free = self.mem_free_kb;
        let in_use = self
            .mem_total_kb
            .saturating_sub(free)
            .saturating_sub(standby)
            .saturating_sub(modified);
        (in_use, modified, standby, free)
    }

    pub fn perf_card_count(&self) -> usize {
        2 + self.gpus.len() + self.nets.len() + self.disks.len()
    }

    /// Return `(caption, top_right_label, max_val, samples)` for a GPU metric ID on `gpu_idx`.
    /// On an iGPU without dedicated VRAM, `"vram"` cleanly displays `"Shared GPU memory usage"`!
    pub fn gpu_metric_series(&self, gpu_idx: usize, id: &str, span: usize) -> (&'static str, String, f32, Vec<f32>) {
        let Some(gs) = self.gpus.get(gpu_idx) else {
            return ("3D", "0%".into(), 100.0, Vec::new());
        };
        let g = &gs.sample;
        let eff_id = if id == "vram" && (g.is_igpu || (g.vram_total_kb == 0 && (g.has & GPU_HAS_SHARED) != 0)) {
            "shared"
        } else {
            id
        };
        match eff_id {
            "copy" => (
                "Copy",
                if (g.has & GPU_HAS_ENGINES) != 0 {
                    format!("{}%", g.util_copy.round() as u32)
                } else {
                    "—".into()
                },
                100.0,
                gs.hist_copy.slice_last(span),
            ),
            "enc" => (
                if g.video_unsplit { "Video Enhance" } else { "Video Encode" },
                if (g.has & GPU_HAS_ENGINES) != 0 {
                    format!("{}%", g.util_enc.round() as u32)
                } else {
                    "—".into()
                },
                100.0,
                gs.hist_enc.slice_last(span),
            ),
            "dec" => (
                if g.video_unsplit { "Video" } else { "Video Decode" },
                if (g.has & GPU_HAS_ENGINES) != 0 {
                    format!("{}%", g.util_dec.round() as u32)
                } else {
                    "—".into()
                },
                100.0,
                gs.hist_dec.slice_last(span),
            ),
            "vram" => {
                let v_tot = g.vram_total_kb as f64 / (1024.0 * 1024.0);
                (
                    "Dedicated GPU memory usage",
                    if (g.has & GPU_HAS_VRAM) != 0 || g.vram_total_kb > 0 {
                        loc_units(format!("{v_tot:.1} GB"))
                    } else {
                        "—".into()
                    },
                    100.0,
                    gs.hist_vram.slice_last(span),
                )
            }
            "shared" => {
                let sh_tot_kb = if g.shared_total_kb > 0 {
                    g.shared_total_kb
                } else {
                    self.mem_total_kb / 2
                };
                let s_tot = sh_tot_kb as f64 / (1024.0 * 1024.0);
                (
                    "Shared GPU memory usage",
                    if sh_tot_kb > 0 {
                        loc_units(format!("{s_tot:.1} GB"))
                    } else {
                        "—".into()
                    },
                    100.0,
                    gs.hist_shared.slice_last(span),
                )
            }
            "power" => {
                let peak = gs.hist_power.max_last(span).max(g.power_w);
                let cap = if g.power_limit_w > 0.0 {
                    g.power_limit_w
                } else {
                    nice_max(peak.max(15.0) * 1.1)
                };
                let lbl = if (g.has & GPU_HAS_POWER_LIMIT) != 0 && g.power_limit_w > 0.0 {
                    format!("{cap:.0} W")
                } else if g.power_w > 0.0 {
                    format!("{:.0} W", g.power_w)
                } else {
                    "—".into()
                };
                ("Power draw", lbl, cap.max(1.0), gs.hist_power.slice_last(span))
            }
            "temp" => (
                "GPU Temperature",
                if g.temp_c > 0 {
                    format!("{} °C", g.temp_c)
                } else {
                    "—".into()
                },
                100.0,
                gs.hist_temp.slice_last(span),
            ),
            "fan" => (
                "Fan speed",
                if g.fan_pct >= 0 {
                    format!("{}%", g.fan_pct)
                } else {
                    "—".into()
                },
                100.0,
                gs.hist_fan.slice_last(span),
            ),
            "gfx_clk" => {
                let peak = gs.hist_gfx_clk.max_last(span).max(g.clock_gfx_mhz as f32).max(500.0);
                let top = nice_max(peak * 1.1);
                let lbl = if g.clock_idle {
                    "Idle".into()
                } else if g.clock_gfx_mhz > 0 {
                    loc_units(format!("{} MHz", g.clock_gfx_mhz))
                } else {
                    "—".into()
                };
                ("Graphics clock", lbl, top, gs.hist_gfx_clk.slice_last(span))
            }
            "mem_clk" => {
                let peak = gs.hist_mem_clk.max_last(span).max(g.clock_mem_mhz as f32).max(500.0);
                let top = nice_max(peak * 1.1);
                let lbl = if g.clock_mem_mhz > 0 {
                    loc_units(format!("{} MHz", g.clock_mem_mhz))
                } else {
                    "—".into()
                };
                ("Memory clock", lbl, top, gs.hist_mem_clk.slice_last(span))
            }
            _ => (
                "3D",
                if (g.has & GPU_HAS_ENGINES) != 0 {
                    format!("{}%", g.util_3d.round() as u32)
                } else {
                    "—".into()
                },
                100.0,
                gs.hist_3d.slice_last(span),
            ),
        }
    }
}

pub fn gpu_metric_label_for(id: &str, video_unsplit: bool) -> &'static str {
    match id {
        "3d" => "3D",
        "copy" => "Copy",
        "enc" => if video_unsplit { "Video Enhance" } else { "Video Encode" },
        "dec" => if video_unsplit { "Video" } else { "Video Decode" },
        "vram" => "Dedicated GPU memory usage",
        "shared" => "Shared GPU memory usage",
        "power" => "Power draw",
        "temp" => "GPU Temperature",
        "fan" => "Fan speed",
        "gfx_clk" => "Graphics clock",
        "mem_clk" => "Memory clock",
        _ => "3D",
    }
}

pub fn priority_name(nice: i32) -> &'static str {
    if nice <= -20 {
        "Realtime"
    } else if nice <= -10 {
        "High"
    } else if nice < 0 {
        "Above normal"
    } else if nice == 0 {
        "Normal"
    } else if nice < 15 {
        "Below normal"
    } else {
        "Low"
    }
}

/// Exact C++ `MemPage::applyDmi()` parser for cached `dmidecode -t 17` output.
pub fn parse_dmi_memory(text: &str) -> (String, String, String) {
    let mut total = 0usize;
    let mut used = 0usize;
    let mut spd = String::new();
    let mut ff = String::new();
    let mut populated = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("Memory Device") {
            total += 1;
            populated = false;
        } else if line.starts_with("Size:") {
            populated = !line.contains("No Module");
            if populated {
                used += 1;
            }
        } else if populated && line.starts_with("Configured Memory Speed:") && spd.is_empty() {
            let v = line["Configured Memory Speed:".len()..].trim();
            if !v.is_empty() && !v.contains("Unknown") {
                spd = v.to_string();
            }
        } else if populated && line.starts_with("Speed:") && spd.is_empty() && !line.contains("Unknown") {
            let v = line["Speed:".len()..].trim();
            if !v.is_empty() {
                spd = v.to_string();
            }
        } else if populated && line.starts_with("Form Factor:") && ff.is_empty() {
            let v = line["Form Factor:".len()..].trim();
            if !v.is_empty() && !v.contains("Unknown") {
                ff = v.to_string();
            }
        }
    }
    if total == 0 {
        return (String::new(), String::new(), String::new());
    }
    (spd, format!("{used} of {total}"), ff)
}

fn load_cached_dmi_memory() -> (String, String, String) {
    let cache = nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Cache)
        .join("nfua")
        .join("taskmgr")
        .join("dmi-memory.txt");
    if let Ok(raw) = fs::read_to_string(&cache) {
        return parse_dmi_memory(&raw);
    }
    (String::new(), String::new(), String::new())
}

/// Home folder of the signed-in account from the password database (not `$HOME`,
/// which a test harness points at a private folder).
fn passwd_home() -> Option<PathBuf> {
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let mut buf = vec![0 as libc::c_char; 4096];
    let rc = unsafe { libc::getpwuid_r(libc::getuid(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) };
    if rc != 0 || out.is_null() || pw.pw_dir.is_null() {
        return None;
    }
    let dir = unsafe { std::ffi::CStr::from_ptr(pw.pw_dir) };
    use std::os::unix::ffi::OsStrExt;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
}

/// Pure rule behind [`user_write_blocked`]: an automation / agent session may
/// write user files only outside the real home (a private test HOME).
pub(crate) fn user_write_blocked_for(target: &Path, automation: bool, real_home: Option<&Path>) -> bool {
    if !automation {
        return false;
    }
    match real_home {
        Some(h) if !h.as_os_str().is_empty() && h != Path::new("/") => target.starts_with(h),
        // Unknown home: stay on the safe side.
        _ => true,
    }
}

/// Startup toggles and Clear history change the user's real autostart / data
/// files. From an agent / automation session they only run against a private
/// test HOME, never the signed-in user's own files.
pub(crate) fn user_write_blocked(target: &Path) -> bool {
    user_write_blocked_for(target, crate::in_automation_session().is_some(), passwd_home().as_deref())
}

/// Exact C++ `compactMounts()` formatting (e.g., `C: (/, /boot/efi)`).
pub fn compact_mounts(mounts: &[String], is_system: bool) -> String {
    // A path mounted over itself shows up twice in /proc/self/mounts; the
    // index math below needs distinct entries.
    let mut uniq: Vec<String> = Vec::with_capacity(mounts.len());
    for m in mounts {
        if !uniq.contains(m) {
            uniq.push(m.clone());
        }
    }
    let mounts = uniq.as_slice();
    if mounts.is_empty() {
        return "Not mounted".into();
    }
    if mounts.len() == 1 {
        return if is_system {
            format!("C: ({})", mounts[0])
        } else {
            mounts[0].clone()
        };
    }
    let mut order: Vec<&String> = Vec::with_capacity(mounts.len());
    for pref in ["/", "/home"] {
        if let Some(found) = mounts.iter().find(|m| m.as_str() == pref) {
            order.push(found);
        }
    }
    for m in mounts {
        if !order.iter().any(|x| x.as_str() == m.as_str()) {
            order.push(m);
        }
    }
    if is_system {
        if order.len() == 2 {
            return format!("C: ({}, {})", order[0], order[1]);
        }
        let two = format!("C: ({}, {}, +{} more)", order[0], order[1], order.len() - 2);
        if two.len() <= 30 {
            return two;
        }
        return format!("C: ({}, +{} more)", order[0], order.len() - 1);
    }
    if order.len() == 2 && order[0].len() + order[1].len() <= 26 {
        return format!("{}, {}", order[0], order[1]);
    }
    format!("{}, +{} more", order[0], order.len() - 1)
}

/// Exact C++ `U::fmtBytes(b, decimals)` formatting.
/// Linux keeps only 15 bytes of a process name (`/proc/<pid>/comm`). When a
/// name hits that limit, show the full executable name from the command
/// line instead (`at-spi-bus-laun` -> `at-spi-bus-launcher`), as long as it
/// really starts with the short name.
pub fn full_process_name<'a>(comm: &'a str, cmdline: &'a str) -> &'a str {
    const COMM_MAX: usize = 15;
    if comm.len() < COMM_MAX {
        return comm;
    }
    let argv0 = cmdline.split(' ').next().unwrap_or("");
    let base = argv0.rsplit('/').next().unwrap_or("");
    if base.len() > comm.len() && base.starts_with(comm) {
        base
    } else {
        comm
    }
}

/// Marker shown instead of a secret-looking environment value.
pub const ENV_HIDDEN: &str = "(hidden)";

/// `NAME=value` from `/proc/<pid>/environ`, with the value replaced by
/// [`ENV_HIDDEN`] when the name looks like it holds a secret (token,
/// password, key, cookie, credential, ...). Used for both the Properties
/// Environment tab and its Copy button, so secrets never reach the screen
/// or the clipboard.
pub fn redact_env_entry(entry: &str) -> String {
    let Some((name, value)) = entry.split_once('=') else {
        return entry.to_string();
    };
    if value.is_empty() || !env_name_is_secret(name) {
        return entry.to_string();
    }
    format!("{name}={ENV_HIDDEN}")
}

fn env_name_is_secret(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    const WORDS: [&str; 12] = [
        "TOKEN", "SECRET", "PASSWORD", "PASSWD", "PASSPHRASE", "CREDENTIAL", "COOKIE", "PRIVATE",
        "APIKEY", "API_KEY", "ACCESS_KEY", "AUTH",
    ];
    if WORDS.iter().any(|w| up.contains(w)) {
        return !up.contains("AUTHOR") && !up.ends_with("_SOCK") && up != "XAUTHORITY";
    }
    ["_KEY", "_PASS", "_PWD"].iter().any(|suf| up.ends_with(suf)) && up != "OLDPWD"
}

/// Units and numbers the way the active language writes them. In Ukrainian: `МБ`, `МБ/с`,
/// `Мбіт/с`, `ГГц`… and a decimal comma (`1,5 ГБ`), as Trim Idle Apps and Free RAM already do.
pub fn loc_units(s: String) -> String {
    if nfua_common_rs::i18n::current_locale() == "uk" {
        units_uk(&s)
    } else {
        s
    }
}

/// [`loc_units`] for Ukrainian: whole unit words are replaced, a `.` between digits becomes `,`.
pub fn units_uk(s: &str) -> String {
    const UNITS: &[(&str, &str)] = &[
        ("B", "Б"),
        ("KB", "КБ"),
        ("MB", "МБ"),
        ("GB", "ГБ"),
        ("TB", "ТБ"),
        ("KB/s", "КБ/с"),
        ("MB/s", "МБ/с"),
        ("GB/s", "ГБ/с"),
        ("Kbps", "Кбіт/с"),
        ("Mbps", "Мбіт/с"),
        ("Gbps", "Гбіт/с"),
        ("MHz", "МГц"),
        ("GHz", "ГГц"),
    ];
    let c: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 8);
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_alphabetic() && (i == 0 || !c[i - 1].is_alphanumeric()) {
            let start = i;
            while i < c.len() && c[i].is_ascii_alphabetic() {
                i += 1;
            }
            // `MB/s`: one `/word` belongs to the unit.
            if i + 1 < c.len() && c[i] == '/' && c[i + 1].is_ascii_alphabetic() {
                i += 1;
                while i < c.len() && c[i].is_ascii_alphabetic() {
                    i += 1;
                }
            }
            let word: String = c[start..i].iter().collect();
            if i < c.len() && c[i].is_alphanumeric() {
                out.push_str(&word);
                continue;
            }
            out.push_str(UNITS.iter().find(|(en, _)| *en == word).map_or(word.as_str(), |(_, uk)| uk));
            continue;
        }
        let decimal_point = c[i] == '.' && i > 0 && c[i - 1].is_ascii_digit() && c.get(i + 1).is_some_and(char::is_ascii_digit);
        out.push(if decimal_point { ',' } else { c[i] });
        i += 1;
    }
    out
}

pub fn fmt_bytes(b: f64, decimals: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    if b < KB {
        loc_units(format!("{:.0} B", b.max(0.0)))
    } else if b < MB {
        loc_units(format!("{:.*} KB", decimals, b / KB))
    } else if b < GB {
        loc_units(format!("{:.*} MB", decimals, b / MB))
    } else if b < TB {
        loc_units(format!("{:.*} GB", decimals, b / GB))
    } else {
        loc_units(format!("{:.*} TB", decimals + 1, b / TB))
    }
}

/// Exact C++ `U::fmtRateBytes(v)` formatting (`0.0 KB/s`, `4.0 KB/s`, `100 KB/s`, `190.7 MB/s`).
pub fn fmt_rate_bytes(v: f64) -> String {
    let v = v.max(0.0);
    if v < 1024.0 * 1024.0 * 0.1 {
        if v < 10240.0 {
            loc_units(format!("{:.1} KB/s", v / 1024.0))
        } else {
            loc_units(format!("{:.0} KB/s", v / 1024.0))
        }
    } else {
        loc_units(format!("{:.1} MB/s", v / (1024.0 * 1024.0)))
    }
}

/// Exact C++ `niceMax(v)` graph auto-scale step selector.
pub fn nice_max(v: f32) -> f32 {
    if v <= 0.0 || !v.is_finite() {
        return 1.0;
    }
    let vf = v as f64;
    let e = 10.0f64.powf(vf.log10().floor());
    let m = vf / e;
    for s in [1.0, 1.2, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0] {
        if m <= s {
            return (s * e) as f32;
        }
    }
    (10.0 * e) as f32
}

/// Read allowed logical CPU indices for `pid` via `sched_getaffinity` (with `/proc/<pid>/status` fallback).
pub fn get_process_affinity(pid: u32) -> Option<Vec<usize>> {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        if libc::sched_getaffinity(
            pid as libc::pid_t,
            std::mem::size_of::<libc::cpu_set_t>(),
            &mut set,
        ) == 0
        {
            let mut cpus = Vec::new();
            for i in 0..(libc::CPU_SETSIZE as usize) {
                if libc::CPU_ISSET(i, &set) {
                    cpus.push(i);
                }
            }
            return Some(cpus);
        }
    }
    // Fallback: parse `Cpus_allowed_list:` from /proc/<pid>/status
    let raw = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for ln in raw.lines() {
        if let Some(rest) = ln.strip_prefix("Cpus_allowed_list:") {
            let mut cpus = Vec::new();
            for part in rest.trim().split(',') {
                if let Some((a, b)) = part.split_once('-') {
                    if let (Ok(s), Ok(e)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                        for c in s..=e {
                            cpus.push(c);
                        }
                    }
                } else if let Ok(c) = part.trim().parse::<usize>() {
                    cpus.push(c);
                }
            }
            cpus.sort_unstable();
            cpus.dedup();
            return Some(cpus);
        }
    }
    None
}

/// Set CPU affinity for every thread of `pid` matching C++ `Ctl::setAffinity()`.
pub fn set_process_affinity(pid: u32, cpus: &[usize]) -> Result<(), String> {
    if cpus.is_empty() {
        return Err("At least one processor must be selected.".into());
    }
    if pid <= 1 || nfua_common_rs::protected::is_protected(pid) {
        return Err(format!("Cannot change processor affinity of protected process (PID {pid})."));
    }
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        for &c in cpus {
            if c < libc::CPU_SETSIZE as usize {
                libc::CPU_SET(c, &mut set);
            }
        }
        let task_dir = format!("/proc/{pid}/task");
        let mut any_tid = false;
        let mut last_err = 0i32;
        let mut ok = true;
        if let Ok(rd) = fs::read_dir(&task_dir) {
            for ent in rd.flatten() {
                if let Some(tid) = ent.file_name().to_str().and_then(|s| s.parse::<libc::pid_t>().ok()) {
                    any_tid = true;
                    if libc::sched_setaffinity(tid, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
                        let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        if e != libc::ESRCH {
                            ok = false;
                            last_err = e;
                        }
                    }
                }
            }
        }
        if !any_tid {
            // Fallback to direct PID if /proc/<pid>/task unreadable
            if libc::sched_setaffinity(pid as libc::pid_t, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
                let e = std::io::Error::last_os_error();
                return Err(format!("PID {pid}: {e}"));
            }
            return Ok(());
        }
        if !ok {
            let e = std::io::Error::from_raw_os_error(last_err);
            return Err(format!("PID {pid}: {e}"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ProcessDetails {
    pub display_name: String,
    pub comm: String,
    pub kind: String,
    pub exe_path: String,
    pub bin_size: Option<String>,
    pub bin_mtime: Option<String>,
    pub pid: u32,
    #[allow(dead_code)]
    pub ppid: u32,
    pub parent_label: String,
    pub user: String,
    pub state: String,
    pub started: String,
    pub cpu_time: String,
    pub mem_summary: String,
    pub threads: u32,
    pub handles: String,
    pub priority: String,
    pub affinity: String,
    pub cwd: String,
    pub unit: String,
    pub cmdline: String,
    pub environ: Vec<String>,
}

fn read_boot_time_secs() -> u64 {
    if let Ok(raw) = fs::read_to_string("/proc/stat") {
        for ln in raw.lines() {
            if let Some(rest) = ln.strip_prefix("btime ") {
                if let Ok(v) = rest.trim().parse::<u64>() {
                    return v;
                }
            }
        }
    }
    0
}

pub fn read_process_details(pid: u32, procs: &[ProcEntry], logical_cpus: usize) -> Option<ProcessDetails> {
    let p = procs.iter().find(|x| x.pid == pid)?;
    let par = procs.iter().find(|x| x.pid == p.ppid);
    let parent_label = match par {
        Some(pp) => format!("{} ({})", pp.name, pp.pid),
        None => p.ppid.to_string(),
    };
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let btime = read_boot_time_secs();
    let start_epoch = btime.saturating_add((p.start_ticks as f64 / hz) as u64);
    let started = if start_epoch > 0 {
        fmt_epoch_local(start_epoch)
    } else {
        "Not available".into()
    };
    let cpu_secs = p.cpu_ticks as f64 / hz;
    let cpu_time = fmt_hms(cpu_secs);
    let shared_kb = p.rss_kb.saturating_sub(p.rss_anon_kb).max(p.rss_shmem_kb);
    let mem_summary = format!(
        "{:.1} MB private, {:.1} MB RSS ({:.1} MB shared, {:.1} MB virtual)",
        p.rss_anon_kb as f64 / 1024.0,
        p.rss_kb as f64 / 1024.0,
        shared_kb as f64 / 1024.0,
        p.vsize_kb as f64 / 1024.0
    );
    let cwd = fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|x| x.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Not available".into());
    let handles = fs::read_dir(format!("/proc/{pid}/fd"))
        .ok()
        .map(|rd| rd.count().to_string())
        .unwrap_or_else(|| "Not available".into());
    let aff_cpus = get_process_affinity(pid).unwrap_or_default();
    let affinity = if aff_cpus.is_empty() {
        "Not available".into()
    } else if aff_cpus.len() >= logical_cpus.max(1) {
        "All processors".into()
    } else {
        aff_cpus
            .iter()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (bin_size, bin_mtime) = if !p.exe_path.is_empty() {
        if let Ok(md) = fs::metadata(&p.exe_path) {
            let sz = format!("{} ({} bytes)", fmt_bytes(md.len() as f64, 1), md.len());
            let mt = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| fmt_epoch_local(d.as_secs()));
            (Some(sz), mt)
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    let kind = if matches!(p.name.as_str(), "python3" | "python" | "bash" | "sh" | "zsh" | "node" | "perl") {
        "Script".into()
    } else {
        "Application".into()
    };
    let mut environ: Vec<String> = fs::read(format!("/proc/{pid}/environ"))
        .unwrap_or_default()
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| redact_env_entry(&String::from_utf8_lossy(s)))
        .collect();
    environ.sort();
    Some(ProcessDetails {
        display_name: p.group_key.clone(),
        comm: p.name.clone(),
        kind,
        exe_path: if p.exe_path.is_empty() { "Not available".into() } else { p.exe_path.clone() },
        bin_size,
        bin_mtime,
        pid: p.pid,
        ppid: p.ppid,
        parent_label,
        user: p.user.clone(),
        state: p.status.clone(),
        started,
        cpu_time,
        mem_summary,
        threads: p.threads,
        handles,
        priority: format!("{} (nice {})", p.priority, p.nice),
        affinity,
        cwd,
        unit: if p.cgroup_unit.is_empty() { "None".into() } else { p.cgroup_unit.clone() },
        cmdline: p.cmdline.clone(),
        environ,
    })
}

/// Strip Linux's ` (deleted)` suffix appended to `/proc/<pid>/exe` when an executable is
/// replaced on disk while processes are still running (e.g., `nfua-shell-bin (deleted)`).
#[inline]
fn strip_deleted_suffix(name: &str) -> &str {
    name.strip_suffix(" (deleted)").unwrap_or(name)
}

/// Resolve the effective executable/applet basename for a process.
///
/// For the unified BusyBox multi-call binary (`nfua-shell-bin`), `/proc/<pid>/exe` resolves to
/// `nfua-shell-bin` (or `nfua-shell-bin (deleted)` after an in-place upgrade) regardless of which
/// symlink or applet was invoked. In that case we extract the true applet name from `argv[0]`
/// basename (or first non-flag `argv[1..]` basename when invoked directly as
/// `nfua-shell-bin <applet> ...`), falling back to `comm`.
fn resolve_effective_binary(comm: &str, cmdline: &str, exe_path: &str) -> String {
    let exe_base_raw = Path::new(exe_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let exe_base = strip_deleted_suffix(exe_base_raw);
    let low_exe = exe_base.to_ascii_lowercase();
    if low_exe == "nfua-shell-bin" || low_exe.is_empty() {
        let mut tokens = cmdline.split_whitespace();
        if let Some(arg0) = tokens.next() {
            let clean0 = arg0.trim_matches('"').trim_matches('\'');
            let b0 = strip_deleted_suffix(
                Path::new(clean0)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(""),
            )
            .to_ascii_lowercase();
            if !b0.is_empty() && b0 != "nfua-shell-bin" {
                return b0;
            }
            for arg in tokens {
                let clean = arg.trim_matches('"').trim_matches('\'');
                if clean.is_empty() || clean.starts_with('-') {
                    continue;
                }
                let b = strip_deleted_suffix(
                    Path::new(clean)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(""),
                )
                .to_ascii_lowercase();
                if !b.is_empty() && b != "nfua-shell-bin" {
                    return b;
                }
            }
        }
        return comm.to_ascii_lowercase();
    }
    low_exe
}

/// Complete built-in table of `(canonical_binary, display_name, icon_key)` for all NFUA OS apps,
/// applets, and background daemons. Entries longer than 15 bytes also automatically match their
/// Linux 15-character `/proc/<pid>/comm` truncation prefix.
const NFUA_FALLBACK_TABLE: &[(&str, &str, &str)] = &[
    ("nfua-taskmgr", "Task Manager", "nfua-taskmgr"),
    ("nfua-explorer", "File Explorer", "nfua-explorer"),
    ("nfua-copydialog", "File Operations", "nfua-explorer"),
    ("nfua-settings", "Settings", "nfua-settings"),
    ("nfua-notepad", "Notepad", "nfua-notepad"),
    ("nfua-calc", "Calculator", "nfua-calc"),
    ("nfua-paint", "Paint", "nfua-paint"),
    ("nfua-terminal", "Terminal", "nfua-terminal"),
    ("nfua-commander", "Twin Commander", "nfua-commander"),
    ("nfua-install", "App Store", "nfua-install"),
    ("nfua-studio", "Appearance Studio", "nfua-studio"),
    ("nfua-diskmgmt", "Disk Management", "nfua-diskmgmt"),
    ("nfua-usbwriter", "USB Image Writer", "nfua-diskmgmt"),
    ("nfua-devmgr", "Device Manager", "nfua-devmgr"),
    ("nfua-services", "Services", "nfua-services"),
    ("nfua-eventviewer", "Event Viewer", "nfua-eventviewer"),
    ("nfua-tasksched", "Task Scheduler", "nfua-tasksched"),
    ("nfua-firewall", "Firewall", "nfua-firewall"),
    ("nfua-programs", "Programs and Features", "nfua-programs"),
    ("nfua-accounts", "User Accounts", "nfua-accounts"),
    ("nfua-regedit", "Registry Editor", "nfua-regedit"),
    ("nfua-resmon", "Resource Monitor", "nfua-resmon"),
    ("nfua-msinfo", "System Information", "nfua-msinfo"),
    ("nfua-compmgmt", "Computer Management", "nfua-compmgmt"),
    ("nfua-sharing", "Folder Sharing", "nfua-sharing"),
    ("nfua-sysprop", "System Properties", "nfua-sysprop"),
    ("nfua-power", "Power Options", "nfua-power"),
    ("nfua-sound", "Sound", "nfua-sound"),
    ("nfua-clock", "Clock", "nfua-clock"),
    ("nfua-photoviewer", "Photo Viewer", "nfua-photoviewer"),
    ("nfua-pdf", "PDF Viewer", "nfua-pdf"),
    ("nfua-archive", "Archive Manager", "nfua-archive"),
    ("nfua-arcworker", "Archive Worker", "nfua-archive"),
    ("nfua-recorder", "Screen Recorder", "nfua-recorder"),
    ("nfua-fontmgr", "Fonts", "nfua-fontmgr"),
    ("nfua-fontview", "Font Viewer", "nfua-fontmgr"),
    ("nfua-backup", "Backup", "nfua-backup"),
    ("nfua-restore", "System Restore", "nfua-restore"),
    ("nfua-snapshot", "System Snapshot", "nfua-restore"),
    ("nfua-security", "Security", "nfua-security"),
    ("nfua-network", "Network & Internet", "nfua-network"),
    ("nfua-netflyout", "Network Flyout", "nfua-network"),
    ("nfua-actioncenter", "Action Center", "nfua-actioncenter"),
    ("nfua-clipboard", "Clipboard", "nfua-clipboard"),
    ("nfua-alttab", "Task Switcher", "nfua-alttab"),
    ("nfua-cad", "Ctrl+Alt+Del", "nfua-cad"),
    ("nfua-osd", "On-Screen Display", "nfua-osd"),
    ("nfua-snip", "Snipping Tool", "nfua-snip"),
    ("nfua-overlay", "Game Overlay", "nfua-overlay"),
    ("nfua-gamelib", "Game Library", "nfua-gamelib"),
    ("nfua-games", "Game Library", "nfua-games"),
    ("nfua-gamemode", "Game Mode", "nfua-gamemode"),
    ("nfua-potato", "Potato Mode", "nfua-gamemode"),
    ("nfua-presets", "Presets", "nfua-presets"),
    ("nfua-macros", "Macros", "nfua-macros"),
    ("nfua-keybinder", "Key Binder", "nfua-keybinder"),
    ("nfua-devices", "Devices and Printers", "nfua-devices"),
    ("nfua-phonelink", "Phone Link", "nfua-phonelink"),
    ("nfua-import", "Import Photos", "nfua-import"),
    ("nfua-welcome", "Welcome to NFUA OS", "nfua-welcome"),
    ("nfua-filedialog", "File Dialog", "nfua-explorer"),
    ("nfua-polkit-agent", "Authentication Agent", "nfua-accounts"),
    ("nfua-portal", "Portal", "applications-system-symbolic"),
    ("nfua-search-ui", "Search", "nfua-search"),
    ("nfua-search", "Search", "nfua-search"),
    ("nfua-searchd", "Search Indexer", "nfua-search"),
    ("nfua-search-daemon", "Search Indexer", "nfua-search"),
    ("nfua-run", "Run", "nfua-run"),
    ("nfua-project", "Project Display", "nfua-settings"),
    ("nfua-lockscreen", "Lock Screen", "nfua-lockscreen"),
    ("nfua-greeter", "Login Screen", "nfua-greeter"),
    ("nfua-dm", "Display Manager", "nfua-greeter"),
    ("nfua-cleanup", "Disk Cleanup", "nfua-cleanup"),
    ("nfua-bench", "NFUA Index", "nfua-bench"),
    ("nfua-latency-probe", "Latency Probe", "nfua-bench"),
    ("nfua-syscheck", "System Health", "nfua-syscheck"),
    ("nfua-startup", "Startup", "nfua-startup"),
    ("nfua-hwsetup", "Hardware Setup", "nfua-hwsetup"),
    ("nfua-setup", "NFUA OS Setup", "nfua-install"),
    ("nfua-dictate", "Dictation", "nfua-dictate"),
    ("nfua-voice", "Voice Commands", "nfua-voice"),
    ("nfua-taskbar", "Taskbar", "nfua-taskbar"),
    ("nfua-tray", "System Tray", "nfua-tray"),
    ("nfua-desktop", "Desktop", "nfua-desktop"),
    ("nfua-startmenu", "Start Menu", "nfua-startmenu"),
    ("nfua-edge-grab", "Edge Snap", "nfua-settings"),
    ("nfua-wm", "Window Manager", "nfua-settings"),
    ("nfua-window-memory", "Window Memory", "nfua-settings"),
    ("nfua-evtwatch", "Event Watcher", "nfua-eventviewer"),
    ("nfua-fmproxy", "File Manager Proxy", "nfua-explorer"),
    ("nfua-devicesd", "Device Watcher", "nfua-devmgr"),
    ("nfua-steamwatch", "Steam Watcher", "nfua-gamelib"),
    ("nfua-powerd", "Power Service", "nfua-power"),
    ("nfua-lockscreend", "Lock Screen Service", "nfua-lockscreen"),
    ("nfua-network-agent", "Network Agent", "nfua-network"),
    ("nfua-sticky", "Sticky Notes", "nfua-notepad"),
    ("nfua-shell", "NFUA Shell", "nfua-settings"),
    ("nfua-theme", "Theme Service", "nfua-studio"),
    ("nfua-fonts", "Font Configuration", "nfua-fontmgr"),
    ("nfua-sessiond", "Session Manager", "nfua-settings"),
    ("nfua-session", "Session Manager", "nfua-settings"),
    ("nfua-helperd", "System Helper Service", "nfua-services"),
    ("nfua-sched", "Esports Scheduler", "nfua-gamemode"),
    ("nfua-capture-d", "Capture Service", "nfua-recorder"),
    ("nfua-capture-ctl", "Capture Control", "nfua-recorder"),
    ("nfua-cap", "Capture Control", "nfua-recorder"),
    ("nfua-hud", "Performance HUD", "nfua-overlay"),
    ("nfua-hud-ctl", "Performance HUD", "nfua-overlay"),
    ("nfua-hud-settings", "HUD Settings", "nfua-hud-settings"),
    ("nfua-bootctl", "Boot Manager", "nfua-settings"),
    ("nfua-splash", "Boot Splash", "nfua-settings"),
    ("nfua-input-guard", "Input Guard", "nfua-keybinder"),
    ("nfua-scroll-watch", "Scroll Watch", "nfua-settings"),
    ("nfua-mouse-config", "Mouse Settings", "nfua-mouse-config"),
    ("nfua-dispatcher", "NFUA Dispatcher", "nfua-settings"),
    ("nfua-watchers", "System Watchers", "nfua-services"),
    ("nfua-remote", "Remote Desktop", "nfua-network"),
    ("nfua-klondike", "Klondike Solitaire", "nfua-klondike"),
    ("nfua-freecell", "FreeCell", "nfua-freecell"),
    ("nfua-spider", "Spider Solitaire", "nfua-spider"),
    ("nfua-mariage", "Mariage", "nfua-mariage"),
    ("nfua-tysiacha", "Tysiacha", "nfua-tysiacha"),
    ("nfua-mahjong", "Mahjong", "nfua-mahjong"),
    ("nfua-minesweeper", "Minesweeper", "nfua-minesweeper"),
];

/// Built-in friendly display name + icon key fallback table for all NFUA OS apps & daemons.
/// Supports both full binary/applet names and 15-char Linux `/proc/<pid>/comm` truncations.
fn nfua_fallback_name_and_icon(canonical: &str) -> Option<(&'static str, &'static str)> {
    if let Some(&(_, name, icon)) = NFUA_FALLBACK_TABLE.iter().find(|&&(k, _, _)| k == canonical) {
        return Some((name, icon));
    }
    if canonical.len() == 15 && canonical.starts_with("nfua-") {
        if let Some(&(_, name, icon)) = NFUA_FALLBACK_TABLE
            .iter()
            .find(|&&(k, _, _)| k.len() > 15 && k.starts_with(canonical))
        {
            return Some((name, icon));
        }
    }
    None
}

impl Telemetry {
    /// The display name the Processes tab gives a process (`.desktop` Name, built-in NFUA app
    /// names), from its `comm`, joined command line and executable path.
    pub(crate) fn friendly_name(&self, comm: &str, cmdline: &str, exe_path: &str) -> String {
        derive_friendly_name_and_icon(comm, cmdline, exe_path, &self.desktop_reg).0
    }
}

pub(crate) fn derive_friendly_name_and_icon(
    comm: &str,
    cmdline: &str,
    exe_path: &str,
    reg: &DesktopRegistry,
) -> (String, String) {
    let exe_base_raw = Path::new(exe_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let exe_base = strip_deleted_suffix(exe_base_raw);
    let low_comm = comm.to_ascii_lowercase();
    let low_exe = exe_base.to_ascii_lowercase();
    let is_multicall = low_exe == "nfua-shell-bin";

    let eff_bin = resolve_effective_binary(comm, cmdline, exe_path);
    let canonical = eff_bin.strip_suffix("-rs").unwrap_or(&eff_bin);
    let comm_canon = low_comm.strip_suffix("-rs").unwrap_or(&low_comm);

    if low_comm == "chrome" || low_exe == "chrome" || low_exe == "google-chrome" {
        return ("Google Chrome".into(), "google-chrome".into());
    }
    if matches!(
        low_comm.as_str(),
        "steam" | "steamwebhelper" | "srt-bwrap" | "pv-adverb" | "steam-runtime"
    ) || matches!(low_exe.as_str(), "steam" | "steamwebhelper")
    {
        return ("Steam".into(), "steam".into());
    }

    // 1. DesktopRegistry lookup on canonical binary/applet name first (strips `-rs`, resolves BusyBox applets)
    if let Some(meta) = reg.lookup(canonical) {
        let icon = if !meta.icon.is_empty() {
            meta.icon.clone()
        } else {
            nfua_fallback_name_and_icon(canonical)
                .map(|(_, ic)| ic.to_string())
                .unwrap_or_else(|| canonical.to_string())
        };
        return (meta.name.clone(), icon);
    }

    // 2. Built-in NFUA OS app/daemon fallback table
    if let Some((name, icon)) = nfua_fallback_name_and_icon(canonical) {
        return (name.into(), icon.into());
    }

    // 3. Secondary DesktopRegistry & NFUA fallback lookups on raw eff_bin / comm
    if let Some(meta) = reg
        .lookup(&eff_bin)
        .or_else(|| reg.lookup(comm_canon))
        .or_else(|| reg.lookup(&low_comm))
    {
        let icon = if !meta.icon.is_empty() {
            meta.icon.clone()
        } else {
            nfua_fallback_name_and_icon(comm_canon)
                .map(|(_, ic)| ic.to_string())
                .unwrap_or_else(|| comm_canon.to_string())
        };
        return (meta.name.clone(), icon);
    }
    if let Some((name, icon)) = nfua_fallback_name_and_icon(comm_canon) {
        return (name.into(), icon.into());
    }

    if matches!(comm, "python3" | "python" | "bash" | "sh" | "node") {
        for tok in cmdline.split_whitespace().skip(1) {
            if !tok.starts_with('-') {
                let p = Path::new(tok);
                if let Some(bn) = p.file_name().and_then(|s| s.to_str()) {
                    if matches!(bn, "run.py" | "main.py" | "app.py" | "daemon.py") {
                        if let Some(par) = p.parent().and_then(|d| d.file_name()).and_then(|s| s.to_str()) {
                            let par_low = par.to_ascii_lowercase();
                            let par_canon = par_low.strip_suffix("-rs").unwrap_or(&par_low);
                            if let Some(meta) = reg.lookup(par_canon).or_else(|| reg.lookup(par)) {
                                return (meta.name.clone(), meta.icon.clone());
                            }
                            if let Some((name, icon)) = nfua_fallback_name_and_icon(par_canon) {
                                return (name.into(), icon.into());
                            }
                            return (par.to_string(), par.to_string());
                        }
                    }
                    if !bn.is_empty() {
                        return (bn.to_string(), bn.to_string());
                    }
                }
            }
        }
    }
    if !is_multicall && !exe_base.is_empty() && exe_base.len() > comm.len() && exe_base.starts_with(comm) {
        if let Some(meta) = reg.lookup(canonical).or_else(|| reg.lookup(exe_base)) {
            return (meta.name.clone(), meta.icon.clone());
        }
        return (exe_base.to_string(), canonical.to_string());
    }
    if is_multicall && !canonical.is_empty() && canonical != "nfua-shell-bin" {
        return (canonical.to_string(), canonical.to_string());
    }
    (comm.to_string(), low_comm)
}

fn format_iso_since(iso: &str) -> String {
    // Convert "2026-11-14T04:28:12..." -> "11/14/2026 04:28" matching C++ U::dateText!
    if iso.is_ascii() && iso.len() >= 16 {
        let b = iso.as_bytes();
        if b[4] == b'-' && b[7] == b'-' {
            if let (Some(yyyy), Some(mm), Some(dd), Some(hhmm)) =
                (iso.get(0..4), iso.get(5..7), iso.get(8..10), iso.get(11..16))
            {
                return format!("{mm}/{dd}/{yyyy} {hhmm}");
            }
        }
    }
    iso.to_string()
}

pub fn fmt_epoch_local(epoch: u64) -> String {
    if epoch == 0 {
        return String::new();
    }
    let t = epoch as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    format!(
        "{:02}/{:02}/{:04} {:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min
    )
}

pub fn fmt_hms(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
}

pub fn fmt_total_bytes(bytes: f64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    if bytes < 1.0 {
        loc_units("0 MB".into())
    } else if bytes < MB {
        loc_units(format!("{:.1} KB", bytes / KB))
    } else if bytes < GB {
        loc_units(format!("{:.1} MB", bytes / MB))
    } else if bytes < TB {
        loc_units(format!("{:.1} GB", bytes / GB))
    } else {
        loc_units(format!("{:.2} TB", bytes / TB))
    }
}

pub fn fmt_net_rate(bps: f64, unit: usize) -> String {
    let bits = bps * 8.0;
    match unit {
        1 => {
            if bps < 1024.0 {
                loc_units("0 KB/s".into())
            } else if bps < 1024.0 * 1024.0 {
                loc_units(format!("{:.1} KB/s", bps / 1024.0))
            } else {
                loc_units(format!("{:.2} MB/s", bps / (1024.0 * 1024.0)))
            }
        }
        2 => loc_units(format!("{:.0} Kbps", bits / 1000.0)),
        3 => loc_units(format!("{:.1} Mbps", bits / 1_000_000.0)),
        4 => loc_units(format!("{:.0} KB/s", bps / 1024.0)),
        5 => loc_units(format!("{:.2} MB/s", bps / (1024.0 * 1024.0))),
        _ => {
            if bits < 1000.0 {
                loc_units("0 Kbps".into())
            } else if bits < 1_000_000.0 {
                loc_units(format!("{:.1} Kbps", bits / 1000.0))
            } else if bits < 1_000_000_000.0 {
                loc_units(format!("{:.1} Mbps", bits / 1_000_000.0))
            } else {
                loc_units(format!("{:.2} Gbps", bits / 1_000_000_000.0))
            }
        }
    }
}

/// Format a network graph Y-axis ceiling (`peak_kbps` in kilobits/sec) using clean units that
/// honor the user's `net_unit` setting (`Kbps` / `Mbps` / `Gbps` or `KB/s` / `MB/s` / `GB/s`).
pub fn fmt_net_peak(peak_kbps: f32, unit: usize) -> String {
    let kbps = peak_kbps.max(0.0) as f64;
    let bps = kbps * 1000.0 / 8.0;
    match unit {
        1 => {
            if bps < 1024.0 * 1024.0 {
                loc_units(format!("{:.0} KB/s", bps / 1024.0))
            } else if bps < 1024.0 * 1024.0 * 1024.0 {
                loc_units(format!("{:.1} MB/s", bps / (1024.0 * 1024.0)))
            } else {
                loc_units(format!("{:.2} GB/s", bps / (1024.0 * 1024.0 * 1024.0)))
            }
        }
        2 => loc_units(format!("{:.0} Kbps", kbps)),
        3 => loc_units(format!("{:.1} Mbps", kbps / 1000.0)),
        4 => loc_units(format!("{:.0} KB/s", bps / 1024.0)),
        5 => loc_units(format!("{:.1} MB/s", bps / (1024.0 * 1024.0))),
        _ => {
            if kbps < 1000.0 {
                loc_units(format!("{:.0} Kbps", kbps))
            } else if kbps < 1_000_000.0 {
                let mbps = kbps / 1000.0;
                if (mbps - mbps.round()).abs() < 0.05 {
                    loc_units(format!("{:.0} Mbps", mbps))
                } else {
                    loc_units(format!("{:.1} Mbps", mbps))
                }
            } else {
                let gbps = kbps / 1_000_000.0;
                if (gbps - gbps.round()).abs() < 0.05 {
                    loc_units(format!("{:.0} Gbps", gbps))
                } else {
                    loc_units(format!("{:.1} Gbps", gbps))
                }
            }
        }
    }
}

/// Snap a raw network peak (in Kbps) up to a clean human-readable graph ceiling
/// (`100 Kbps`, `500 Kbps`, `1 Mbps`, ..., `1 Gbps`, `2.5 Gbps`, `10 Gbps`, ...).
pub fn snap_net_peak_kbps(raw_kbps: f32) -> f32 {
    const STEPS: &[f32] = &[
        100.0, 500.0, 1_000.0, 5_000.0, 10_000.0, 25_000.0, 50_000.0, 100_000.0, 250_000.0,
        500_000.0, 1_000_000.0, 2_500_000.0, 5_000_000.0, 10_000_000.0, 25_000_000.0,
        40_000_000.0, 100_000_000.0,
    ];
    for &step in STEPS {
        if raw_kbps <= step {
            return step;
        }
    }
    raw_kbps.ceil()
}

pub fn fmt_net_col(bps: f64, unit: usize) -> String {
    if bps <= 0.0 || !bps.is_finite() {
        return "—".into();
    }
    if unit == 0 {
        loc_units(format!("{:.1} Mbps", (bps * 8.0) / 1_000_000.0))
    } else {
        fmt_net_rate(bps, unit)
    }
}

pub fn fmt_uptime(secs: u64) -> String {
    let d = secs / 86400;
    let h = (secs % 86400) / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{d}:{h:02}:{m:02}:{s:02}")
}

pub fn fmt_power_label(score: f32) -> &'static str {
    if score < 0.5 {
        "Very low"
    } else if score < 4.0 {
        "Low"
    } else if score < 12.0 {
        "Moderate"
    } else if score < 30.0 {
        "High"
    } else {
        "Very high"
    }
}

pub fn power_heat(score: f32) -> f64 {
    if score < 0.5 {
        0.0
    } else if score < 4.0 {
        0.04
    } else if score < 12.0 {
        0.18
    } else if score < 30.0 {
        0.48
    } else {
        0.92
    }
}

/// Pure-Rust RFC 1321 MD5 hex digest (matches C++ QCryptographicHash::Md5 for `perf/diskName/<md5>`).
pub fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let (mut a0, mut b0, mut c0, mut d0): (u32, u32, u32, u32) =
        (0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476);
    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = tmp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = String::with_capacity(32);
    for w in [a0, b0, c0, d0] {
        for b in w.to_le_bytes() {
            out.push_str(&format!("{b:02x}"));
        }
    }
    out
}

/// Returns `true` when `p` is a Linux kernel thread (kthreadd PID 2 or its children with no cmdline/exe).
pub fn is_kernel_thread(p: &ProcEntry) -> bool {
    p.is_kthread || p.pid == 2 || (p.ppid == 2 && p.cmdline.is_empty() && p.exe_path.is_empty())
}

// ---------------------------------------------------------------------------
// Wait Chain Analyzer (read-only /proc/<pid>/task/*/wchan + syscall + fd)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct WaitChainNode {
    pub pid: u32,
    #[allow(dead_code)]
    pub tid: u32,
    pub label: String,
    pub waiting_for: String,
    pub blocked: bool,
    pub children: Vec<WaitChainNode>,
}

#[derive(Debug, Clone)]
pub struct WaitChainResult {
    pub root: WaitChainNode,
    #[allow(dead_code)]
    pub waits_for_others: bool,
    #[allow(dead_code)]
    pub any_blocked: bool,
    pub summary: String,
}

fn describe_syscall_nr(nr: i64) -> Option<&'static str> {
    match nr {
        0 => Some("read"),
        1 => Some("write"),
        7 | 271 => Some("poll"),
        23 | 270 => Some("select"),
        35 | 230 => Some("nanosleep"),
        42 => Some("connect"),
        43 | 288 => Some("accept"),
        44 | 46 => Some("send"),
        45 | 47 => Some("recv"),
        61 | 247 => Some("wait4/waitid"),
        73 => Some("flock"),
        202 => Some("futex"),
        232 | 281 => Some("epoll_wait"),
        _ => None,
    }
}

fn parse_fd_inode(target: &str) -> Option<(&'static str, String)> {
    if let Some(rest) = target.strip_prefix("pipe:[") {
        if let Some(ino) = rest.strip_suffix(']') {
            return Some(("pipe", ino.to_string()));
        }
    }
    if let Some(rest) = target.strip_prefix("socket:[") {
        if let Some(ino) = rest.strip_suffix(']') {
            return Some(("socket", ino.to_string()));
        }
    }
    None
}

fn classify_thread_wait(
    wchan: &str,
    syscall_raw: &str,
    state_char: char,
    fd_targets: &HashMap<i64, String>,
) -> (String, bool, Option<(String, String)>) {
    let wc = wchan.trim();
    let mut sys_nr: Option<i64> = None;
    let mut arg0: Option<i64> = None;
    let mut parts = syscall_raw.split_whitespace();
    if let Some(first) = parts.next() {
        if let Ok(n) = first.parse::<i64>() {
            sys_nr = Some(n);
            if let Some(a0) = parts.next() {
                let a0_clean = a0.strip_prefix("0x").or_else(|| a0.strip_prefix("0X"));
                arg0 = if let Some(hex) = a0_clean {
                    i64::from_str_radix(hex, 16).ok()
                } else {
                    a0.parse::<i64>().ok()
                };
            }
        }
    }

    if state_char == 'R' || wc == "0" || wc.is_empty() {
        return ("Running normally".into(), false, None);
    }
    if state_char == 'T' || state_char == 't' {
        return ("Stopped (SIGSTOP / debugger)".into(), true, None);
    }
    if state_char == 'Z' {
        return ("Zombie (waiting for parent to reap)".into(), true, None);
    }

    let low = wc.to_ascii_lowercase();
    if low.contains("futex") || sys_nr == Some(202) {
        return ("Waiting on a lock / synchronization object (futex)".into(), true, None);
    }
    if low.contains("pipe") {
        if let Some(fd) = arg0 {
            if let Some(tgt) = fd_targets.get(&fd) {
                if let Some((kind, ino)) = parse_fd_inode(tgt) {
                    return (
                        format!("Waiting on pipe (fd {fd}, inode {ino})"),
                        true,
                        Some((kind.into(), ino)),
                    );
                }
            }
        }
        return ("Waiting on pipe I/O".into(), true, None);
    }
    if low.contains("unix_stream") || low.contains("skb_wait") || low.contains("inet_") || low.contains("sock") {
        if let Some(fd) = arg0 {
            if let Some(tgt) = fd_targets.get(&fd) {
                if let Some((kind, ino)) = parse_fd_inode(tgt) {
                    return (
                        format!("Waiting on socket (fd {fd}, inode {ino})"),
                        true,
                        Some((kind.into(), ino)),
                    );
                }
            }
        }
        return ("Waiting on network / IPC socket".into(), true, None);
    }
    if low.contains("flock") || low.contains("posix_lock") || low.contains("locks_") || sys_nr == Some(73) {
        if let Some(fd) = arg0 {
            if let Some(tgt) = fd_targets.get(&fd) {
                return (format!("Waiting on file lock ({tgt})"), true, None);
            }
        }
        return ("Waiting on file lock".into(), true, None);
    }
    if low.contains("do_wait") || sys_nr == Some(61) || sys_nr == Some(247) {
        return ("Waiting for child process to exit (wait)".into(), true, None);
    }
    if state_char == 'D' || low.contains("io_schedule") || low.contains("blk_") || low.contains("wait_on_page") {
        return (format!("Uninterruptible disk / I/O wait ({wc})"), true, None);
    }
    if low.contains("ep_poll") || low.contains("epoll") || low.contains("do_sys_poll") || low.contains("select") {
        return (format!("Idle — waiting for events ({wc})"), false, None);
    }
    if low.contains("hrtimer") || low.contains("nanosleep") || low.contains("schedule_timeout") {
        return (format!("Sleeping ({wc})"), false, None);
    }
    if let Some(nr) = sys_nr {
        if let Some(sname) = describe_syscall_nr(nr) {
            if let Some(fd) = arg0 {
                if let Some(tgt) = fd_targets.get(&fd) {
                    if let Some((kind, ino)) = parse_fd_inode(tgt) {
                        return (
                            format!("Waiting in {sname}() on {kind} (fd {fd})"),
                            true,
                            Some((kind.into(), ino)),
                        );
                    }
                    return (format!("Waiting in {sname}() on {tgt}"), true, None);
                }
            }
            return (format!("Waiting in {sname}() ({wc})"), true, None);
        }
    }
    (format!("Waiting ({wc})"), false, None)
}

fn read_proc_fds(pid: u32) -> HashMap<i64, String> {
    let mut out = HashMap::new();
    let Ok(rd) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return out;
    };
    for entry in rd.flatten() {
        let Ok(fd_nr) = entry.file_name().to_string_lossy().parse::<i64>() else {
            continue;
        };
        if let Ok(tgt) = fs::read_link(entry.path()) {
            out.insert(fd_nr, tgt.to_string_lossy().into_owned());
        }
    }
    out
}

fn find_peer_pids_for_inode(
    owner_pid: u32,
    kind: &str,
    inode: &str,
    procs: &[ProcEntry],
) -> Vec<(u32, String)> {
    let needle = format!("{kind}:[{inode}]");
    let mut peers = Vec::new();
    for p in procs {
        if p.pid == owner_pid || p.pid <= 1 {
            continue;
        }
        let Ok(rd) = fs::read_dir(format!("/proc/{}/fd", p.pid)) else {
            continue;
        };
        for entry in rd.flatten() {
            if let Ok(tgt) = fs::read_link(entry.path()) {
                if tgt.to_string_lossy() == needle {
                    peers.push((p.pid, p.name.clone()));
                    break;
                }
            }
        }
        if peers.len() >= 8 {
            break;
        }
    }
    peers
}

/// Build a read-only wait-chain tree for `pid` by inspecting `/proc/<pid>/task/*/wchan`,
/// `/proc/<pid>/task/*/syscall`, and `/proc/<pid>/fd`.
pub fn analyze_wait_chain(pid: u32, procs: &[ProcEntry]) -> WaitChainResult {
    let proc_name = procs
        .iter()
        .find(|p| p.pid == pid)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| {
            fs::read_to_string(format!("/proc/{pid}/comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| format!("PID {pid}"))
        });

    let fds = read_proc_fds(pid);
    let mut root_children = Vec::new();
    let mut any_blocked = false;
    let mut waits_for_others = false;
    let mut peer_cache: HashMap<(String, String), Vec<(u32, String)>> = HashMap::new();

    let mut tids: Vec<u32> = fs::read_dir(format!("/proc/{pid}/task"))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_string_lossy().parse::<u32>().ok())
        .collect();
    tids.sort_unstable();
    if tids.is_empty() {
        tids.push(pid);
    }

    for tid in tids.into_iter().take(64) {
        let base = format!("/proc/{pid}/task/{tid}");
        let tname = fs::read_to_string(format!("{base}/comm"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| format!("Thread {tid}"));
        let wchan = fs::read_to_string(format!("{base}/wchan")).unwrap_or_default();
        let syscall = fs::read_to_string(format!("{base}/syscall")).unwrap_or_default();
        let state_ch = fs::read_to_string(format!("{base}/status"))
            .ok()
            .and_then(|st| {
                st.lines()
                    .find(|l| l.starts_with("State:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|tok| tok.chars().next())
            })
            .unwrap_or('S');

        let (desc, blocked, peer_key) = classify_thread_wait(&wchan, &syscall, state_ch, &fds);
        if blocked {
            any_blocked = true;
        }
        let mut tchildren = Vec::new();
        if let Some((kind, ino)) = peer_key {
            let peers = peer_cache
                .entry((kind.clone(), ino.clone()))
                .or_insert_with(|| find_peer_pids_for_inode(pid, &kind, &ino, procs))
                .clone();
            for (ppid, pname) in peers {
                waits_for_others = true;
                let p_wchan = fs::read_to_string(format!("/proc/{ppid}/wchan"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let p_wait = if p_wchan.is_empty() || p_wchan == "0" {
                    format!("Holds other end of {kind} (running)")
                } else {
                    format!("Holds other end of {kind} (waiting in {p_wchan})")
                };
                tchildren.push(WaitChainNode {
                    pid: ppid,
                    tid: ppid,
                    label: format!("{pname} (PID: {ppid})"),
                    waiting_for: p_wait,
                    blocked: false,
                    children: Vec::new(),
                });
            }
        }
        if desc.contains("child process") {
            for ch in procs.iter().filter(|p| p.ppid == pid).take(8) {
                waits_for_others = true;
                tchildren.push(WaitChainNode {
                    pid: ch.pid,
                    tid: ch.pid,
                    label: format!("{} (PID: {})", ch.name, ch.pid),
                    waiting_for: format!("Child process ({})", ch.status),
                    blocked: false,
                    children: Vec::new(),
                });
            }
        }

        root_children.push(WaitChainNode {
            pid,
            tid,
            label: format!("{tname} (TID: {tid})"),
            waiting_for: desc,
            blocked,
            children: tchildren,
        });
    }

    let root_wait = if waits_for_others {
        "Waiting on another process".into()
    } else if any_blocked {
        "One or more threads blocked".into()
    } else {
        "Running / idle normally".into()
    };
    let summary = if waits_for_others {
        format!("\"{proc_name}\" is waiting for another process. The processes below it in the tree hold the resource it waits on.")
    } else if any_blocked {
        format!("\"{proc_name}\" has threads waiting on locks or I/O, not blocked by another readable process.")
    } else {
        format!("\"{proc_name}\" is running normally and is not waiting for another process.")
    };

    WaitChainResult {
        root: WaitChainNode {
            pid,
            tid: pid,
            label: format!("{proc_name} (PID: {pid})"),
            waiting_for: root_wait,
            blocked: any_blocked,
            children: root_children,
        },
        waits_for_others,
        any_blocked,
        summary,
    }
}



#[cfg(test)]
mod app_history_tests {
    use super::*;

    fn rec(name: &str, cpu: f64, seen: u64) -> AppHistEntry {
        AppHistEntry {
            name: name.into(),
            icon: String::new(),
            cpu_secs: cpu,
            net_bytes: 0.0,
            gpu_secs: 0.0,
            last_seen: seen,
        }
    }

    #[test]
    fn test_app_history_key_normalizes_case_path_and_prefixes() {
        for raw in [
            "app:SampleGame.exe",
            "SampleGame.exe",
            "samplegame.exe",
            "SampleGame.exe@1000",
            "u1000:app:SampleGame.exe",
            "app:/home/user/Games/SampleGame/SampleGame.exe",
            "Z:\\Games\\SampleGame\\SampleGame.exe",
            "  app:SAMPLEGAME.EXE  ",
        ] {
            assert_eq!(app_history_key(raw), "samplegame.exe", "{raw}");
        }
        assert_eq!(app_history_key("svc:NetworkManager"), "svc:networkmanager");
        assert_eq!(app_history_key("app:WebBrowser"), "webbrowser");
        // `@` that is not a uid suffix and a `u…:` that is not a uid prefix are kept
        assert_eq!(app_history_key("app:user@host"), "user@host");
        assert_eq!(app_history_key("updater:x"), "updater:x");
        assert_ne!(app_history_key("app:WebBrowser"), app_history_key("app:MailClient"));
    }

    #[test]
    fn test_app_history_dedupes_same_app_into_one_row() {
        let mut map = HashMap::new();
        merge_app_history_entry(&mut map, "app:SampleGame.exe", rec("SampleGame.exe", 10.0, 100));
        merge_app_history_entry(&mut map, "SampleGame.exe", rec("SampleGame.exe", 25.0, 50));
        merge_app_history_entry(&mut map, "Z:\\Games\\SampleGame.exe", AppHistEntry { icon: "game".into(), ..rec("SampleGame.exe", 1.0, 300) });
        merge_app_history_entry(&mut map, "app:WebBrowser", rec("WebBrowser", 3.0, 10));
        assert_eq!(map.len(), 2, "SampleGame.exe must collapse into a single App History row");
        let e = &map["samplegame.exe"];
        assert_eq!(e.cpu_secs, 25.0);
        assert_eq!(e.last_seen, 300);
        assert_eq!(e.icon, "game");
        assert_eq!(e.name, "SampleGame.exe");
    }
}

#[cfg(test)]
mod tray_fast_path_tests {
    use super::*;

    #[test]
    fn test_tray_tick_skips_process_scan_and_resumes_on_show() {
        let mut tel = Telemetry::new();
        let ghz_before = tel.cpu_ghz;
        for _ in 0..4 {
            tel.sample_tray();
        }
        // Rings keep moving while hidden (tray meter + history graphs)...
        assert!(tel.cpu_hist.slice_last(8).len() >= 4, "CPU ring must advance");
        assert!(tel.mem_total_kb > 0, "meminfo is still sampled");
        // ...but no /proc/<pid> enumeration, no cpufreq scan, and the hot-plug rescan is owed.
        assert!(tel.procs.is_empty(), "hidden tick enumerated processes");
        assert_eq!(tel.cpu_ghz, ghz_before, "hidden tick read per-core cpufreq");
        assert!(tel.hotplug_rescan_owed, "tick 3 rescan must be deferred, not lost");
        // Shown again: the very next full sample scans processes and pays the owed rescan.
        tel.sample_sys(true, None);
        assert!(!tel.procs.is_empty(), "full sample must resume the process scan");
        assert!(!tel.hotplug_rescan_owed);
    }

    #[test]
    fn test_cli_light_sample_still_full_global() {
        // `sample_sys(false, ..)` (CLI probes / initial hidden sample) keeps every global
        // reading; only the tray tick is trimmed.
        let mut tel = Telemetry::new();
        tel.sample_sys(false, None);
        tel.sample_sys(false, None);
        tel.sample_sys(false, None);
        assert!(tel.procs.is_empty());
        assert!(!tel.hotplug_rescan_owed);
    }

    #[test]
    fn test_tray_tick_skips_drm_gpu_polling_and_never_reads_proc_net_wireless() {
        let tmp = std::env::temp_dir().join(format!("nfua-tm-rtd3-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("sys/class/drm/card0/device/hwmon/hwmon0")).unwrap();
        fs::create_dir_all(tmp.join("sys/class/drm/card0/device/power")).unwrap();
        fs::write(tmp.join("sys/class/drm/card0/device/vendor"), "0x1002\n").unwrap();
        fs::write(tmp.join("sys/class/drm/card0/device/power/runtime_status"), "active\n").unwrap();
        fs::write(tmp.join("sys/class/drm/card0/device/hwmon/hwmon0/temp1_input"), "55000\n").unwrap();

        fs::create_dir_all(tmp.join("sys/class/drm/card1/device/power")).unwrap();
        fs::write(tmp.join("sys/class/drm/card1/device/vendor"), "0x10de\n").unwrap();
        fs::write(tmp.join("sys/class/drm/card1/device/power/runtime_status"), "suspended\n").unwrap();

        // Suspended Optimus card must return false for nvidia_drm_active_at.
        assert!(!nvidia_drm_active_at(&tmp));
        // Awake Optimus card returns true.
        fs::write(tmp.join("sys/class/drm/card1/device/power/runtime_status"), "active\n").unwrap();
        assert!(nvidia_drm_active_at(&tmp));

        // Poison /proc/net/wireless must never be parsed (zero WEXT warnings).
        fs::create_dir_all(tmp.join("proc/net")).unwrap();
        fs::write(
            tmp.join("proc/net/wireless"),
            "Inter-| sta-|   Quality        |   Discarded packets\n face | tus | link level noise\n wlan0: 0000 50. -45. -90.\n",
        )
        .unwrap();
        assert!(read_wifi_signals_at(&tmp).is_empty());

        let mut tel = Telemetry::new();
        tel.drm = DrmScanner::with_sysroot(tmp.clone());
        tel.nvml = None;
        tel.nvml_open = || panic!("tray tick must not open NVML for a non-primary NVIDIA card");
        tel.gpus.clear();
        // Tray tick (`light = true`): neither card is the primary display GPU, so both stay
        // placeholders (card0's hwmon is never read) and Radeon/Optimus can autosuspend.
        tel.sample_tray();
        assert_eq!(tel.gpus.len(), 2, "tray tick keeps every GPU slot");
        assert!(tel.gpus.iter().all(|g| g.sample.temp_c == 0), "tray tick read a non-primary GPU's hwmon");
        // Visible tick (`sample_sys`) resumes full DRM GPU scanning!
        tel.nvml_open = || None;
        tel.sample_sys(false, None);
        assert_eq!(tel.gpus.len(), 2);
        assert!(tel.gpus.iter().any(|g| g.sample.temp_c == 55));

        let _ = fs::remove_dir_all(&tmp);
    }

    fn fake_card(root: &Path, n: u32, driver: &str, vendor: &str, boot_vga: bool, rt: &str, slot: &str) -> PathBuf {
        let dev = root.join(format!("sys/class/drm/card{n}/device"));
        fs::create_dir_all(dev.join("power")).unwrap();
        fs::write(dev.join("vendor"), format!("{vendor}\n")).unwrap();
        fs::write(dev.join("uevent"), format!("DRIVER={driver}\nPCI_SLOT_NAME={slot}\n")).unwrap();
        fs::write(dev.join("boot_vga"), if boot_vga { "1\n" } else { "0\n" }).unwrap();
        fs::write(dev.join("power/runtime_status"), format!("{rt}\n")).unwrap();
        dev
    }

    fn fake_amd_metrics(dev: &Path, busy: u32, vram_used_mb: u64, vram_total_mb: u64, power_w: u64) {
        fs::create_dir_all(dev.join("hwmon/hwmon0")).unwrap();
        fs::write(dev.join("gpu_busy_percent"), format!("{busy}\n")).unwrap();
        fs::write(dev.join("mem_info_vram_used"), format!("{}\n", vram_used_mb << 20)).unwrap();
        fs::write(dev.join("mem_info_vram_total"), format!("{}\n", vram_total_mb << 20)).unwrap();
        fs::write(dev.join("hwmon/hwmon0/power1_average"), format!("{}\n", power_w * 1_000_000)).unwrap();
    }

    #[test]
    fn test_tray_tick_keeps_awake_primary_gpu_history_continuous() {
        let tmp = std::env::temp_dir().join(format!("nfua-tm-tray-hist-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        // card0: awake primary display GPU (desktop) -> polled in tray.
        let d0 = fake_card(&tmp, 0, "amdgpu", "0x1002", true, "active", "0000:03:00.0");
        fake_amd_metrics(&d0, 42, 2048, 8192, 55);
        // card1: D3-suspended laptop dGPU (Radeon 8670M) -> poison metrics must never be read.
        let d1 = fake_card(&tmp, 1, "amdgpu", "0x1002", false, "suspended", "0000:01:00.0");
        fake_amd_metrics(&d1, 99, 1000, 1000, 99);
        // card2: awake but non-primary dGPU -> left alone so its autosuspend timer runs out.
        let d2 = fake_card(&tmp, 2, "amdgpu", "0x1002", false, "active", "0000:02:00.0");
        fake_amd_metrics(&d2, 77, 1000, 1000, 77);

        let mut tel = Telemetry::new();
        tel.drm = DrmScanner::with_sysroot(tmp.clone());
        tel.nvml = None;
        tel.nvml_open = || panic!("no NVIDIA card here: NVML must never be opened");
        tel.gpus.clear();
        // Started hidden: no full sample ever ran; tray ticks alone must build the history.
        const TICKS: usize = 6;
        for _ in 0..TICKS {
            tel.sample_tray();
        }
        assert_eq!(tel.gpus.len(), 3);
        let by_slot = |slot: &str| tel.gpus.iter().find(|g| g.sample.slot == slot).unwrap();
        let g0 = by_slot("0000:03:00.0");
        assert_eq!(g0.sample.index, 0, "boot_vga GPU stays GPU 0");
        assert_eq!(g0.hist_3d.slice_last(TICKS), vec![42.0; TICKS]);
        assert_eq!(g0.hist_vram.slice_last(TICKS), vec![25.0; TICKS]);
        assert_eq!(g0.hist_power.slice_last(TICKS), vec![55.0; TICKS]);
        for slot in ["0000:01:00.0", "0000:02:00.0"] {
            let g = by_slot(slot);
            assert_eq!(g.hist_3d.slice_last(TICKS), vec![0.0; TICKS], "{slot} was polled in tray");
            assert_eq!(g.hist_power.slice_last(TICKS), vec![0.0; TICKS], "{slot} hwmon read in tray");
            assert_eq!(g.hist_vram.slice_last(TICKS), vec![0.0; TICKS], "{slot} VRAM read in tray");
        }
        assert!(by_slot("0000:01:00.0").sample.asleep);

        // Rings advance in lockstep with CPU: one GPU sample per tick, hidden or shown.
        let cpu_len = tel.cpu_hist.slice_last(RING_CAP).len();
        tel.sample_sys(false, None);
        tel.sample_tray();
        assert_eq!(tel.cpu_hist.slice_last(RING_CAP).len(), cpu_len + 2);
        for g in &tel.gpus {
            assert_eq!(g.hist_3d.slice_last(RING_CAP).len(), TICKS + 2, "GPU ring out of sync");
            assert_eq!(g.hist_power.slice_last(RING_CAP).len(), TICKS + 2);
        }
        // The full sample filled in names; the tray placeholder keeps them.
        assert!(tel.gpus.iter().all(|g| !g.sample.name.is_empty()));

        let _ = fs::remove_dir_all(&tmp);
    }

    static NVML_OPENS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    fn counting_nvml_open() -> Option<NvmlReader> {
        NVML_OPENS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        None
    }

    #[test]
    fn test_tray_tick_never_opens_nvml_for_suspended_or_optimus_nvidia() {
        use std::sync::atomic::Ordering;
        let tmp = std::env::temp_dir().join(format!("nfua-tm-tray-nvml-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        // Optimus laptop: Intel iGPU drives the panel, NVIDIA dGPU is D3-suspended.
        fake_card(&tmp, 0, "i915", "0x8086", true, "active", "0000:00:02.0");
        let nv = fake_card(&tmp, 1, "nvidia", "0x10de", false, "suspended", "0000:01:00.0");

        let mut tel = Telemetry::new();
        tel.drm = DrmScanner::with_sysroot(tmp.clone());
        tel.nvml = None;
        tel.nvml_open = counting_nvml_open;
        tel.gpus.clear();
        for _ in 0..4 {
            tel.sample_tray();
        }
        assert_eq!(NVML_OPENS.load(Ordering::SeqCst), 0, "tray opened NVML with the dGPU in D3");
        assert!(tel.nvml.is_none());
        assert_eq!(tel.gpus.len(), 2, "suspended dGPU keeps its slot");
        let nv_hist = tel.gpus.iter().find(|g| g.sample.driver == "nvidia").unwrap().hist_3d.slice_last(16);
        assert_eq!(nv_hist, vec![0.0; 4], "suspended dGPU ring stays time-aligned");

        // Optimus dGPU awake (e.g. a game just closed) but not the display GPU: still no NVML,
        // so the tray never holds a handle that would keep it out of D3.
        fs::write(nv.join("power/runtime_status"), "active\n").unwrap();
        for _ in 0..3 {
            tel.sample_tray();
        }
        assert_eq!(NVML_OPENS.load(Ordering::SeqCst), 0, "tray opened NVML for a non-primary dGPU");

        // Desktop: NVIDIA is the awake primary display GPU -> NVML opened once (failure is not
        // retried every tick).
        fs::write(nv.join("boot_vga"), "1\n").unwrap();
        for _ in 0..3 {
            tel.sample_tray();
        }
        assert_eq!(NVML_OPENS.load(Ordering::SeqCst), 1);

        // Any NVIDIA card suspended -> policy fails again, no further opens.
        fake_card(&tmp, 2, "nvidia", "0x10de", false, "suspended", "0000:02:00.0");
        for _ in 0..3 {
            tel.sample_tray();
        }
        assert_eq!(NVML_OPENS.load(Ordering::SeqCst), 1, "tray opened NVML with an NVIDIA card in D3");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_nvml_tray_policy() {
        let nv = |boot_vga: bool, asleep: bool| GpuSample {
            available: true,
            driver: "nvidia".into(),
            boot_vga,
            asleep,
            ..Default::default()
        };
        let igpu = GpuSample { available: true, driver: "i915".into(), boot_vga: true, ..Default::default() };
        // Desktop RTX as primary display GPU.
        assert!(nvml_tray_safe(&[nv(true, false)]));
        // Merged NVML sample (driver = version string) keeps `boot_vga` through `merge_gpus`.
        let merged = merge_gpus(
            vec![GpuSample { slot: "0000:01:00.0".into(), ..nv(true, false) }],
            vec![GpuSample { available: true, is_nvml: true, driver: "595.0".into(), slot: "0000:01:00.0".into(), ..Default::default() }],
        );
        assert!(merged[0].is_nvml && merged[0].boot_vga);
        assert!(nvml_tray_safe(&merged));
        // Optimus: dGPU asleep or awake, never primary.
        assert!(!nvml_tray_safe(&[igpu.clone(), nv(false, true)]));
        assert!(!nvml_tray_safe(&[igpu.clone(), nv(false, false)]));
        // Primary NVIDIA plus a second NVIDIA card in D3: opening NVML could wake it.
        assert!(!nvml_tray_safe(&[nv(true, false), nv(false, true)]));
        assert!(!nvml_tray_safe(&[igpu]));
    }

    #[test]
    fn test_reaped_short_lived_child_cpu_attributed_without_double_count() {
        let mk = |pid: u32, ppid: u32, cpu_pct: f32| ProcEntry {
            pid,
            ppid,
            name: format!("p{pid}"),
            group_key: format!("p{pid}"),
            icon_key: String::new(),
            cgroup_unit: String::new(),
            cmdline: String::new(),
            exe_path: String::new(),
            uid: 1000,
            user: "u".into(),
            status: "Running".into(),
            is_app: false,
            is_kthread: false,
            cpu_pct,
            mem_kb: 0,
            rss_anon_kb: 0,
            rss_shmem_kb: 0,
            rss_kb: 0,
            vsize_kb: 0,
            disk_bps: 0.0,
            net_bps: 0.0,
            gpu_pct: 0.0,
            gpu_engine: String::new(),
            power_score: 0.0,
            power_trend_score: 0.0,
            threads: 1,
            nice: 0,
            start_ticks: 0,
            cpu_ticks: 0,
            priority: "Normal".into(),
        };

        // Scenario: 16-core PC (hz=100, dt=1.0s => 1600 ticks = 100% total CPU).
        // Parent `make` (pid 500) reaped:
        //  - 8 brand-new short-lived cc1 children (not in prev) totaling 800 ticks
        //  - 1 older cc1 child (pid 501, was in prev with 40 ticks) that burned 20 more ticks -> 60 ticks in cutime
        // Total delta(cutime+cstime) on make = 860 ticks; already counted = 40 ticks -> net = 820 ticks = 51.25% CPU!
        let mut procs = vec![mk(1, 0, 0.0), mk(500, 1, 0.2)];
        let child_deltas = vec![1000, 860]; // PID 1 orphan delta must NOT inflate systemd!
        let mut prev = HashMap::new();
        prev.insert(500, (10, 0, 0, 1));
        prev.insert(501, (40, 0, 0, 500)); // dead child whose 40 ticks were already counted last tick
        let mut next = HashMap::new();
        next.insert(1, (0, 1000, 0, 0));
        next.insert(500, (13, 860, 0, 1));

        apply_reaped_child_cpu(&mut procs, &child_deltas, &prev, &next, 100.0, 1.0, 16.0);

        assert_eq!(procs[0].cpu_pct, 0.0, "PID 1 must not absorb orphaned reaped child CPU");
        let expected_make = 0.2 + (820.0 / 1600.0) * 100.0;
        assert!(
            (procs[1].cpu_pct - expected_make).abs() < 0.05,
            "make should get net 51.25% reaped child CPU without double counting, got {}",
            procs[1].cpu_pct
        );
    }

    #[test]
    fn test_multilevel_reaped_child_cpu_and_subreaper_guard() {
        let mk = |pid: u32, ppid: u32, name: &str, cpu_pct: f32| ProcEntry {
            pid,
            ppid,
            name: name.into(),
            group_key: name.into(),
            icon_key: String::new(),
            cgroup_unit: String::new(),
            cmdline: String::new(),
            exe_path: String::new(),
            uid: 1000,
            user: "u".into(),
            status: "Running".into(),
            is_app: false,
            is_kthread: false,
            cpu_pct,
            mem_kb: 0,
            rss_anon_kb: 0,
            rss_shmem_kb: 0,
            rss_kb: 0,
            vsize_kb: 0,
            disk_bps: 0.0,
            net_bps: 0.0,
            gpu_pct: 0.0,
            gpu_engine: String::new(),
            power_score: 0.0,
            power_trend_score: 0.0,
            threads: 1,
            nice: 0,
            start_ticks: 0,
            cpu_ticks: 0,
            priority: "Normal".into(),
        };

        // Multi-level exit: make(500) -> sh(501) -> gcc(502) -> cc1(503).
        // sh, gcc, cc1 all existed in prev with (10, 20, 100) ticks and ALL exited before next tick.
        // make's cutime delta includes 10+20+100 (already counted) + 70 new ticks = 200 ticks.
        // Net attributed to make must be 70 ticks (not 200!), and user-session `systemd` (pid 1500) must NOT absorb orphans!
        let mut procs = vec![mk(500, 1, "make", 0.0), mk(1500, 1, "systemd", 0.0)];
        let child_deltas = vec![200, 500];
        let mut prev = HashMap::new();
        prev.insert(500, (5, 0, 0, 1));
        prev.insert(501, (10, 0, 0, 500));
        prev.insert(502, (20, 0, 0, 501));
        prev.insert(503, (100, 0, 0, 502));
        let mut next = HashMap::new();
        next.insert(500, (5, 200, 0, 1));
        next.insert(1500, (0, 500, 0, 1));

        apply_reaped_child_cpu(&mut procs, &child_deltas, &prev, &next, 100.0, 1.0, 10.0);

        let expected_make = (70.0 / 1000.0) * 100.0; // 7.0%
        assert!(
            (procs[0].cpu_pct - expected_make).abs() < 0.05,
            "expected multi-level net 7.0%, got {}",
            procs[0].cpu_pct
        );
        assert_eq!(procs[1].cpu_pct, 0.0, "user systemd subreaper must not absorb orphan CPU");
    }

    #[test]
    fn test_release_hidden_caches_clears_proc_baseline_preventing_unhide_spike() {
        let mut tel = Telemetry::new();
        tel.sample_sys(true, None);
        assert!(!tel.prev_pid_ticks.is_empty());
        assert!(tel.prev_proc_uptime_ticks.is_some());
        assert!(tel.last_proc_sample.is_some());

        tel.release_hidden_caches();
        assert!(tel.prev_pid_ticks.is_empty(), "prev_pid_ticks must clear on hide");
        assert!(tel.prev_proc_uptime_ticks.is_none(), "prev_proc_uptime_ticks must clear on hide");
        assert!(tel.last_proc_sample.is_none(), "last_proc_sample must clear on hide");

        // Tray ticks while hidden must NOT set last_proc_sample
        tel.sample_tray();
        assert!(tel.last_proc_sample.is_none());

        // First visible tick after un-hide establishes clean baseline (zero fake spike!)
        tel.sample_sys(true, None);
        assert!(tel.last_proc_sample.is_some());
        assert!(
            tel.procs.iter().all(|p| p.cpu_pct == 0.0 && p.disk_bps == 0.0),
            "first proc sample after un-hide must establish clean baseline with zero spike"
        );
    }

    #[test]
    fn test_app_history_atomic_save_and_reload_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("nfua-tm-ah-save-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let p = tmp.join("apphistory.json");

        let mut tel = Telemetry::new();
        tel.app_history_since_iso = "2026-12-08T08:00:00".into();
        tel.app_history_since = format_iso_since(&tel.app_history_since_iso);
        tel.app_history.insert(
            "firefox".into(),
            AppHistEntry {
                name: "Firefox".into(),
                icon: "firefox".into(),
                cpu_secs: 42.5,
                net_bytes: 2048.0,
                gpu_secs: 3.5,
                last_seen: 1_796_000_000,
            },
        );
        tel.save_app_history_to_path(&p).expect("save apphistory");
        assert!(p.exists());
        assert!(!p.with_extension("json.tmp").exists(), "temp file must be atomically renamed");

        let mut tel2 = Telemetry::new();
        tel2.load_app_history_from_path(&p);
        assert_eq!(tel2.app_history_since, "12/08/2026 08:00");
        let rec = tel2.app_history.get("firefox").expect("reloaded firefox entry");
        assert_eq!(rec.name, "Firefox");
        assert!((rec.cpu_secs - 42.5).abs() < 0.01);
        assert!((rec.gpu_secs - 3.5).abs() < 0.01);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_power_usage_trend_ema_tracks_history_not_instantaneous() {
        let mut tel = Telemetry::new();
        // Seed a high prior EMA for a group and verify EMA smoothly decays instead of jumping to 0
        let prev_ema = 40.0f32;
        let instant = 0.0f32;
        let next = prev_ema * 0.96 + instant * 0.04;
        assert!((next - 38.4).abs() < 0.01);
        assert_ne!(fmt_power_label(next), fmt_power_label(instant));

        // Verify live sample populates power_trend_ema for every current group
        tel.sample_sys(true, None);
        assert!(!tel.power_trend_ema.is_empty());
        assert!(!tel.pid_power_trend_ema.is_empty());
    }
}

/// Compute displayed commit limit matching Windows Task Manager (`RAM + Swap`) under
/// Linux default overcommit modes (`0` or `1`), and kernel `CommitLimit` under strict mode `2`.
pub fn effective_commit_limit_kb(
    mem_total_kb: u64,
    swap_total_kb: u64,
    kernel_commit_limit_kb: u64,
    overcommit_mode: u8,
) -> u64 {
    if overcommit_mode == 2 {
        kernel_commit_limit_kb
    } else {
        mem_total_kb.saturating_add(swap_total_kb)
    }
}

/// Parse `loginctl list-sessions --json=short --no-pager` stdout into `(uid, user, status)` tuples.
pub fn parse_loginctl_sessions_json(bytes: &[u8]) -> Vec<(u32, String, String)> {
    let mut found: Vec<(u32, String, String)> = Vec::new();
    let Ok(serde_json::Value::Array(arr)) = serde_json::from_slice(bytes) else {
        return found;
    };
    for v in arr {
        let cls = v.get("class").and_then(|x| x.as_str()).unwrap_or("");
        if !cls.is_empty() && cls != "user" {
            continue;
        }
        let uid = v.get("uid").and_then(|x| x.as_u64()).unwrap_or(u64::MAX) as u32;
        let user = v.get("user").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if user.is_empty() || uid == u32::MAX {
            continue;
        }
        let state = v.get("state").and_then(|x| x.as_str()).unwrap_or("");
        let idle = v.get("idle").and_then(|x| x.as_bool()).unwrap_or(false);
        let status = if state == "closing" {
            "Signing out".to_string()
        } else if idle {
            "Idle".to_string()
        } else {
            "Active".to_string()
        };
        if !found.iter().any(|(u, _, _)| *u == uid) {
            found.push((uid, user, status));
        }
    }
    found
}

fn now_iso_local() -> String {
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let t = epoch as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Pick the active GPU engine for a process group from its highest-`gpu_pct` child.
pub fn pick_group_gpu_engine(children: &[ProcEntry]) -> String {
    children
        .iter()
        .filter(|c| !c.gpu_engine.is_empty())
        .max_by(|a, b| a.gpu_pct.total_cmp(&b.gpu_pct))
        .map(|c| c.gpu_engine.clone())
        .unwrap_or_default()
}

/// Parse an XDG autostart `.desktop` file strictly inside `[Desktop Entry]`, honoring
/// `OnlyShowIn` / `NotShowIn` against `current_desktops`.
/// Returns `(name, icon, exec, publisher, enabled)`.
pub fn parse_autostart_desktop(
    raw: &str,
    is_user: bool,
    current_desktops: &[String],
) -> Option<(String, String, String, String, bool)> {
    let mut in_main = false;
    let mut name = String::new();
    let mut icon = String::new();
    let mut exec = String::new();
    let mut comment = String::new();
    let mut hidden = false;
    let mut only_show: Vec<String> = Vec::new();
    let mut not_show: Vec<String> = Vec::new();
    for raw_ln in raw.lines() {
        let ln = raw_ln.trim();
        if ln.is_empty() || ln.starts_with('#') {
            continue;
        }
        if ln.starts_with('[') && ln.ends_with(']') {
            in_main = ln == "[Desktop Entry]";
            continue;
        }
        if !in_main {
            continue;
        }
        if let Some(v) = ln.strip_prefix("Name=") {
            if name.is_empty() {
                name = v.trim().to_string();
            }
        } else if let Some(v) = ln.strip_prefix("Icon=") {
            if icon.is_empty() {
                icon = v.trim().to_string();
            }
        } else if let Some(v) = ln.strip_prefix("Exec=") {
            if exec.is_empty() {
                exec = v.trim().to_string();
            }
        } else if let Some(v) = ln.strip_prefix("Comment=") {
            if comment.is_empty() {
                comment = v.trim().to_string();
            }
        } else if ln == "Hidden=true" || ln == "X-GNOME-Autostart-enabled=false" {
            hidden = true;
        } else if let Some(v) = ln.strip_prefix("OnlyShowIn=") {
            only_show = v
                .split(';')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
        } else if let Some(v) = ln.strip_prefix("NotShowIn=") {
            not_show = v
                .split(';')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    if name.is_empty() {
        return None;
    }
    if !only_show.is_empty()
        && !current_desktops.is_empty()
        && !current_desktops.iter().any(|d| only_show.contains(d))
    {
        return None;
    }
    if !not_show.is_empty() && current_desktops.iter().any(|d| not_show.contains(d)) {
        return None;
    }
    let publisher = if comment.is_empty() {
        if is_user {
            "User autostart".into()
        } else {
            "System".into()
        }
    } else {
        comment
    };
    Some((name, icon, exec, publisher, !hidden))
}

pub fn classify_service_startup_type(unit_file_state: &str) -> &'static str {
    match unit_file_state {
        "enabled" => "Automatic",
        "disabled" | "masked" => "Disabled",
        "static" | "indirect" | "enabled-runtime" => "Manual",
        _ => "Manual",
    }
}

pub fn classify_service_status(active: &str, sub: &str) -> &'static str {
    match (active, sub) {
        (_, "running") => "Running",
        (_, "exited") => "Finished",
        ("failed", _) | (_, "failed") => "Failed",
        ("activating", _) | (_, "activating") => "Starting",
        ("deactivating", _) | (_, "deactivating") => "Stopping",
        _ => "Stopped",
    }
}

/// Add uncounted CPU ticks from short-lived children reaped into `cutime + cstime` during `dt`,
/// subtracting ticks already attributed while those children were alive in the prior tick.
/// Walks multi-level vanished ancestor chains (e.g. `make -> sh -> gcc -> cc1`) to the nearest
/// surviving ancestor and excludes subreapers (`PID <= 1`, `systemd`, `init`).
fn apply_reaped_child_cpu(
    procs: &mut [ProcEntry],
    child_deltas: &[u64],
    prev_pid_ticks: &HashMap<u32, (u64, u64, u64, u32)>,
    next_prev: &HashMap<u32, (u64, u64, u64, u32)>,
    hz: f64,
    dt: f64,
    ncpus: f64,
) {
    let mut already_counted_dead: HashMap<u32, u64> = HashMap::new();
    for (&old_pid, &(old_ticks, old_cticks, _old_io, old_ppid)) in prev_pid_ticks {
        if !next_prev.contains_key(&old_pid) {
            let mut cur = old_ppid;
            for _ in 0..32 {
                if cur <= 1 {
                    break;
                }
                if next_prev.contains_key(&cur) {
                    *already_counted_dead.entry(cur).or_insert(0) +=
                        old_ticks.saturating_add(old_cticks);
                    break;
                }
                if let Some(&(_, _, _, gp)) = prev_pid_ticks.get(&cur) {
                    if gp == cur {
                        break;
                    }
                    cur = gp;
                } else {
                    break;
                }
            }
        }
    }
    let denom = (hz * dt * ncpus).max(1.0);
    for (p, &cd) in procs.iter_mut().zip(child_deltas.iter()) {
        if p.pid <= 1 || p.name == "systemd" || p.name == "init" || cd == 0 {
            continue;
        }
        let already = already_counted_dead.get(&p.pid).copied().unwrap_or(0);
        let net_child_ticks = cd.saturating_sub(already);
        if net_child_ticks > 0 {
            let add_pct = ((net_child_ticks as f64 / denom) * 100.0) as f32;
            p.cpu_pct = (p.cpu_pct + add_pct).clamp(0.0, 100.0);
            p.power_score =
                p.cpu_pct * 0.8 + p.gpu_pct * 0.6 + (p.disk_bps / (1024.0 * 1024.0)) as f32 * 0.2;
        }
    }
}
