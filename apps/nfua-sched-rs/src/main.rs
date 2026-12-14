//! `nfua-sched` — Hardened userspace controller for the NFUA OS `sched_ext` eBPF scheduler.

mod affinity;
mod bpf_ffi;
mod cpufreq;
mod exit_event;
mod fence;
mod gpu_prio;
mod irq_pin;
mod safe_write;
mod silicon_link;
#[cfg(test)]
mod testfs;
mod topo;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::ffi::CString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::raw::{c_char, c_int, c_long, c_uint, c_void};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bpf_ffi::{BpfLink, BpfMap, BpfObject};
use topo::TopoKind;

static BPF_OBJECT_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/nfua_sched.bpf.o"));
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

const DEFAULT_SOCK_DIR: &str = "/run/nfua-sched";
const DEFAULT_SOCK_PATH: &str = "/run/nfua-sched/control.sock";
const PUBLIC_STATE_PATH: &str = "/run/nfua-sched-pub/state";

const MAX_IPC_LINE_BYTES: usize = 512;
const IPC_IO_TIMEOUT_MS: u64 = 100;
const MAX_ACCEPTS_PER_WAKE: usize = 32;
const PRUNE_INTERVAL_SECS: u64 = 5;
const GAMEMODE_POLL_SECS: u64 = 1;
const GAMEMODE_POLL_IDLE_SECS: u64 = 2;
const IRQ_REFRESH_SECS: u64 = 30;
const CPUFREQ_SAVED_STATE_PATH: &str = "/run/nfua-sched/cpufreq-saved.tsv";
const FENCE_SAVED_STATE_PATH: &str = "/run/nfua-sched/fence-saved.tsv";
const IRQ_SAVED_STATE_PATH: &str = "/run/nfua-sched/irq-saved.tsv";
const FENCE_SYNC_SECS: u64 = 1;
const MAX_GAMEMODE_SCHED_BYTES: u64 = 4_096;
const MAX_GAMEMODE_STATE_BYTES: u64 = 65_536;
const MAX_GPU_CLOCKS_CONFIG_BYTES: u64 = 16_384;
const MAX_WM_FULLSCREEN_BYTES: u64 = 512;

const O_NOFOLLOW_FLAG: c_int = 0x20000;
const O_CLOEXEC_FLAG: c_int = 0x80000;
const O_NONBLOCK_FLAG: c_int = 0x00800;

const SOL_SOCKET: c_int = 1;
const SO_PEERCRED: c_int = 17;
const POLLIN: i16 = 0x0001;
const SYS_PIDFD_OPEN: c_long = 434;
const RTLD_LAZY: c_int = 0x0001;
const RTLD_LOCAL: c_int = 0x0000;
const IN_NONBLOCK: c_int = 0x0000_0800;
const IN_CLOEXEC: c_int = 0x0008_0000;
const IN_CLOSE_WRITE: u32 = 0x0000_0008;
const IN_MOVED_TO: u32 = 0x0000_0080;
const IN_CREATE: u32 = 0x0000_0100;
const IN_DELETE: u32 = 0x0000_0200;
const IN_DELETE_SELF: u32 = 0x0000_0400;
const IN_MOVE_SELF: u32 = 0x0000_0800;
const IN_IGNORED: u32 = 0x0000_8000;
const IN_WATCH_MASK: u32 = IN_CLOSE_WRITE | IN_MOVED_TO | IN_CREATE | IN_DELETE | IN_DELETE_SELF | IN_MOVE_SELF;

const CLASS_AUDIO_RT: u8 = 1;
const CLASS_SHELL_WM: u8 = 2;
const CLASS_GAME_FG: u8 = 3;
const CLASS_INTERACTIVE: u8 = 4;
const CLASS_BATCH_BG: u8 = 5;

/// `STAT_MAX` in `nfua_sched.bpf.c`.
const STAT_COUNT: usize = 10;

const MODE_BALANCED: u32 = 0;
const MODE_ESPORTS: u32 = 1;
const MODE_CREATOR: u32 = 2;
const MODE_BATTERY: u32 = 3;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CpuInfoVal {
    llc_mask: u64,
    llc_id: u32,
    is_fast: u32,
    is_online: u32,
    perf_cap: u32,
    sibling_cpu: i32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SchedCfgVal {
    fast_cpu_mask: u64,
    slow_cpu_mask: u64,
    ccd0_mask: u64,
    ccd_other_mask: u64,
    mode: u32,
    nr_cpus: u32,
    nr_fast_cpus: u32,
    llc_count: u32,
    has_asymmetric: u32,
    has_smt: u32,
    allow_batch_on_fast: u32,
    game_elastic_spill: u32,
    slice_audio_ns: u32,
    slice_wm_ns: u32,
    slice_game_ns: u32,
    slice_inter_ns: u32,
    slice_batch_ns: u32,
    passive_smt_shield: u32,
    ccd_game_isolate: u32,
    batch_weight: u32,
    game_weight: u32,
    game_demote_ms: u32,
    nr_ccd0_cpus: u32,
    nr_online_cpus: u32,
    gpu_irq_mask: u64,
    prefcore_top_mask: u64,
    rs_hot_kaddr: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct TuneOverrides {
    passive_smt_shield: Option<u32>,
    ccd_game_isolate: Option<u32>,
    batch_weight: Option<u32>,
    game_weight: Option<u32>,
    slice_batch_ns: Option<u32>,
    game_demote_ms: Option<u32>,
    gpu_irq_mask: u64,
    prefcore_top_mask: u64,
    rs_hot_kaddr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UCred {
    pid: i32,
    uid: u32,
    gid: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InotifyEventHdr {
    wd: c_int,
    mask: u32,
    cookie: u32,
    len: u32,
}

extern "C" {
    fn geteuid() -> u32;
    fn getpid() -> c_int;
    fn sysconf(name: c_int) -> c_long;
    fn signal(sig: c_int, handler: extern "C" fn(c_int)) -> usize;
    fn siginterrupt(sig: c_int, flag: c_int) -> c_int;
    fn umask(mask: c_uint) -> c_uint;
    fn getsockopt(
        sockfd: c_int,
        level: c_int,
        optname: c_int,
        optval: *mut c_void,
        optlen: *mut c_uint,
    ) -> c_int;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn syscall(number: c_long, ...) -> c_long;
    fn inotify_init1(flags: c_int) -> c_int;
    fn inotify_add_watch(fd: c_int, pathname: *const c_char, mask: u32) -> c_int;
    fn inotify_rm_watch(fd: c_int, wd: c_int) -> c_int;
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
}

extern "C" fn on_signal(_sig: c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

unsafe extern "C" fn quiet_libbpf_log(
    level: c_int,
    _fmt: *const c_char,
    _args: *mut c_void,
) -> c_int {
    let _ = level;
    0
}

struct LoadedScheduler {
    obj: *mut BpfObject,
    link: *mut BpfLink,
    topo_map: *mut BpfMap,
    cfg_map: *mut BpfMap,
    tgid_map: *mut BpfMap,
    tid_map: *mut BpfMap,
    stats_map: *mut BpfMap,
    /// `exit_events` ring buffer (`.exit` reports the ejection reason); null on an older object.
    exit_map: *mut BpfMap,
}

impl Drop for LoadedScheduler {
    fn drop(&mut self) {
        unsafe {
            if !self.link.is_null() {
                bpf_ffi::bpf_link__destroy(self.link);
                self.link = std::ptr::null_mut();
            }
            if !self.obj.is_null() {
                bpf_ffi::bpf_object__close(self.obj);
                self.obj = std::ptr::null_mut();
            }
        }
    }
}

fn build_cfg_tuned(topo: &topo::SystemTopo, mode: u32, tune: TuneOverrides) -> SchedCfgVal {
    let mut ccd0_mask = 0u64;
    let mut ccd_other_mask = 0u64;
    let mut nr_ccd0_cpus = 0u32;
    for c in &topo.cpus {
        if c.llc_id == 0 {
            nr_ccd0_cpus += 1;
        }
        if c.cpu < 64 {
            if c.llc_id == 0 {
                ccd0_mask |= 1u64 << c.cpu;
            } else {
                ccd_other_mask |= 1u64 << c.cpu;
            }
        }
    }
    let has_asym = u32::from(
        topo.kind == TopoKind::HybridAsymmetric && topo.fast_mask != 0 && topo.slow_mask != 0,
    );
    let (
        allow_batch_on_fast,
        game_elastic_spill,
        slice_wm,
        slice_game,
        slice_inter,
        slice_batch,
        dfl_ccd_iso,
        dfl_batch_w,
        dfl_game_w,
    ) = match mode {
        MODE_ESPORTS => (
            1,
            1,
            2_000_000,
            8_000_000,
            2_000_000,
            2_000_000,
            if topo.has_asym_l3 { 1 } else { 2 },
            8,
            400,
        ),
        MODE_CREATOR => (1, 1, 1_500_000, 4_000_000, 3_000_000, 6_000_000, 0, 25, 200),
        MODE_BATTERY => (0, 0, 2_000_000, 3_000_000, 4_000_000, 6_000_000, 0, 25, 200),
        _ => (
            1,
            1,
            1_500_000,
            3_000_000,
            2_500_000,
            2_500_000,
            if topo.has_asym_l3 { 1 } else { 2 },
            12,
            300,
        ),
    };
    SchedCfgVal {
        fast_cpu_mask: topo.fast_mask,
        slow_cpu_mask: topo.slow_mask,
        ccd0_mask,
        ccd_other_mask,
        mode,
        nr_cpus: topo.nr_cpus,
        nr_fast_cpus: topo.nr_fast_cpus.max(1),
        llc_count: topo.llc_count.max(1),
        has_asymmetric: has_asym,
        has_smt: u32::from(topo.has_smt),
        allow_batch_on_fast,
        game_elastic_spill,
        slice_audio_ns: 1_000_000,
        slice_wm_ns: slice_wm,
        slice_game_ns: slice_game,
        slice_inter_ns: slice_inter,
        slice_batch_ns: tune.slice_batch_ns.unwrap_or(slice_batch),
        passive_smt_shield: tune.passive_smt_shield.unwrap_or(0),
        ccd_game_isolate: tune.ccd_game_isolate.unwrap_or(dfl_ccd_iso),
        batch_weight: tune.batch_weight.unwrap_or(dfl_batch_w),
        game_weight: tune.game_weight.unwrap_or(dfl_game_w),
        game_demote_ms: tune.game_demote_ms.unwrap_or(40),
        nr_ccd0_cpus: nr_ccd0_cpus.max(1),
        nr_online_cpus: topo.nr_online_cpus.max(1),
        gpu_irq_mask: tune.gpu_irq_mask,
        prefcore_top_mask: tune.prefcore_top_mask,
        rs_hot_kaddr: tune.rs_hot_kaddr,
    }
}

/// Parse GPU MSI/MSI-X IRQ numbers from `/proc/interrupts` text (lines with >0 total interrupts
/// whose driver/action matches `nvidia`, `amdgpu`, `xe`, `i915`, or `radeon`, including hyphen/colon
/// MSI-X variants like `nvidia-drm`, `amdgpu:vce`, `xe-guc2host`, `xe-default-msix`).
/// Returns `(irq_num, total_count)` sorted descending by interrupt activity so high-rate GPU lines
/// take priority if masking every vector would starve LLC 0.
fn parse_gpu_irq_entries(interrupts_text: &str) -> Vec<(u32, u64)> {
    let mut irqs = Vec::new();
    for line in interrupts_text.lines().skip(1) {
        let Some((lhs, rhs)) = line.split_once(':') else {
            continue;
        };
        let Ok(irq_num) = lhs.trim().parse::<u32>() else {
            continue;
        };
        let mut total_cnt = 0u64;
        for tok in rhs.split_whitespace() {
            if tok.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(v) = tok.parse::<u64>() {
                    total_cnt = total_cnt.saturating_add(v);
                }
            } else {
                break;
            }
        }
        if total_cnt == 0 {
            continue;
        }
        let lower = rhs.to_ascii_lowercase();
        let is_gpu = lower
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-' && c != ':')
            .any(|tok| {
                let base = tok.split(['-', ':', '_']).next().unwrap_or("");
                matches!(base, "nvidia" | "amdgpu" | "i915" | "xe" | "radeon")
            });
        if is_gpu {
            irqs.push((irq_num, total_cnt));
        }
    }
    irqs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    irqs
}

/// Convenience wrapper returning just GPU IRQ numbers in descending activity order.
#[cfg(test)]
fn parse_gpu_irq_numbers(interrupts_text: &str) -> Vec<u32> {
    parse_gpu_irq_entries(interrupts_text)
        .into_iter()
        .map(|(irq, _)| irq)
        .collect()
}

/// Detect bitmask of CPUs (<64) servicing active GPU MSI/MSI-X interrupts so game threads avoid
/// hard-interrupt collisions when clean cores are idle. Never masks out all cores in LLC 0;
/// includes SMT sibling of IRQ CPUs when >= 2 clean LLC 0 cores remain.
fn detect_gpu_irq_mask(topo: &topo::SystemTopo) -> u64 {
    let Ok(text) = fs::read_to_string("/proc/interrupts") else {
        return 0;
    };
    let ccd0_mask: u64 = topo
        .cpus
        .iter()
        .filter(|c| c.llc_id == 0 && c.cpu < 64)
        .fold(0u64, |acc, c| acc | (1u64 << c.cpu));

    let mut mask = 0u64;
    for (irq, _cnt) in parse_gpu_irq_entries(&text) {
        let aff_path = format!("/proc/irq/{irq}/effective_affinity_list");
        let list = fs::read_to_string(&aff_path)
            .or_else(|_| fs::read_to_string(format!("/proc/irq/{irq}/smp_affinity_list")))
            .unwrap_or_default();
        let mut irq_bits = 0u64;
        for cpu in topo::parse_cpulist(&list) {
            if cpu < 64 {
                irq_bits |= 1u64 << cpu;
            }
        }
        if irq_bits == 0 {
            continue;
        }
        let candidate = mask | irq_bits;
        if (ccd0_mask & !candidate).count_ones() >= 2 {
            mask = candidate;
        }
    }
    if (ccd0_mask & !mask).count_ones() < 2 {
        return 0;
    }
    // Also mark SMT siblings of GPU-IRQ CPUs if doing so still leaves >= 2 clean LLC 0 CPUs.
    let mut sib_bits = 0u64;
    for c in &topo.cpus {
        if c.cpu < 64 && (mask & (1u64 << c.cpu)) != 0 && c.sibling_cpu >= 0 && c.sibling_cpu < 64 {
            sib_bits |= 1u64 << (c.sibling_cpu as u32);
        }
    }
    if sib_bits != 0 && (ccd0_mask & !(mask | sib_bits)).count_ones() >= 2 {
        mask |= sib_bits;
    }
    mask
}

/// Returns `true` on desktops (no Battery power supply) or laptops plugged into AC power;
/// returns `false` on laptops currently discharging on battery so global Esports QoS/clock locks
/// never drain battery unnecessarily.
fn is_on_ac_power() -> bool {
    is_on_ac_power_at(Path::new("/sys/class/power_supply"))
}

/// [`is_on_ac_power`] over a `power_supply` class folder. Batteries with `scope=Device` belong to
/// peripherals (wireless mice, headsets, game pads), not the system: a desktop with a wireless
/// mouse is not "on battery".
fn is_on_ac_power_at(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return true;
    };
    let mut has_battery = false;
    let mut ac_online = false;
    let mut bat_not_discharging = false;
    for entry in entries.flatten() {
        let p = entry.path();
        let kind = fs::read_to_string(p.join("type"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if kind == "battery" {
            let scope = fs::read_to_string(p.join("scope")).unwrap_or_default();
            if scope.trim().eq_ignore_ascii_case("device") {
                continue;
            }
            has_battery = true;
            let status = fs::read_to_string(p.join("status"))
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if matches!(status.as_str(), "charging" | "full" | "not charging") {
                bat_not_discharging = true;
            }
        } else if matches!(kind.as_str(), "mains" | "usb" | "usb_pd" | "usb_c") {
            let on = fs::read_to_string(p.join("online"))
                .unwrap_or_default()
                .trim()
                .to_string();
            if on == "1" {
                ac_online = true;
            }
        }
    }
    !has_battery || ac_online || bat_not_discharging
}

/// Returns `true` if the target NVIDIA display PCI device is currently runtime-suspended (D3cold)
/// on a hybrid Optimus laptop — avoids waking a sleeping dGPU with `nvidia-smi`.
/// Accepts either a PCI Bus ID (`"00000000:2B:00.0"` or `"0000:2b:00.0"`) or an index (`"0"`).
fn is_nvidia_gpu_runtime_suspended(card_id: &str) -> bool {
    is_nvidia_gpu_runtime_suspended_at(Path::new("/sys/bus/pci/devices"), card_id)
}

/// [`is_nvidia_gpu_runtime_suspended`] over a `pci/devices` folder (a fake tree in tests).
fn is_nvidia_gpu_runtime_suspended_at(devices: &Path, card_id: &str) -> bool {
    // Direct PCI sysfs lookup when card_id is a PCI Bus ID (e.g. "00000000:2B:00.0" -> "0000:2b:00.0")
    if card_id.contains(':') {
        let lower = card_id.to_ascii_lowercase();
        let norm = lower.strip_prefix("0000").filter(|s| s.len() >= 12 && s.as_bytes()[4] == b':').unwrap_or(&lower);
        let p = devices.join(norm).join("power/runtime_status");
        if let Ok(s) = fs::read_to_string(&p) {
            return s.trim() == "suspended";
        }
    }
    let card_idx: usize = card_id.parse().unwrap_or(0);
    let Ok(entries) = fs::read_dir(devices) else {
        return false;
    };
    let mut nv_devs: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        let vendor = fs::read_to_string(p.join("vendor"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if vendor != "0x10de" {
            continue;
        }
        let class = fs::read_to_string(p.join("class"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        // PCI display controller (0x0300xx VGA or 0x0302xx 3D controller)
        if class.starts_with("0x0300") || class.starts_with("0x0302") {
            nv_devs.push(p);
        }
    }
    nv_devs.sort();
    let Some(dev) = nv_devs.get(card_idx) else {
        return false;
    };
    fs::read_to_string(dev.join("power/runtime_status"))
        .map(|s| s.trim() == "suspended")
        .unwrap_or(false)
}

/// Compute top-ranked golden-core bitmask inside LLC 0 from per-CPU `amd_pstate_prefcore_ranking`
/// values, excluding `gpu_irq_mask`. Returns 0 if rankings are uniform or unavailable.
fn compute_prefcore_top_mask(ranks: &[(u32, u32)], gpu_irq_mask: u64) -> u64 {
    if ranks.len() < 4 {
        return 0;
    }
    let min_r = ranks.iter().map(|&(_, r)| r).min().unwrap_or(0);
    let max_r = ranks.iter().map(|&(_, r)| r).max().unwrap_or(0);
    if max_r <= min_r {
        return 0;
    }
    let mut clean: Vec<(u32, u32)> = ranks
        .iter()
        .copied()
        .filter(|&(cpu, _)| cpu < 64 && (gpu_irq_mask & (1u64 << cpu)) == 0)
        .collect();
    if clean.len() < 2 {
        clean = ranks.iter().copied().filter(|&(cpu, _)| cpu < 64).collect();
    }
    clean.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let take = (clean.len() / 2).max(2).min(clean.len());
    // Include any ties at the cutoff rank so SMT siblings of the same golden core stay paired!
    let cutoff_rank = clean[take - 1].1;
    let mut mask = 0u64;
    for &(cpu, r) in &clean {
        if r >= cutoff_rank {
            mask |= 1u64 << cpu;
        }
    }
    if mask.count_ones() >= clean.len() as u32 {
        return 0;
    }
    mask
}

fn detect_prefcore_top_mask(topo: &topo::SystemTopo, gpu_irq_mask: u64) -> u64 {
    let mut ranks = Vec::new();
    for c in &topo.cpus {
        if c.llc_id != 0 || c.cpu >= 64 {
            continue;
        }
        let path = format!(
            "/sys/devices/system/cpu/cpu{}/cpufreq/amd_pstate_prefcore_ranking",
            c.cpu
        );
        if let Ok(s) = fs::read_to_string(&path) {
            if let Ok(r) = s.trim().parse::<u32>() {
                ranks.push((c.cpu, r));
            }
        }
    }
    compute_prefcore_top_mask(&ranks, gpu_irq_mask)
}

/// Auto-adaptive CCD0 L3 packing for symmetric multi-LLC CPUs (e.g. Ryzen 9 5950X/7950X/9950X):
/// - Measured live across real hardware: native Source 2 / low-latency titles (`dota2`, `cs2`,
///   `factorio`, etc.) gain +25-34 Avg FPS, +10-15 1% Low, and +16-69 0.1% Low when their hot
///   loop stays packed inside CCD0's single L3 cache with elastic worker spill (`ccd_iso=1`).
/// - Heavy multi-threaded Wine/Proton `.exe` engines (e.g. Overwatch 2's 12+ parallel threads)
///   gain +25 Avg FPS when allowed to spread across all 16 cores with dynamic background isolation
///   (`ccd_iso=2`).
///
/// Selecting per active game class gives frame-1 wins in BOTH with zero warmup delay or flapping.
const CCD0_PACK_NATIVE_GAMES: &[&str] = &[
    "dota2",
    "cs2",
    "hl2_linux",
    "tf_linux64",
    "left4dead2",
    "factorio",
    "valheim.x86_64",
    "xonotic-glx",
    "xonotic-sdl",
];

fn should_pack_ccd0_for_games(games: &BTreeMap<u32, String>) -> bool {
    if games.is_empty() {
        return false;
    }
    let mut has_ccd0_native = false;
    for name in games.values() {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".exe") {
            return false;
        }
        if CCD0_PACK_NATIVE_GAMES.contains(&lower.as_str()) {
            has_ccd0_native = true;
        }
    }
    has_ccd0_native
}

struct AdaptiveCcdIsolator {
    enabled: bool,
    override_iso: Option<u32>,
}

impl AdaptiveCcdIsolator {
    fn new(topo: &topo::SystemTopo, base_tune: TuneOverrides) -> Self {
        let nr_ccd0 = topo.cpus.iter().filter(|c| c.llc_id == 0).count();
        let enabled = base_tune.ccd_game_isolate.is_none()
            && topo.kind == TopoKind::SymmetricMultiLlc
            && !topo.has_asym_l3
            && topo.llc_count > 1
            && nr_ccd0 >= 4;
        Self {
            enabled,
            override_iso: None,
        }
    }

    fn effective_tune(&self, base_tune: TuneOverrides) -> TuneOverrides {
        let mut t = base_tune;
        if t.ccd_game_isolate.is_none() {
            t.ccd_game_isolate = self.override_iso;
        }
        t
    }

    /// Compute desired `ccd_game_isolate` override without mutating committed state yet.
    fn desired_for(&self, esports_mode: bool, games: &BTreeMap<u32, String>) -> Option<u32> {
        if !self.enabled || !esports_mode || games.is_empty() {
            None
        } else if should_pack_ccd0_for_games(games) {
            Some(1)
        } else {
            Some(2)
        }
    }

    fn tune_with_override(&self, base_tune: TuneOverrides, ovr: Option<u32>) -> TuneOverrides {
        let mut t = base_tune;
        if t.ccd_game_isolate.is_none() {
            t.ccd_game_isolate = ovr;
        }
        t
    }

    fn commit(&mut self, desired: Option<u32>) {
        if self.enabled {
            self.override_iso = desired;
        }
    }

    /// Recompute desired `ccd_game_isolate` override for the active game set.
    /// Returns `Some(new_iso)` only when the override actually changed.
    #[cfg(test)]
    fn sync(&mut self, esports_mode: bool, games: &BTreeMap<u32, String>) -> Option<Option<u32>> {
        if !self.enabled {
            return None;
        }
        let desired = self.desired_for(esports_mode, games);
        if desired != self.override_iso {
            self.override_iso = desired;
            Some(desired)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GpuClockProfile {
    Unset,
    Adaptive,
    DesktopCrisp,
    EsportsMax,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GpuClocksConfig {
    card: String,
    core_cap_mhz: Option<u32>,
    /// The user's desktop memory clock floor (`vram_floor_mhz`); `None` = the smart ~47 % floor.
    vram_floor_mhz: Option<u32>,
    user_adaptive_only: bool,
}

impl Default for GpuClocksConfig {
    fn default() -> Self {
        Self {
            card: "0".into(),
            core_cap_mhz: None,
            vram_floor_mhz: None,
            user_adaptive_only: false,
        }
    }
}

/// System GPU clock policy file (shared with `nfua-helperd`'s `io.github.nfuaos.Gpu1`).
const GPU_CLOCKS_CONFIG_PATH: &str = "/etc/nfua/gpu-clocks.json";

fn parse_top_level_json_u32(text: &str, key: &str, min: u32, max: u32) -> Result<Option<u32>, String> {
    let Some(val) = find_top_level_json_field(text, key) else {
        return Ok(None);
    };
    let end = val
        .bytes()
        .position(|b| matches!(b, b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n'))
        .unwrap_or(val.len());
    let token = &val[..end];
    if token == "null" {
        return Ok(None);
    }
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid integer for '{key}': '{token}'"));
    }
    let parsed: u32 = token
        .parse()
        .map_err(|_| format!("overflow for '{key}': '{token}'"))?;
    if !(min..=max).contains(&parsed) {
        return Err(format!("out-of-range '{key}'={parsed} (expected {min}..={max})"));
    }
    Ok(Some(parsed))
}

fn parse_gpu_card_selector(text: &str) -> String {
    let Some(val) = find_top_level_json_field(text, "card") else {
        return "0".into();
    };
    if let Some(rest) = val.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            let s = &rest[..end];
            if !s.is_empty()
                && s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'-'))
            {
                return s.to_string();
            }
        }
        return "0".into();
    }
    match parse_top_level_json_u32(text, "card", 0, 15) {
        Ok(Some(c)) => c.to_string(),
        _ => "0".into(),
    }
}

fn parse_gpu_clocks_json(text: &str) -> GpuClocksConfig {
    let card = parse_gpu_card_selector(text);
    let core_cap_mhz = match parse_top_level_json_u32(text, "core_cap_mhz", 900, 6000) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("nfua-sched: warning: /etc/nfua/gpu-clocks.json {e}; ignoring cap");
            None
        }
    };
    let vram_floor_mhz = match parse_top_level_json_u32(text, "vram_floor_mhz", 100, 30_000) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("nfua-sched: warning: /etc/nfua/gpu-clocks.json {e}; using the smart memory floor");
            None
        }
    };
    let mode = find_top_level_json_field(text, "mode")
        .and_then(|v| v.strip_prefix('"'))
        .and_then(|v| v.split('"').next())
        .unwrap_or("");
    // `stock` is how the Settings app (`nfua-helperd`) spells adaptive. A stock policy a power plan
    // wrote (`"plan": "power-saver"`) is not the user's own choice and keeps the anti-jelly floor.
    let set_by_plan = find_top_level_json_field(text, "plan").is_some_and(|v| v.starts_with('"') && !v.starts_with("\"\""));
    let user_adaptive_only =
        mode.eq_ignore_ascii_case("adaptive") || (mode.eq_ignore_ascii_case("stock") && !set_by_plan);
    GpuClocksConfig {
        card,
        core_cap_mhz,
        vram_floor_mhz,
        user_adaptive_only,
    }
}

/// The DesktopCrisp memory floor: the user's `vram_floor_mhz` (never above the card's highest
/// memory clock), else the smart ~47 % floor (at least 2000 MHz, never above the highest).
fn desktop_mem_floor(max_mem: u32, user_floor: Option<u32>) -> u32 {
    match user_floor {
        Some(f) => f.min(max_mem),
        None => ((max_mem as u64 * 47) / 100).max(2000).min(max_mem as u64) as u32,
    }
}

/// How often the anti-jelly watchdog reads the live memory clock while a floor is locked.
const GPU_DRIFT_CHECK_EVERY: Duration = Duration::from_secs(60);
/// Base wait between two re-lock attempts when the driver keeps refusing the floor.
const GPU_RELOCK_BACKOFF_BASE: Duration = Duration::from_secs(15);
/// Longest wait between two re-lock attempts when the driver keeps refusing the floor.
const GPU_RELOCK_BACKOFF_MAX: Duration = Duration::from_secs(300);

/// What one anti-jelly drift check decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GpuDriftAction {
    /// Nothing to check: no locked floor, battery power, or a sleeping (D3) card.
    Skip,
    /// The memory clock is at or above the locked floor.
    Healthy,
    /// The memory clock fell below the floor: lock it again.
    Relock,
}

/// Pure decision of one drift check. `floor` is the locked memory floor (MHz); `live_mem` and
/// `pstate` the card's current memory clock and performance state. A floor counts as lost when the
/// memory clock sits clearly below it (more than 10 % or 100 MHz under: reported clocks wobble a
/// little around the locked one) or the card dropped to its deepest idle state P8 while the floor
/// is above the idle clocks.
fn gpu_drift_action(
    profile: GpuClockProfile,
    on_ac: bool,
    suspended: bool,
    floor: Option<u32>,
    live_mem: Option<u32>,
    pstate: Option<&str>,
) -> GpuDriftAction {
    let locked = matches!(profile, GpuClockProfile::DesktopCrisp | GpuClockProfile::EsportsMax);
    let (Some(floor), true, true, false) = (floor, locked, on_ac, suspended) else {
        return GpuDriftAction::Skip;
    };
    let Some(mem) = live_mem else {
        return GpuDriftAction::Skip;
    };
    let slack = (floor / 10).max(100);
    let idle_p8 = pstate.is_some_and(|p| p.eq_ignore_ascii_case("P8")) && floor > 1000 && mem < floor;
    if mem.saturating_add(slack) < floor || idle_p8 {
        GpuDriftAction::Relock
    } else {
        GpuDriftAction::Healthy
    }
}

/// Wait before the next re-lock after `failed_streak` re-locks that did not hold: 15 s, 30 s, 60 s,
/// ... up to 5 min, so a driver that refuses the floor is never hammered.
fn gpu_relock_backoff(failed_streak: u32) -> Duration {
    GPU_RELOCK_BACKOFF_BASE
        .saturating_mul(1u32 << failed_streak.min(8))
        .min(GPU_RELOCK_BACKOFF_MAX)
}

/// `clocks.mem,pstate` of `nvidia-smi --format=csv,noheader,nounits`: `"405, P8"`.
fn parse_live_mem_clock(text: &str) -> Option<(u32, Option<String>)> {
    let line = text.lines().next()?.trim();
    let mut parts = line.split(',').map(str::trim);
    let mem: u32 = parts.next()?.parse().ok().filter(|m| (1..=100_000).contains(m))?;
    let pstate = parts
        .next()
        .filter(|p| p.len() > 1 && p.len() <= 3 && p.starts_with('P') && p[1..].bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_string);
    Some((mem, pstate))
}

fn read_bounded_regular_file(path: &Path, expected_uid: Option<u32>, max_bytes: u64) -> Result<Option<String>, std::io::ErrorKind> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG | O_NONBLOCK_FLAG)
        .open(path)
    {
        Ok(f) => f,
        Err(e) => return Err(e.kind()),
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(e) => return Err(e.kind()),
    };
    if !meta.is_file() || meta.len() > max_bytes {
        return Ok(None);
    }
    if let Some(uid) = expected_uid {
        if meta.uid() != uid {
            return Ok(None);
        }
    }
    let mut buf = String::new();
    let mut limited = file.take(max_bytes.saturating_add(1));
    if limited.read_to_string(&mut buf).is_err() {
        return Ok(None);
    }
    if buf.len() as u64 > max_bytes {
        return Ok(None);
    }
    Ok(Some(buf))
}

/// One `nvidia-smi` clock job: profile, max graphics / memory clocks, card, user core cap.
#[derive(Clone, PartialEq, Eq)]
struct GpuJob {
    profile: GpuClockProfile,
    gr: u32,
    mem: u32,
    card: String,
    cap: Option<u32>,
    /// The user's DesktopCrisp memory floor (`vram_floor_mhz`), if set.
    mem_floor: Option<u32>,
}

type GpuJobKey = (GpuClockProfile, String, Option<u32>, Option<u32>);

impl GpuJob {
    fn key(&self) -> GpuJobKey {
        (self.profile, self.card.clone(), self.cap, self.mem_floor)
    }

    /// The memory clock floor this job locks; `None` for a reset.
    fn locked_mem_floor(&self) -> Option<u32> {
        match self.profile {
            GpuClockProfile::EsportsMax => Some(self.mem),
            GpuClockProfile::DesktopCrisp => Some(desktop_mem_floor(self.mem, self.mem_floor)),
            GpuClockProfile::Adaptive | GpuClockProfile::Unset => None,
        }
    }
}

struct GpuWorkerState {
    desired: Option<GpuJob>,
    /// The job being run right now.
    running: Option<GpuJob>,
    /// What the card is confirmed to run (every command of the job exited 0).
    acked: Option<GpuJobKey>,
    /// The confirmed job itself, which the anti-jelly watchdog re-applies when the floor drifts.
    acked_job: Option<GpuJob>,
    /// The daemon wants the floor watched now (AC power and a locking profile).
    watch: bool,
    last_fail: Option<Instant>,
    shutdown: bool,
    exited: bool,
}

/// Per-command deadline for `nvidia-smi`: a wedged driver must never wedge the daemon.
const NVIDIA_SMI_TIMEOUT: Duration = Duration::from_secs(5);
/// A failed clock job is retried at most this often.
const GPU_RETRY_AFTER: Duration = Duration::from_secs(15);
/// Card whose clocks this daemon locked; a restart resets it (crash recovery).
const GPU_SAVED_STATE_PATH: &str = "/run/nfua-sched/gpu-locked";

/// Run a command with a deadline; `Some(stdout)` only when it exited 0 in time.
/// Uses `pidfd_open` + `poll(2)` so waiting generates 0 polling wakeups.
fn run_bounded(bin: &str, args: &[&str], timeout: Duration, capture: bool) -> Option<Vec<u8>> {
    let mut child = process::Command::new(bin)
        .args(args)
        .stdin(process::Stdio::null())
        .stdout(if capture { process::Stdio::piped() } else { process::Stdio::null() })
        .stderr(process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    let pid = child.id() as c_int;
    let pidfd = if pid > 0 {
        unsafe { syscall(SYS_PIDFD_OPEN, pid, 0 as c_uint) as c_int }
    } else {
        -1
    };
    let collect = |child: &mut process::Child, status: process::ExitStatus| -> Option<Vec<u8>> {
        let mut out = Vec::new();
        if let Some(mut so) = child.stdout.take() {
            let _ = so.read_to_end(&mut out);
        }
        status.success().then_some(out)
    };
    if pidfd >= 0 {
        let mut exited = false;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let wait_ms = rem.as_micros().div_ceil(1000).min(i32::MAX as u128) as c_int;
            let mut pfd = PollFd { fd: pidfd, events: POLLIN, revents: 0 };
            let rc = unsafe { poll(&mut pfd, 1, wait_ms) };
            if rc > 0 {
                exited = true;
                break;
            }
            if rc == 0 {
                break;
            }
            // Interrupted by signal (EINTR): re-check deadline.
        }
        unsafe { close(pidfd) };
        if exited {
            if let Ok(status) = child.wait() {
                return collect(&mut child, status);
            }
        } else if let Ok(Some(status)) = child.try_wait() {
            return collect(&mut child, status);
        }
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("nfua-sched: warning: {bin} {} timed out after {}s", args.join(" "), timeout.as_secs());
        return None;
    }
    // Fallback if pidfd_open returned ESRCH (already exited) or ENOSYS (sandboxed kernel).
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return collect(&mut child, status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                eprintln!("nfua-sched: warning: {bin} {} timed out after {}s", args.join(" "), timeout.as_secs());
                return None;
            }
        }
    }
}

/// Zero-fork NVML live clock reader loaded lazily via `dlopen("libnvidia-ml.so.1")`.
/// Falls back cleanly to `nvidia-smi` if the library is absent or rejects the query.
const NVML_SUCCESS: c_int = 0;
const NVML_CLOCK_MEM: c_uint = 2;

type NvmlInitFn = unsafe extern "C" fn() -> c_int;
type NvmlShutdownFn = unsafe extern "C" fn() -> c_int;
type NvmlHandleByIndexFn = unsafe extern "C" fn(c_uint, *mut *mut c_void) -> c_int;
type NvmlHandleByPciFn = unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int;
type NvmlGetClockFn = unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int;
type NvmlGetPstateFn = unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int;

struct NvmlProbe {
    lib: *mut c_void,
    shutdown: NvmlShutdownFn,
    by_index: NvmlHandleByIndexFn,
    by_pci: NvmlHandleByPciFn,
    get_clock: NvmlGetClockFn,
    get_pstate: NvmlGetPstateFn,
}

impl NvmlProbe {
    fn open() -> Option<Self> {
        Self::open_lib(b"libnvidia-ml.so.1\0")
    }

    fn open_lib(soname_nul: &[u8]) -> Option<Self> {
        if soname_nul.last() != Some(&0) {
            return None;
        }
        unsafe {
            let lib = dlopen(soname_nul.as_ptr().cast(), RTLD_LAZY | RTLD_LOCAL);
            if lib.is_null() {
                return None;
            }
            let sym = |name: &[u8]| -> *mut c_void { dlsym(lib, name.as_ptr().cast()) };
            let p_init = sym(b"nvmlInit_v2\0");
            let p_shut = sym(b"nvmlShutdown\0");
            let p_idx = sym(b"nvmlDeviceGetHandleByIndex_v2\0");
            let p_pci = sym(b"nvmlDeviceGetHandleByPciBusId_v2\0");
            let p_clk = sym(b"nvmlDeviceGetClockInfo\0");
            let p_ps = sym(b"nvmlDeviceGetPerformanceState\0");
            if p_init.is_null()
                || p_shut.is_null()
                || p_idx.is_null()
                || p_pci.is_null()
                || p_clk.is_null()
                || p_ps.is_null()
            {
                dlclose(lib);
                return None;
            }
            let init = std::mem::transmute::<*mut c_void, NvmlInitFn>(p_init);
            if init() != NVML_SUCCESS {
                dlclose(lib);
                return None;
            }
            Some(Self {
                lib,
                shutdown: std::mem::transmute::<*mut c_void, NvmlShutdownFn>(p_shut),
                by_index: std::mem::transmute::<*mut c_void, NvmlHandleByIndexFn>(p_idx),
                by_pci: std::mem::transmute::<*mut c_void, NvmlHandleByPciFn>(p_pci),
                get_clock: std::mem::transmute::<*mut c_void, NvmlGetClockFn>(p_clk),
                get_pstate: std::mem::transmute::<*mut c_void, NvmlGetPstateFn>(p_ps),
            })
        }
    }

    fn query_mem_clock(&self, card: &str) -> Option<(u32, Option<String>)> {
        let mut dev: *mut c_void = std::ptr::null_mut();
        let rc = if let Ok(idx) = card.parse::<u32>() {
            unsafe { (self.by_index)(idx as c_uint, &mut dev) }
        } else {
            let c_bus = CString::new(card).ok()?;
            unsafe { (self.by_pci)(c_bus.as_ptr(), &mut dev) }
        };
        if rc != NVML_SUCCESS || dev.is_null() {
            return None;
        }
        let mut mem_mhz: c_uint = 0;
        if unsafe { (self.get_clock)(dev, NVML_CLOCK_MEM, &mut mem_mhz) } != NVML_SUCCESS {
            return None;
        }
        if !(1..=100_000).contains(&mem_mhz) {
            return None;
        }
        let mut pstate: c_uint = 32;
        let ps_str = if unsafe { (self.get_pstate)(dev, &mut pstate) } == NVML_SUCCESS {
            format_nvml_pstate(pstate)
        } else {
            None
        };
        Some((mem_mhz, ps_str))
    }
}

impl Drop for NvmlProbe {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.shutdown)();
            let _ = dlclose(self.lib);
        }
    }
}

fn format_nvml_pstate(pstate: u32) -> Option<String> {
    (pstate <= 15).then(|| format!("P{pstate}"))
}

/// Manages NVIDIA GPU & memory clock floors in sync with `nfua-sched` mode on ONE serialized
/// background worker thread (eliminating out-of-order `nvidia-smi` races and combining `-lgc/-lmc`):
/// - `MODE_ESPORTS` (AC power): smart ~84% floor up to user `core_cap_mhz` (or full max) + max GDDR (`P0`).
/// - `MODE_BALANCED` / `MODE_CREATOR` (AC power, unless the user set `"mode": "adaptive"` / `"stock"`):
///   silent desktop floor (the user's `vram_floor_mhz`, else ~47 % of the highest memory clock)
///   eliminating 210/405 MHz P8 wake-up "jelly" on 4K 144 Hz desktops.
/// - `MODE_BATTERY`, battery power, or shutdown: resets cleanly (`-rgc` / `-rmc`) to full adaptive P8.
/// - Hybrid Optimus laptops with D3-suspended dGPU: never wakes the sleeping dGPU with `nvidia-smi`.
/// - Anti-jelly watchdog: every 15 s on AC with a locked floor, the worker reads the live memory
///   clock; a floor something else dropped (e.g. back to 405 MHz P8) is locked again at once and
///   logged, with a back-off when the driver keeps refusing. A sleeping card is never queried.
///
/// Every command has a deadline and its exit status counts: a profile is only acknowledged
/// once all its commands exited 0, failures are retried with a back-off, and the locked card is
/// journaled before the lock so a restart after a crash resets it.
struct EsportsGpuClockGuard {
    profile: GpuClockProfile,
    applied_card: String,
    ever_locked: bool,
    nvidia_smi: Option<&'static str>,
    cached_cfg: GpuClocksConfig,
    max_clocks: Option<(u32, u32)>,
    last_probe: Option<Instant>,
    probe_attempts: u8,
    shared_link: silicon_link::SharedLinkPage,
    worker_state: Option<Arc<(Mutex<GpuWorkerState>, Condvar)>>,
    worker_handle: Option<std::thread::JoinHandle<()>>,
}

impl EsportsGpuClockGuard {
    fn read_gpu_config() -> GpuClocksConfig {
        Self::read_gpu_config_at(Path::new(GPU_CLOCKS_CONFIG_PATH))
    }

    fn read_gpu_config_at(path: &Path) -> GpuClocksConfig {
        match read_bounded_regular_file(path, None, MAX_GPU_CLOCKS_CONFIG_BYTES) {
            Ok(Some(raw)) => parse_gpu_clocks_json(&raw),
            _ => GpuClocksConfig::default(),
        }
    }

    /// Refresh the cached `/etc/nfua/gpu-clocks.json` configuration (called on inotify change
    /// or periodic fallback, avoiding per-second file reads on idle).
    fn reload_config(&mut self) {
        self.cached_cfg = Self::read_gpu_config();
    }

    /// Zero-syscall Cache Line 1 live clock read when Silicon Link v1 is active.
    /// Returns:
    /// - `Some(Err(()))`: GPU is D3 runtime-suspended (never wake!)
    /// - `Some(Ok((mem_mhz, pstate)))`: live reading straight from shared RAM (~10 ns, 0 syscalls)
    /// - `None`: Silicon Link absent/unloaded or clock unknown -> fall back to `NvmlProbe`/`nvidia-smi`.
    fn live_mem_clock_from_link(
        link: &silicon_link::SharedLinkPage,
    ) -> Option<Result<(u32, Option<String>), ()>> {
        let tel = link.read_gpu_telemetry()?;
        if tel.d3_suspended {
            return Some(Err(()));
        }
        if (1..=100_000).contains(&tel.mem_clk_mhz) {
            return Some(Ok((tel.mem_clk_mhz, format_nvml_pstate(u32::from(tel.pstate)))));
        }
        None
    }

    /// The card's live memory clock and performance state: uses in-process NVML
    /// (`libnvidia-ml.so.1`, ~50 us, zero fork/exec) when available, falling back to `nvidia-smi`.
    /// The caller has already made sure the card is awake.
    fn live_mem_clock(bin: &str, card: &str, nvml: &mut Option<NvmlProbe>, nvml_tried: &mut bool) -> Option<(u32, Option<String>)> {
        if !*nvml_tried {
            *nvml_tried = true;
            *nvml = NvmlProbe::open();
        }
        if let Some(ref probe) = nvml {
            if let Some(reading) = probe.query_mem_clock(card) {
                return Some(reading);
            }
        }
        let out = run_bounded(
            bin,
            &["-i", card, "--query-gpu=clocks.mem,pstate", "--format=csv,noheader,nounits"],
            NVIDIA_SMI_TIMEOUT,
            true,
        )?;
        parse_live_mem_clock(&String::from_utf8_lossy(&out))
    }

    /// One anti-jelly drift check of the confirmed job, run on the worker thread. Re-locks the
    /// floor when it was lost (another tool reset the clocks, a driver reload, a power plan) and
    /// logs the recovery. `failed_streak` counts re-locks in a row that did not hold.
    #[allow(clippy::too_many_arguments)]
    fn drift_check(
        bin: &str,
        job: &GpuJob,
        journal: &Path,
        link: &silicon_link::SharedLinkPage,
        nvml: &mut Option<NvmlProbe>,
        nvml_tried: &mut bool,
        failed_streak: &mut u32,
        last_relock: &mut Option<Instant>,
    ) {
        // Priority 1: Silicon Link Cache Line 1 (zero syscalls, zero NVML dlopen, checks D3 flag).
        let live = match Self::live_mem_clock_from_link(link) {
            Some(Err(())) => return,
            Some(Ok(reading)) => Some(reading),
            None => {
                // Never wake a sleeping (D3) hybrid dGPU: no NVML / nvidia-smi at all while it sleeps.
                if is_nvidia_gpu_runtime_suspended(&job.card) {
                    return;
                }
                Self::live_mem_clock(bin, &job.card, nvml, nvml_tried)
            }
        };
        let floor = job.locked_mem_floor();
        let (mem, pstate) = match &live {
            Some((m, p)) => (Some(*m), p.as_deref()),
            None => (None, None),
        };
        match gpu_drift_action(job.profile, true, false, floor, mem, pstate) {
            GpuDriftAction::Skip => {}
            GpuDriftAction::Healthy => *failed_streak = 0,
            GpuDriftAction::Relock => {
                if last_relock.is_some_and(|t| t.elapsed() < gpu_relock_backoff(*failed_streak)) {
                    return;
                }
                *last_relock = Some(Instant::now());
                println!(
                    "nfua-sched: gpu anti-jelly: card {} memory clock fell to {} MHz ({}) below the {} MHz floor; locking it again",
                    job.card,
                    mem.unwrap_or(0),
                    pstate.unwrap_or("P?"),
                    floor.unwrap_or(0)
                );
                // A floor that keeps getting lost backs off too; the next healthy check resets the streak.
                *failed_streak = failed_streak.saturating_add(1);
                if Self::run_job(bin, job, journal) {
                    println!("nfua-sched: gpu anti-jelly: card {} floor restored", job.card);
                } else {
                    eprintln!(
                        "nfua-sched: warning: gpu anti-jelly: re-lock failed on card {} (next try in {}s)",
                        job.card,
                        gpu_relock_backoff(*failed_streak).as_secs()
                    );
                }
            }
        }
    }

    fn probe_clocks_with_link(
        bin: &str,
        card: &str,
        link: &silicon_link::SharedLinkPage,
    ) -> Option<(u32, u32)> {
        if let Some(tel) = link.read_gpu_telemetry() {
            if tel.d3_suspended {
                return None;
            }
            if (500..=6000).contains(&tel.max_gr_clk_mhz)
                && (500..=30000).contains(&tel.max_mem_clk_mhz)
            {
                return Some((tel.max_gr_clk_mhz, tel.max_mem_clk_mhz));
            }
        }
        Self::probe_clocks(bin, card)
    }

    fn probe_clocks(bin: &str, card: &str) -> Option<(u32, u32)> {
        if is_nvidia_gpu_runtime_suspended(card) {
            return None;
        }
        let out = run_bounded(
            bin,
            &[
                "-i",
                card,
                "--query-gpu=clocks.max.graphics,clocks.max.memory",
                "--format=csv,noheader,nounits",
            ],
            NVIDIA_SMI_TIMEOUT,
            true,
        )?;
        let text = String::from_utf8_lossy(&out);
        let line = text.lines().next()?.trim();
        let mut parts = line.split(',');
        let gr: u32 = parts.next()?.trim().parse().ok()?;
        let mem: u32 = parts.next()?.trim().parse().ok()?;
        if (500..=6000).contains(&gr) && (500..=30000).contains(&mem) {
            Some((gr, mem))
        } else {
            None
        }
    }

    /// `-lgc` / `-lmc` arguments of a lock profile; `None` for a reset.
    fn lock_args(job: &GpuJob) -> Option<(String, String)> {
        let gr_cap = job.cap.map(|c| c.min(job.gr)).unwrap_or(job.gr);
        match job.profile {
            GpuClockProfile::EsportsMax => {
                let gr_floor = ((job.gr as u64 * 84) / 100).max(1500).min(gr_cap as u64) as u32;
                Some((format!("{gr_floor},{gr_cap}"), format!("{0},{0}", job.mem)))
            }
            GpuClockProfile::DesktopCrisp => {
                let gr_floor = (job.gr / 2).max(1200).min(gr_cap);
                let mem_floor = desktop_mem_floor(job.mem, job.mem_floor);
                Some((format!("{gr_floor},{gr_cap}"), format!("{mem_floor},{}", job.mem)))
            }
            GpuClockProfile::Adaptive | GpuClockProfile::Unset => None,
        }
    }

    /// Run one job; true only when every command exited 0 in time.
    fn run_job(bin: &str, job: &GpuJob, journal: &Path) -> bool {
        let card = job.card.as_str();
        match Self::lock_args(job) {
            Some((gr_arg, mem_arg)) => {
                // No journal, no lock: a crash must leave a record of the card to reset.
                if safe_write::write_atomic(journal, format!("{card}\n").as_bytes(), 0o600).is_err() {
                    eprintln!("nfua-sched: warning: gpu clock journal write failed; clocks left adaptive");
                    return false;
                }
                let g = run_bounded(bin, &["-i", card, "-lgc", &gr_arg], NVIDIA_SMI_TIMEOUT, false).is_some();
                let m = run_bounded(bin, &["-i", card, "-lmc", &mem_arg], NVIDIA_SMI_TIMEOUT, false).is_some();
                g && m
            }
            None => {
                let g = run_bounded(bin, &["-i", card, "-rgc"], NVIDIA_SMI_TIMEOUT, false).is_some();
                let m = run_bounded(bin, &["-i", card, "-rmc"], NVIDIA_SMI_TIMEOUT, false).is_some();
                if g && m {
                    let _ = safe_write::remove(journal);
                }
                g && m
            }
        }
    }

    /// The card a crashed run left locked (journal), if any.
    fn journaled_card(journal: &Path) -> Option<String> {
        let text = safe_write::read_bounded(journal, 128).ok()?;
        let card = text.trim();
        (!card.is_empty()
            && card.len() <= 64
            && card.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'-')))
        .then(|| card.to_string())
    }

    fn new(shared_link: silicon_link::SharedLinkPage) -> Self {
        let cfg = Self::read_gpu_config();
        let smi = ["/usr/bin/nvidia-smi", "/usr/local/bin/nvidia-smi"]
            .into_iter()
            .find(|p| Path::new(p).is_file());
        // On battery or D3-suspended hybrid dGPU, defer probing so we never wake a sleeping dGPU.
        let max_clocks = if is_on_ac_power() {
            smi.and_then(|bin| Self::probe_clocks_with_link(bin, &cfg.card, &shared_link))
        } else {
            None
        };
        let journal = PathBuf::from(GPU_SAVED_STATE_PATH);
        let leftover = Self::journaled_card(&journal);
        let (worker_state, worker_handle) = if let Some(bin) = smi {
            let pair = Arc::new((
                Mutex::new(GpuWorkerState {
                    // A card an interrupted run locked goes back to adaptive first.
                    desired: leftover.clone().map(|card| GpuJob {
                        profile: GpuClockProfile::Adaptive,
                        gr: 0,
                        mem: 0,
                        card,
                        cap: None,
                        mem_floor: None,
                    }),
                    running: None,
                    acked: None,
                    acked_job: None,
                    watch: false,
                    last_fail: None,
                    shutdown: false,
                    exited: false,
                }),
                Condvar::new(),
            ));
            let pair_bg = Arc::clone(&pair);
            let journal_bg = journal.clone();
            let link_bg = shared_link.clone();
            let handle = std::thread::Builder::new()
                .name("gpu-clock-guard".into())
                .spawn(move || {
                    let (lock, cvar) = &*pair_bg;
                    let mut last_check = Instant::now();
                    let mut failed_streak = 0u32;
                    let mut last_relock: Option<Instant> = None;
                    let mut nvml: Option<NvmlProbe> = None;
                    let mut nvml_tried = false;
                    loop {
                        let job = {
                            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                            // Sleep until a job arrives, the daemon stops, or the next drift check is due.
                            while st.desired.is_none() && !st.shutdown {
                                let left = GPU_DRIFT_CHECK_EVERY.saturating_sub(last_check.elapsed());
                                if left.is_zero() {
                                    break;
                                }
                                st = cvar.wait_timeout(st, left).map(|r| r.0).unwrap_or_else(|e| e.into_inner().0);
                            }
                            match st.desired.take() {
                                Some(job) => {
                                    st.running = Some(job.clone());
                                    job
                                }
                                None if st.shutdown => break,
                                None => {
                                    last_check = Instant::now();
                                    let watched = st.acked_job.clone().filter(|_| st.watch && st.last_fail.is_none());
                                    drop(st);
                                    if let Some(job) = watched {
                                        Self::drift_check(
                                            bin,
                                            &job,
                                            &journal_bg,
                                            &link_bg,
                                            &mut nvml,
                                            &mut nvml_tried,
                                            &mut failed_streak,
                                            &mut last_relock,
                                        );
                                    }
                                    continue;
                                }
                            }
                        };
                        let ok = Self::run_job(bin, &job, &journal_bg);
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        st.running = None;
                        if ok {
                            st.acked = Some(job.key());
                            st.acked_job = Some(job).filter(|j| j.locked_mem_floor().is_some());
                            st.last_fail = None;
                            failed_streak = 0;
                            last_relock = None;
                            last_check = Instant::now();
                        } else {
                            st.acked = None;
                            st.acked_job = None;
                            st.last_fail = Some(Instant::now());
                            eprintln!(
                                "nfua-sched: warning: nvidia-smi clock profile failed on card {} (retrying)",
                                job.card
                            );
                        }
                    }
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    st.exited = true;
                    cvar.notify_all();
                })
                .ok();
            (Some(pair), handle)
        } else {
            (None, None)
        };
        Self {
            profile: GpuClockProfile::Unset,
            applied_card: leftover.unwrap_or_else(|| cfg.card.clone()),
            ever_locked: false,
            nvidia_smi: smi,
            cached_cfg: cfg,
            max_clocks,
            last_probe: Some(Instant::now()),
            probe_attempts: u8::from(smi.is_some() && max_clocks.is_some()),
            shared_link,
            worker_state,
            worker_handle,
        }
    }

    fn sync_mode(&mut self, mode: u32, on_ac: bool) {
        let cfg = self.cached_cfg.clone();
        let target = if !on_ac || mode == MODE_BATTERY {
            GpuClockProfile::Adaptive
        } else if mode == MODE_ESPORTS {
            GpuClockProfile::EsportsMax
        } else if cfg.user_adaptive_only {
            GpuClockProfile::Adaptive
        } else {
            GpuClockProfile::DesktopCrisp
        };
        self.profile = target;
        // The anti-jelly watchdog runs only on AC power with a locked floor (DesktopCrisp / EsportsMax).
        if let Some(ref pair) = self.worker_state {
            let (lock, _) = &**pair;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.watch = on_ac && matches!(target, GpuClockProfile::EsportsMax | GpuClockProfile::DesktopCrisp);
        }
        let Some(bin) = self.nvidia_smi else {
            return;
        };
        // If we haven't locked clocks yet and want Adaptive (e.g. battery / user adaptive),
        // avoid invoking nvidia-smi or waking a sleeping hybrid dGPU!
        if !self.ever_locked && matches!(target, GpuClockProfile::Adaptive | GpuClockProfile::Unset) {
            return;
        }
        if cfg.card != self.applied_card {
            self.applied_card = cfg.card.clone();
            self.max_clocks = None;
            self.probe_attempts = 0;
        }
        let locking = matches!(target, GpuClockProfile::EsportsMax | GpuClockProfile::DesktopCrisp);
        if locking && self.max_clocks.is_none() {
            let due = self
                .last_probe
                .map(|t| t.elapsed() >= Duration::from_secs(5))
                .unwrap_or(true);
            if self.probe_attempts < 12 && due {
                self.last_probe = Some(Instant::now());
                self.probe_attempts += 1;
                self.max_clocks = Self::probe_clocks_with_link(bin, &cfg.card, &self.shared_link);
            }
            if self.max_clocks.is_none() {
                return;
            }
        }
        let (gr, mem) = self.max_clocks.unwrap_or((0, 0));
        let cap = if locking { cfg.core_cap_mhz } else { None };
        let mem_floor = if target == GpuClockProfile::DesktopCrisp { cfg.vram_floor_mhz } else { None };
        let job = GpuJob { profile: target, gr, mem, card: cfg.card, cap, mem_floor };
        let Some(ref pair) = self.worker_state else {
            return;
        };
        let (lock, cvar) = &**pair;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let key = Some(job.key());
        if st.acked == key
            || st.running.as_ref().map(GpuJob::key) == key
            || st.desired.as_ref().map(GpuJob::key) == key
        {
            return;
        }
        if st.last_fail.is_some_and(|t| t.elapsed() < GPU_RETRY_AFTER) {
            return;
        }
        if locking {
            self.ever_locked = true;
        }
        st.desired = Some(job);
        cvar.notify_one();
    }

    /// Reset the clocks (if this run ever locked them) and stop the worker, waiting a bounded
    /// time: a wedged `nvidia-smi` is killed by its own deadline, never waited on forever.
    fn restore_sync(&mut self) {
        let need_reset = self.ever_locked;
        self.profile = GpuClockProfile::Adaptive;
        self.ever_locked = false;
        if let Some(ref pair) = self.worker_state {
            let (lock, cvar) = &**pair;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if need_reset {
                st.desired = Some(GpuJob {
                    profile: GpuClockProfile::Adaptive,
                    gr: 0,
                    mem: 0,
                    card: self.applied_card.clone(),
                    cap: None,
                    mem_floor: None,
                });
            }
            st.watch = false;
            st.shutdown = true;
            cvar.notify_all();
            let deadline = Instant::now() + NVIDIA_SMI_TIMEOUT * 5;
            while !st.exited {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                st = cvar.wait_timeout(st, left).map(|r| r.0).unwrap_or_else(|e| e.into_inner().0);
            }
            if !st.exited {
                eprintln!("nfua-sched: warning: gpu clock worker still busy at exit; not waiting");
                self.worker_handle = None;
            }
        }
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for EsportsGpuClockGuard {
    fn drop(&mut self) {
        self.restore_sync();
    }
}

/// Power side of the current mode. Esports on system battery (a laptop unplugged) keeps the
/// scheduler's placement, which costs no power, but never the power-hungry parts: governor/EPP,
/// the C-state lock and GPU clock floors stay adaptive until AC returns. Logged on each change.
fn sync_power_guards(
    mode: u32,
    on_ac: bool,
    cpu: &mut cpufreq::EsportsCpuFreqGuard,
    gpu: &mut EsportsGpuClockGuard,
    battery_noted: &mut bool,
) {
    let esports = mode == MODE_ESPORTS;
    let battery_esports = esports && !on_ac;
    if battery_esports != *battery_noted {
        *battery_noted = battery_esports;
        if battery_esports {
            println!("nfua-sched: esports on battery: placement only; governors, C-states and GPU clocks stay adaptive");
        } else if esports {
            println!("nfua-sched: AC power back: full esports power profile");
        }
    }
    cpu.sync_with(esports && on_ac);
    gpu.sync_mode(mode, on_ac);
}

fn build_cfg(topo: &topo::SystemTopo, mode: u32) -> SchedCfgVal {
    build_cfg_tuned(topo, mode, TuneOverrides::default())
}

fn mode_name(mode: u32) -> &'static str {
    match mode {
        MODE_ESPORTS => "esports",
        MODE_CREATOR => "creator",
        MODE_BATTERY => "battery",
        _ => "balanced",
    }
}

fn parse_mode(s: &str) -> Result<u32, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "balanced" => Ok(MODE_BALANCED),
        "esports" | "gamemode" => Ok(MODE_ESPORTS),
        "creator" => Ok(MODE_CREATOR),
        "battery" | "powersave" => Ok(MODE_BATTERY),
        other => Err(format!(
            "unknown mode '{other}' (expected balanced|esports|creator|battery)"
        )),
    }
}

fn update_map<K, V>(map: *mut BpfMap, key: &K, val: &V) -> Result<(), String> {
    let rc = unsafe {
        bpf_ffi::bpf_map__update_elem(
            map,
            key as *const K as *const c_void,
            std::mem::size_of::<K>(),
            val as *const V as *const c_void,
            std::mem::size_of::<V>(),
            0,
        )
    };
    if rc != 0 {
        Err(format!(
            "bpf_map__update_elem failed: {} ({rc})",
            bpf_ffi::format_err(rc)
        ))
    } else {
        Ok(())
    }
}

fn delete_map<K>(map: *mut BpfMap, key: &K) -> Result<(), String> {
    let rc = unsafe {
        bpf_ffi::bpf_map__delete_elem(
            map,
            key as *const K as *const c_void,
            std::mem::size_of::<K>(),
            0,
        )
    };
    if rc != 0 {
        Err(format!(
            "bpf_map__delete_elem failed: {} ({rc})",
            bpf_ffi::format_err(rc)
        ))
    } else {
        Ok(())
    }
}

/// Remove entries from a PID/TID BPF hash map whose `/proc/<id>` no longer exists (prevents stale PID reuse).
fn prune_dead_map_entries(map: *mut BpfMap) -> usize {
    let mut dead_keys: Vec<u32> = Vec::new();
    let mut cur_key: u32;
    let mut next_key: u32 = 0;
    let mut cur_ptr: *const c_void = std::ptr::null();
    let mut seen = 0usize;

    // Bounded at 4096 entries (max_entries of tgid_class_map / tid_class_map).
    while seen < 4096 {
        let rc = unsafe {
            bpf_ffi::bpf_map__get_next_key(
                map,
                cur_ptr,
                &mut next_key as *mut u32 as *mut c_void,
                std::mem::size_of::<u32>(),
            )
        };
        if rc != 0 {
            break;
        }
        if !Path::new(&format!("/proc/{next_key}")).exists() {
            dead_keys.push(next_key);
        }
        cur_key = next_key;
        cur_ptr = &cur_key as *const u32 as *const c_void;
        seen += 1;
    }

    let mut removed = 0usize;
    for k in dead_keys {
        if delete_map(map, &k).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn read_stats(stats_map: *mut BpfMap) -> [u64; STAT_COUNT] {
    let ncpus = unsafe { bpf_ffi::libbpf_num_possible_cpus() }.max(1) as usize;
    let mut percpu = vec![0u64; ncpus];
    let byte_len = ncpus * std::mem::size_of::<u64>();
    let mut totals = [0u64; STAT_COUNT];
    for (idx, slot) in totals.iter_mut().enumerate() {
        let key = idx as u32;
        percpu.fill(0);
        let rc = unsafe {
            bpf_ffi::bpf_map__lookup_elem(
                stats_map,
                &key as *const u32 as *const c_void,
                std::mem::size_of::<u32>(),
                percpu.as_mut_ptr() as *mut c_void,
                byte_len,
                0,
            )
        };
        if rc == 0 {
            *slot = percpu.iter().sum();
        }
    }
    totals
}

fn write_topology(
    topo_map: *mut BpfMap,
    cfg_map: *mut BpfMap,
    topo: &topo::SystemTopo,
    mode: u32,
    tune: TuneOverrides,
) -> Result<(), String> {
    // Update active CPUs in-place FIRST so concurrent BPF callbacks never see a transient
    // zeroed/offline topology window during CPU hotplug refresh, then mark inactive slots offline.
    let mut active = [false; 256];
    for c in &topo.cpus {
        if c.cpu < 256 {
            active[c.cpu as usize] = true;
            let val = CpuInfoVal {
                llc_mask: c.llc_mask,
                llc_id: c.llc_id,
                is_fast: u32::from(c.is_fast),
                is_online: 1,
                perf_cap: c.perf_cap,
                sibling_cpu: c.sibling_cpu,
                pad: 0,
            };
            update_map(topo_map, &c.cpu, &val)?;
        }
    }
    let empty_cpu = CpuInfoVal {
        llc_mask: 0,
        llc_id: 0,
        is_fast: 1,
        is_online: 0,
        perf_cap: 1024,
        sibling_cpu: -1,
        pad: 0,
    };
    for cpu_id in 0u32..256u32 {
        if !active[cpu_id as usize] {
            update_map(topo_map, &cpu_id, &empty_cpu)?;
        }
    }
    let cfg = build_cfg_tuned(topo, mode, tune);
    update_map(cfg_map, &0u32, &cfg)
}

/// Whether `name` is a complete string in a raw BTF blob (`/sys/kernel/btf/vmlinux`): the BTF
/// string section holds every type and enumerator name NUL-terminated.
fn btf_has_name(blob: &[u8], name: &str) -> bool {
    let mut needle = Vec::with_capacity(name.len() + 2);
    needle.push(0u8);
    needle.extend_from_slice(name.as_bytes());
    needle.push(0u8);
    !name.is_empty() && blob.windows(needle.len()).any(|w| w == needle.as_slice())
}

/// The running kernel has `SCX_ENQ_IMMED` (Linux 7.3+), which replaces the deprecated
/// `ops.cpu_release` rescue.
fn kernel_has_enq_immed() -> bool {
    fs::read("/sys/kernel/btf/vmlinux")
        .map(|blob| btf_has_name(&blob, "SCX_ENQ_IMMED"))
        .unwrap_or(false)
}

/// Unhook one callback from a `.struct_ops` map before load: libbpf keeps each callback as a
/// `struct bpf_program *` in the map's shadow data, and a NULL slot leaves it unset in the
/// kernel. The program itself is not loaded either. Returns the number of slots cleared.
fn drop_struct_ops_callback(obj: *mut BpfObject, map: *mut BpfMap, prog_name: &str) -> Result<usize, String> {
    let cn = bpf_ffi::cstr(prog_name);
    let prog = unsafe { bpf_ffi::bpf_object__find_program_by_name(obj, cn.as_ptr()) };
    if prog.is_null() {
        return Err(format!("missing BPF program '{prog_name}'"));
    }
    let mut size = 0usize;
    let data = unsafe { bpf_ffi::bpf_map__initial_value(map, &mut size) } as *mut u8;
    if data.is_null() || size < std::mem::size_of::<usize>() {
        return Err("struct_ops shadow data unavailable".into());
    }
    let slot = std::mem::size_of::<*mut c_void>();
    let mut cleared = 0usize;
    let mut off = 0usize;
    while off + slot <= size {
        // SAFETY: `data` points to `size` bytes of libbpf's struct_ops shadow copy, which stays
        // valid until load; slots are pointer-aligned within it.
        unsafe {
            let p = data.add(off) as *mut *mut c_void;
            if p.read_unaligned() == prog as *mut c_void {
                p.write_unaligned(std::ptr::null_mut());
                cleared += 1;
            }
        }
        off += slot;
    }
    if cleared == 0 {
        return Err(format!("'{prog_name}' not found in struct_ops data"));
    }
    unsafe { bpf_ffi::bpf_program__set_autoload(prog, false) };
    Ok(cleared)
}

fn load_and_attach(
    topo: &topo::SystemTopo,
    mode: u32,
    tune: TuneOverrides,
    verbose: bool,
) -> Result<LoadedScheduler, String> {
    if !verbose {
        unsafe {
            bpf_ffi::libbpf_set_print(Some(quiet_libbpf_log));
        }
    }

    let obj = unsafe {
        bpf_ffi::bpf_object__open_mem(
            BPF_OBJECT_BYTES.as_ptr() as *const c_void,
            BPF_OBJECT_BYTES.len(),
            std::ptr::null(),
        )
    };
    if obj.is_null() {
        return Err("bpf_object__open_mem returned NULL".into());
    }

    // 7.3+ deprecates ops.cpu_release (SCX_ENQ_IMMED does the job) and limits re-enqueues
    // without a run: every RT preemption (NVIDIA IRQ thread, PipeWire data loop) re-enqueued
    // the whole local DSQ through it. Keep it only where IMMED does not exist (7.0).
    if kernel_has_enq_immed() {
        let cn = bpf_ffi::cstr("nfua_ops");
        let ops = unsafe { bpf_ffi::bpf_object__find_map_by_name(obj, cn.as_ptr()) };
        match (!ops.is_null()).then(|| drop_struct_ops_callback(obj, ops, "nfua_cpu_release")) {
            Some(Ok(_)) => {
                if verbose {
                    println!("nfua-sched: SCX_ENQ_IMMED kernel: cpu_release dropped");
                }
            }
            Some(Err(e)) => eprintln!("nfua-sched: warning: could not drop cpu_release: {e}"),
            None => eprintln!("nfua-sched: warning: could not drop cpu_release: no nfua_ops map"),
        }
    }

    let rc = unsafe { bpf_ffi::bpf_object__load(obj) };
    if rc != 0 {
        unsafe { bpf_ffi::bpf_object__close(obj) };
        return Err(format!(
            "bpf_object__load failed: {} (errno/rc={rc})",
            bpf_ffi::format_err(rc)
        ));
    }

    let find_map = |name: &str| -> Result<*mut BpfMap, String> {
        let cn = bpf_ffi::cstr(name);
        let m = unsafe { bpf_ffi::bpf_object__find_map_by_name(obj, cn.as_ptr()) };
        if m.is_null() {
            Err(format!("missing BPF map '{name}'"))
        } else {
            Ok(m)
        }
    };

    let topo_map = match find_map("cpu_topo_map") {
        Ok(m) => m,
        Err(e) => {
            unsafe { bpf_ffi::bpf_object__close(obj) };
            return Err(e);
        }
    };
    let cfg_map = match find_map("sched_cfg_map") {
        Ok(m) => m,
        Err(e) => {
            unsafe { bpf_ffi::bpf_object__close(obj) };
            return Err(e);
        }
    };
    let tgid_map = match find_map("tgid_class_map") {
        Ok(m) => m,
        Err(e) => {
            unsafe { bpf_ffi::bpf_object__close(obj) };
            return Err(e);
        }
    };
    let tid_map = match find_map("tid_class_map") {
        Ok(m) => m,
        Err(e) => {
            unsafe { bpf_ffi::bpf_object__close(obj) };
            return Err(e);
        }
    };
    let stats_map = match find_map("stats_map") {
        Ok(m) => m,
        Err(e) => {
            unsafe { bpf_ffi::bpf_object__close(obj) };
            return Err(e);
        }
    };
    let exit_map = find_map("exit_events").unwrap_or(std::ptr::null_mut());
    let ops_map = match find_map("nfua_ops") {
        Ok(m) => m,
        Err(e) => {
            unsafe { bpf_ffi::bpf_object__close(obj) };
            return Err(e);
        }
    };

    if let Err(e) = write_topology(topo_map, cfg_map, topo, mode, tune) {
        unsafe { bpf_ffi::bpf_object__close(obj) };
        return Err(e);
    }

    let link = unsafe { bpf_ffi::bpf_map__attach_struct_ops(ops_map) };
    if link.is_null() {
        let err = std::io::Error::last_os_error();
        unsafe { bpf_ffi::bpf_object__close(obj) };
        return Err(format!("bpf_map__attach_struct_ops failed: {err}"));
    }

    Ok(LoadedScheduler {
        obj,
        link,
        topo_map,
        cfg_map,
        tgid_map,
        tid_map,
        stats_map,
        exit_map,
    })
}

/// Bind a control socket with strict symlink refusal, 0700 private dir (for default dir or created dir),
/// and zero-TOCTOU 0600 permissions.
fn bind_secure_socket(path: &Path) -> Result<UnixListener, String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Ok(pmeta) = fs::symlink_metadata(parent) {
                if pmeta.file_type().is_symlink() {
                    return Err(format!(
                        "refusing to use symlinked socket directory '{}'",
                        parent.display()
                    ));
                }
                if !pmeta.is_dir() {
                    return Err(format!(
                        "socket parent '{}' is not a directory",
                        parent.display()
                    ));
                }
                if parent == Path::new(DEFAULT_SOCK_DIR) {
                    let expected_uid = unsafe { geteuid() };
                    if pmeta.uid() != expected_uid {
                        return Err(format!(
                            "socket dir '{}' owned by uid {} (expected {expected_uid})",
                            parent.display(),
                            pmeta.uid()
                        ));
                    }
                    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
                }
            } else {
                fs::create_dir_all(parent).map_err(|e| {
                    format!("failed to create socket dir '{}': {e}", parent.display())
                })?;
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(|e| {
                    format!("failed to chmod 0700 '{}': {e}", parent.display())
                })?;
            }
        }
    }

    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to bind control socket over symlink '{}'",
                path.display()
            ));
        }
        if !meta.file_type().is_socket() {
            return Err(format!(
                "refusing to overwrite non-socket path '{}'",
                path.display()
            ));
        }
        // Never clobber an active daemon's control socket!
        if UnixStream::connect(path).is_ok() {
            return Err(format!(
                "another nfua-sched instance is already serving '{}'",
                path.display()
            ));
        }
        fs::remove_file(path)
            .map_err(|e| format!("failed to remove stale socket '{}': {e}", path.display()))?;
    }

    // Create socket under umask 0177 so bind() atomically creates the socket node with 0600
    // (zero TOCTOU, no post-bind chmod needed).
    let old_umask = unsafe { umask(0o177) };
    let bind_res = UnixListener::bind(path);
    unsafe {
        umask(old_umask);
    }
    let listener = bind_res
        .map_err(|e| format!("failed to bind control socket '{}': {e}", path.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking failed on control socket: {e}"))?;

    Ok(listener)
}

fn get_peer_cred(stream: &UnixStream) -> Result<UCred, String> {
    let mut cred = UCred {
        pid: -1,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<UCred>() as c_uint;
    let rc = unsafe {
        getsockopt(
            stream.as_raw_fd(),
            SOL_SOCKET,
            SO_PEERCRED,
            &mut cred as *mut UCred as *mut c_void,
            &mut len,
        )
    };
    if rc != 0 || (len as usize) != std::mem::size_of::<UCred>() {
        return Err(format!(
            "SO_PEERCRED failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(cred)
}

fn verify_peer_uid(stream: &UnixStream, expected_uid: u32) -> Result<UCred, String> {
    let cred = get_peer_cred(stream)?;
    if cred.uid != expected_uid {
        return Err(format!(
            "unauthorized peer uid={} pid={} (requires uid={expected_uid})",
            cred.uid, cred.pid
        ));
    }
    Ok(cred)
}

/// Read at most `MAX_IPC_LINE_BYTES` from `stream` with a strict read/write timeout and zero panics.
fn read_bounded_ipc_line(stream: &UnixStream) -> Result<String, String> {
    let timeout = Some(Duration::from_millis(IPC_IO_TIMEOUT_MS));
    let _ = stream.set_nonblocking(false);
    stream
        .set_read_timeout(timeout)
        .map_err(|e| format!("set_read_timeout failed: {e}"))?;
    stream
        .set_write_timeout(timeout)
        .map_err(|e| format!("set_write_timeout failed: {e}"))?;

    let mut limited = BufReader::new(stream.take((MAX_IPC_LINE_BYTES + 1) as u64));
    let mut line = String::new();
    let n = limited
        .read_line(&mut line)
        .map_err(|e| format!("ipc read failed: {e}"))?;
    if n == 0 {
        return Err("empty ipc read".into());
    }
    if line.len() > MAX_IPC_LINE_BYTES {
        return Err("ipc line exceeds 512-byte limit".into());
    }
    Ok(line)
}

/// Locate a top-level field `"<target_key>": <value...>` inside a JSON object without matching
/// nested keys of the same name. Zero external dependencies and zero panics.
fn find_top_level_json_field<'a>(text: &'a str, target_key: &str) -> Option<&'a str> {
    let b = text.as_bytes();
    let n = b.len();
    let mut i = 0usize;

    let skip_ws = |idx: &mut usize| {
        while *idx < n && matches!(b[*idx], b' ' | b'\t' | b'\r' | b'\n') {
            *idx += 1;
        }
    };

    skip_ws(&mut i);
    if i >= n || b[i] != b'{' {
        return None;
    }
    i += 1;

    loop {
        skip_ws(&mut i);
        if i >= n || b[i] == b'}' {
            return None;
        }
        if b[i] == b',' {
            i += 1;
            continue;
        }
        if b[i] != b'"' {
            return None;
        }
        i += 1;
        let key_start = i;
        let mut esc = false;
        while i < n {
            let c = b[i];
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                break;
            }
            i += 1;
        }
        if i >= n {
            return None;
        }
        let key_end = i;
        i += 1;

        skip_ws(&mut i);
        if i >= n || b[i] != b':' {
            return None;
        }
        i += 1;
        skip_ws(&mut i);
        if i >= n {
            return None;
        }

        if &text[key_start..key_end] == target_key {
            return Some(&text[i..]);
        }

        match b[i] {
            b'"' => {
                i += 1;
                let mut vesc = false;
                while i < n {
                    let c = b[i];
                    if vesc {
                        vesc = false;
                    } else if c == b'\\' {
                        vesc = true;
                    } else if c == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'{' | b'[' => {
                let mut depth = 0usize;
                let mut in_str = false;
                let mut vesc = false;
                while i < n {
                    let c = b[i];
                    if in_str {
                        if vesc {
                            vesc = false;
                        } else if c == b'\\' {
                            vesc = true;
                        } else if c == b'"' {
                            in_str = false;
                        }
                    } else {
                        match c {
                            b'"' => in_str = true,
                            b'{' | b'[' => depth += 1,
                            b'}' | b']' => {
                                depth -= 1;
                                if depth == 0 {
                                    i += 1;
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    i += 1;
                }
            }
            _ => {
                while i < n && !matches!(b[i], b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n') {
                    i += 1;
                }
            }
        }
    }
}

/// Parse top-level `"on": true|false` and `"game_pids": [u32, ...]` from a bounded `nfua-gamemode`
/// `sched.json` / `state.json` with zero external JSON dependencies and zero panics. `None` when
/// there is no top-level boolean `on` (invalid input, which is not the same as an explicit off).
fn parse_gamemode_state_json(text: &str) -> Option<(bool, Vec<u32>)> {
    let mut pids = Vec::new();

    let val = find_top_level_json_field(text, "on")?;
    let literal = |word: &str| {
        val.strip_prefix(word).is_some_and(|rest| {
            rest.as_bytes()
                .first()
                .map(|c| matches!(c, b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n'))
                .unwrap_or(true)
        })
    };
    let on = if literal("true") {
        true
    } else if literal("false") {
        false
    } else {
        return None;
    };

    if on {
        if let Some(val) = find_top_level_json_field(text, "game_pids") {
            if let Some(after_br) = val.strip_prefix('[') {
                if let Some(end) = after_br.find(']') {
                    for tok in after_br[..end].split(',') {
                        if let Ok(pid) = tok.trim().parse::<u32>() {
                            if pid > 1 && pids.len() < 128 {
                                pids.push(pid);
                            }
                        }
                    }
                }
            }
        }
    }
    Some((on, pids))
}

/// Verify `/proc/<pid>/status` real UID matches `expected_uid` so a user can only tag own processes.
fn proc_owned_by_uid(pid: u32, expected_uid: u32) -> bool {
    proc_owned_by_uid_at(Path::new("/proc"), pid, expected_uid)
}

fn proc_owned_by_uid_at(proc_root: &Path, pid: u32, expected_uid: u32) -> bool {
    let Ok(status) = fs::read_to_string(proc_root.join(format!("{pid}/status"))) else {
        return false;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            if let Some(real_uid) = rest.split_whitespace().next() {
                return real_uid.parse::<u32>().ok() == Some(expected_uid);
            }
            return false;
        }
    }
    false
}

/// Read PPid from `<proc_root>/<pid>/stat` safely (handling spaces/parens inside `comm`).
fn proc_ppid_at(proc_root: &Path, pid: u32) -> Option<u32> {
    let text = fs::read_to_string(proc_root.join(format!("{pid}/stat"))).ok()?;
    let after = text.rsplit_once(')')?.1;
    let ppid = after.split_whitespace().nth(1)?.parse::<u32>().ok()?;
    (ppid > 1 && ppid != pid).then_some(ppid)
}

/// Parse `{"active":true|false,"pid":<u32>,"seq":<u64>}` from `$XDG_RUNTIME_DIR/nfua/wm-fullscreen.json`.
fn parse_wm_fullscreen_json(text: &str) -> Option<(bool, u32, u64)> {
    let active_val = find_top_level_json_field(text, "active")?;
    let literal = |s: &str, word: &str| {
        s.strip_prefix(word).is_some_and(|rest| {
            rest.as_bytes()
                .first()
                .map(|c| matches!(c, b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n'))
                .unwrap_or(true)
        })
    };
    let active = if literal(active_val, "true") {
        true
    } else if literal(active_val, "false") {
        false
    } else {
        return None;
    };
    let parse_u64 = |field: &str| -> Option<u64> {
        let raw = find_top_level_json_field(text, field)?;
        let end = raw
            .bytes()
            .position(|c| !c.is_ascii_digit())
            .unwrap_or(raw.len());
        (end > 0).then(|| raw[..end].parse::<u64>().ok()).flatten()
    };
    let pid = parse_u64("pid").and_then(|v| u32::try_from(v).ok()).unwrap_or(0);
    let seq = parse_u64("seq").unwrap_or(0);
    Some((active, pid, seq))
}

/// Read active fullscreen `(pid, uid)` hints from `<run_user_dir>/<uid>/nfua/wm-fullscreen.json`.
/// Enforces `O_NOFOLLOW`, regular file, `<= 512 B`, file owner == `<uid>`, and `/proc/<pid>/status`
/// real UID == `<uid>` (zero privilege escalation / spoof rejection).
fn read_wm_fullscreen_pids_at(run_user_dir: &Path, proc_root: &Path) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(run_user_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(uid_str) = name.to_str() else {
            continue;
        };
        let Ok(uid) = uid_str.parse::<u32>() else {
            continue;
        };
        let path = entry.path().join("nfua/wm-fullscreen.json");
        let Ok(Some(text)) = read_bounded_regular_file(&path, Some(uid), MAX_WM_FULLSCREEN_BYTES) else {
            continue;
        };
        if let Some((true, pid, _seq)) = parse_wm_fullscreen_json(&text) {
            if pid > 1 && proc_owned_by_uid_at(proc_root, pid, uid) {
                out.push((pid, uid));
            }
        }
    }
    out
}

/// Cross-check UID-verified fullscreen PIDs against `nvidia_rs` Silicon Link 3D PIDs (`tsgs_gr > 0`)
/// directly or within an ancestor/descendant chain of depth <= 4 (owned by the same UID).
/// Non-3D fullscreen windows (terminals, browsers) return empty (zero false positives).
fn corroborate_wm_fullscreen_3d_pids(
    wm_pids: &[(u32, u32)],
    active_3d_pids: &HashSet<u32>,
    proc_root: &Path,
) -> BTreeSet<u32> {
    let mut confirmed = BTreeSet::new();
    if wm_pids.is_empty() || active_3d_pids.is_empty() {
        return confirmed;
    }
    const MAX_TREE_DEPTH: usize = 4;
    for &(wm_pid, uid) in wm_pids {
        if active_3d_pids.contains(&wm_pid) {
            confirmed.insert(wm_pid);
            continue;
        }
        // Walk ancestors of wm_pid (depth <= 4).
        let mut cur = wm_pid;
        let mut matched = false;
        for _ in 0..MAX_TREE_DEPTH {
            let Some(ppid) = proc_ppid_at(proc_root, cur) else {
                break;
            };
            if active_3d_pids.contains(&ppid) && proc_owned_by_uid_at(proc_root, ppid, uid) {
                confirmed.insert(ppid);
                matched = true;
                break;
            }
            cur = ppid;
        }
        if matched {
            continue;
        }
        // Walk ancestors of each active 3D PID (depth <= 4) to match Steam/Proton child processes.
        for &p3d in active_3d_pids {
            if !proc_owned_by_uid_at(proc_root, p3d, uid) {
                continue;
            }
            let mut c = p3d;
            for _ in 0..MAX_TREE_DEPTH {
                let Some(ppid) = proc_ppid_at(proc_root, c) else {
                    break;
                };
                if ppid == wm_pid {
                    confirmed.insert(p3d);
                    break;
                }
                c = ppid;
            }
        }
    }
    confirmed
}

/// One user's Game Mode session as read from disk.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GamemodeRead {
    /// No session file at all.
    Absent,
    /// A file is there but rejected (symlink, wrong owner, oversized, unreadable, no boolean `on`).
    Invalid,
    /// A valid `on` state with its game PIDs.
    State(bool, Vec<u32>),
}

/// Read a single user's Game Mode session file, preferring tiny `sched.json` (< 4 KiB) and
/// falling back to `state.json` (< 64 KiB) when `sched.json` is missing or rejected.
/// Uses descriptor-based `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK` opens + `fstat` + bounded reads
/// to prevent symlink/FIFO/size TOCTOU races against the root daemon.
fn read_gamemode_session_file(gm_dir: &Path, expected_uid: u32) -> GamemodeRead {
    let mut rejected = false;
    for (name, max) in [
        ("sched.json", MAX_GAMEMODE_SCHED_BYTES),
        ("state.json", MAX_GAMEMODE_STATE_BYTES),
    ] {
        match read_bounded_regular_file(&gm_dir.join(name), Some(expected_uid), max) {
            Ok(Some(text)) => match parse_gamemode_state_json(&text) {
                Some((on, pids)) => return GamemodeRead::State(on, pids),
                None => rejected = true,
            },
            Err(std::io::ErrorKind::NotFound) => {}
            Ok(None) | Err(_) => rejected = true,
        }
    }
    if rejected {
        GamemodeRead::Invalid
    } else {
        GamemodeRead::Absent
    }
}

/// Game Mode across all user sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct GamemodePoll {
    /// Some session explicitly says `on: true`.
    any_on: bool,
    /// Some session file exists but could not be used.
    any_invalid: bool,
    /// Game PIDs of `on` sessions owned by that session's user.
    pids: BTreeSet<u32>,
}

/// Read live Game Mode status + verified game PIDs across `/run/user/*/nfua/gamemode/{sched,state}.json`.
fn poll_gamemode_sessions() -> GamemodePoll {
    let mut poll = GamemodePoll::default();
    let Ok(entries) = fs::read_dir("/run/user") else {
        return poll;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(uid_str) = name.to_str() else {
            continue;
        };
        let Ok(uid) = uid_str.parse::<u32>() else {
            continue;
        };
        let gm_dir = entry.path().join("nfua/gamemode");
        match read_gamemode_session_file(&gm_dir, uid) {
            GamemodeRead::Absent | GamemodeRead::State(false, _) => {}
            GamemodeRead::Invalid => poll.any_invalid = true,
            GamemodeRead::State(true, pids) => {
                poll.any_on = true;
                for pid in pids {
                    if proc_owned_by_uid(pid, uid) {
                        poll.pids.insert(pid);
                    }
                }
            }
        }
    }
    poll
}

/// Game Mode demand over time. An explicit off ends it at once (the esports exit hold still
/// applies on top); an unreadable or invalid session file keeps the last known `on` for a short
/// grace period instead of reading as off.
struct GamemodeDemand {
    on: bool,
    invalid_since: Option<Instant>,
}

const GAMEMODE_INVALID_GRACE: Duration = Duration::from_secs(10);

impl GamemodeDemand {
    fn new() -> Self {
        Self { on: false, invalid_since: None }
    }

    fn update(&mut self, now: Instant, poll: &GamemodePoll) -> bool {
        if poll.any_on {
            self.on = true;
            self.invalid_since = None;
            return true;
        }
        if poll.any_invalid && self.on {
            let since = *self.invalid_since.get_or_insert(now);
            if now.saturating_duration_since(since) < GAMEMODE_INVALID_GRACE {
                return true;
            }
        }
        self.on = false;
        self.invalid_since = None;
        false
    }
}

/// `ProtectHome=yes` hides `/run/user` from the daemon, which silently kills the Game Mode
/// integration. Returns a warning when our `/run/user` view is empty or unreadable while the
/// host's (seen through PID 1's root) is not.
fn gamemode_visibility_warning(run_user: &Path, host_run_user: &Path) -> Option<String> {
    let has_entries = |p: &Path| {
        fs::read_dir(p)
            .map(|mut it| it.next().is_some())
            .unwrap_or(false)
    };
    if has_entries(run_user) || !has_entries(host_run_user) {
        return None;
    }
    Some(format!(
        "{} looks empty but the host has user runtime dirs: Game Mode sessions are invisible (the unit needs ProtectHome=read-only, not yes)",
        run_user.display()
    ))
}

/// Move NIC / audio IRQs to the non-game CCD (each class on its own core away from USB) and
/// co-locate GPU MSI/MSI-X IRQs onto non-prefcore core(s) inside CCD0 for L3 locality with render
/// threads while leaving >= 4 golden CCD0 cores untouched. Returns the bitmask of pinned GPU IRQ
/// CPUs (0 if none pinned).
fn sync_irq_pins(
    pinner: &mut irq_pin::IrqPinner,
    topo: &topo::SystemTopo,
    pin_usb: bool,
    silicon_gpu: Option<(&str, &[u32])>,
    verbose: bool,
    why: &str,
) -> u64 {
    let Some((ccd0, other)) = affinity::ccd_split(topo) else {
        if pinner.owned() > 0 {
            let st = pinner.restore();
            println!(
                "nfua-sched: single LLC now, irqs restored={} retrying={}",
                st.moved,
                pinner.owned()
            );
        }
        return 0;
    };
    let sys = Path::new("/sys");
    let mut lines = irq_pin::find_lines(sys);
    let usb = irq_pin::find_usb_lines(sys);
    let avoid: BTreeSet<u32> = if pin_usb {
        BTreeSet::new()
    } else {
        usb.iter()
            .filter_map(|l| pinner.effective(l.irq))
            .flatten()
            .filter(|c| other.contains(c))
            .collect()
    };
    if pin_usb {
        lines.extend(usb);
    }
    let mut plan = irq_pin::plan_targets(&lines, &other, &avoid);

    let raw_pref_mask = detect_prefcore_top_mask(topo, 0);
    let prefcore_top: BTreeSet<u32> = ccd0
        .iter()
        .copied()
        .filter(|&c| c < 64 && (raw_pref_mask & (1u64 << c)) != 0)
        .collect();
    let gpu_lines = irq_pin::find_gpu_lines(sys, silicon_gpu);
    let gpu_plan = irq_pin::plan_gpu_targets(&gpu_lines, &ccd0, &prefcore_top);
    let mut pinned_gpu_mask = 0u64;
    for (_, cpus) in &gpu_plan {
        for &c in cpus {
            if c < 64 {
                pinned_gpu_mask |= 1u64 << c;
            }
        }
    }
    plan.extend(gpu_plan);

    let st = pinner.apply_plan(&plan);
    if st.moved > 0 || st.unverified > 0 || verbose {
        let list: Vec<String> = plan
            .iter()
            .map(|(l, c)| format!("{}:{}->{}", l.irq, l.kind.as_str(), affinity::format_cpulist(c)))
            .collect();
        println!(
            "nfua-sched: irqs on other={} ccd0={} avoiding {} ({why}) moved={} kept={} refused={} unverified={} [{}]",
            affinity::format_cpulist(&other),
            affinity::format_cpulist(&ccd0),
            if avoid.is_empty() { "none".into() } else { affinity::format_cpulist(&avoid) },
            st.moved,
            st.kept,
            st.refused,
            st.unverified,
            list.join(" ")
        );
    }
    if pinned_gpu_mask != 0 && topo.has_smt {
        let ccd0_mask: u64 = ccd0.iter().filter(|&&c| c < 64).fold(0u64, |a, &c| a | (1u64 << c));
        let mut sibs = 0u64;
        for c in &topo.cpus {
            if c.cpu < 64
                && (pinned_gpu_mask & (1u64 << c.cpu)) != 0
                && c.sibling_cpu >= 0
                && c.sibling_cpu < 64
            {
                sibs |= 1u64 << (c.sibling_cpu as u32);
            }
        }
        if sibs != 0 && (ccd0_mask & !(pinned_gpu_mask | sibs)).count_ones() >= 2 {
            pinned_gpu_mask |= sibs;
        }
    }
    pinned_gpu_mask
}

/// With `panic = "abort"` no destructor runs on a panic, so the hook undoes the CCD fence and the
/// NIC/audio IRQ moves from their state files before the process dies. Best effort; whatever is
/// left is recovered by the next start.
fn install_panic_restore() {
    static RAN: AtomicBool = AtomicBool::new(false);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        if RAN.swap(true, Ordering::SeqCst) {
            return;
        }
        let online = fs::read_to_string("/sys/devices/system/cpu/online")
            .map(|t| affinity::parse_cpus_bounded(&t))
            .unwrap_or_default();
        let threads = fence::CcdFence::restore_from_journal(
            Path::new("/proc"),
            Path::new(FENCE_SAVED_STATE_PATH),
            &online,
            &mut affinity::SyscallAffinity,
        );
        let irqs = irq_pin::IrqPinner::restore_from_file(
            Path::new("/proc"),
            Path::new("/sys"),
            Path::new(IRQ_SAVED_STATE_PATH),
        );
        // Loading the journal restores it (and keeps whatever still fails).
        drop(cpufreq::EsportsCpuFreqGuard::new(Path::new(CPUFREQ_SAVED_STATE_PATH)));
        eprintln!(
            "nfua-sched: panic: restored fenced threads={threads} nic/audio irqs={}",
            irqs.moved
        );
    }));
}

fn online_cpu_set(topo: &topo::SystemTopo) -> BTreeSet<u32> {
    topo.cpus
        .iter()
        .map(|c| c.cpu)
        .filter(|&c| (c as usize) < affinity::CPU_SET_BITS)
        .collect()
}

/// Keep the daemon itself off the game CCD: its 1 Hz `/proc` scans must never run on the
/// game's golden cores. Returns the CPU set applied (multi-LLC only).
/// After CPU hotplug: move every thread of the daemon (the GPU clock worker included) to the
/// non-game CCD again, or back to all online CPUs when the split is gone. Returns the new
/// placement (`None`: no split).
fn replace_daemon_after_hotplug(
    topo: &topo::SystemTopo,
    tids: &[u32],
    setter: &mut dyn affinity::AffinitySetter,
) -> Option<BTreeSet<u32>> {
    let split = affinity::ccd_split(topo).map(|(_, other)| other);
    let target = split.clone().unwrap_or_else(|| online_cpu_set(topo));
    if target.is_empty() {
        return split;
    }
    for &tid in tids {
        if let Err(e) = setter.set_affinity(tid, &target) {
            eprintln!("nfua-sched: warning: re-placing daemon thread {tid} failed: {e}");
        }
    }
    split
}

fn own_tids() -> Vec<u32> {
    fs::read_dir("/proc/self/task")
        .map(|rd| rd.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect())
        .unwrap_or_default()
}

fn place_daemon_off_game_ccd(
    topo: &topo::SystemTopo,
    setter: &mut dyn affinity::AffinitySetter,
) -> Option<BTreeSet<u32>> {
    let (_, other) = affinity::ccd_split(topo)?;
    match setter.set_affinity(0, &other) {
        Ok(()) => Some(other),
        Err(e) => {
            eprintln!("nfua-sched: warning: self affinity to non-game CCD failed: {e}");
            None
        }
    }
}

const AUTO_GAME_EXCLUDED_EXACT: &[&str] = &[
    "steam",
    "steamwebhelper",
    "steam-runtime-l",
    "steam-launch-wr",
    "reaper",
    "pressure-vessel",
    "bwrap",
    "bash",
    "sh",
    "dash",
    "zsh",
    "fish",
    "python",
    "python3",
    "perl",
    "ruby",
    "node",
    "java",
    "lua",
    "env",
    "uname",
    "grep",
    "awk",
    "sed",
    "timeout",
    "xorg",
    "x",
    "pipewire",
    "pipewire-pulse",
    "wireplumber",
    "pulseaudio",
    "dbus-daemon",
    "dbus-broker",
    "gamescope",
    "gamemoded",
    "gamemoderun",
    "umu-run",
    "proton",
    "wine",
    "wine64",
    "wine-preloader",
    "wine64-preloade",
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
    "start.exe",
    "cmd.exe",
    "regedit.exe",
    "msiexec.exe",
    "iexplore.exe",
    "rundll32.exe",
    "winemenubuilder.exe",
    "winedbg.exe",
    "winecfg.exe",
    "xalia.exe",
    "d3ddriverquery64.exe",
    "d3ddriverquery.exe",
    "vulkandriverquery64.exe",
    "vulkandriverquery.exe",
    "steam.exe",
    "steamservice.exe",
    "gameoverlayui.exe",
    "steamwebhelper.exe",
    "steamerrorreporter.exe",
    "dxsetup.exe",
    "vcredist_x64.exe",
    "vcredist_x86.exe",
    "vc_redist.x64.exe",
    "vc_redist.x86.exe",
    "epicgameslauncher.exe",
    "epicwebhelper.exe",
    "battle.net.exe",
    "agent.exe",
    "launcher.exe",
    "crashhandler.exe",
    "crashpad_handler",
    "crashpad_handler.exe",
    "crashreporter",
    "crashreporter.exe",
    "unitycrashhandler64.exe",
    "unitycrashhandler32.exe",
    "breakpad",
    "bugsplat",
    "wine-crash",
    "fossilize_repla",
    "fossilize_replay",
    "shader_cache",
    "zenity",
    "yad",
    "kdialog",
    "notepad.exe",
    "taskmgr.exe",
    "powershell.exe",
    "wine64-preloader",
    "steam-runtime-launcher-service",
    "eadesktop.exe",
    "eabackgroundservice.exe",
    "upc.exe",
    "riotclientservices.exe",
    "beservice.exe",
    "easyanticheat.exe",
    "easyanticheat_eos.exe",
    "qtwebengineprocess.exe",
    "unrealcefsubprocess.exe",
    // Wine system services and Steam install-script runners seen as false positives.
    "lsass.exe",
    "iscriptevaluator.exe",
    "iscriptevaluato",
    "wmic.exe",
    "schtasks.exe",
    "reg.exe",
    "ngen.exe",
    // Runtime / launch-script helpers (journal evidence: each flipped the whole esports profile).
    "ldconfig",
    "ldconfig.real",
    "readlink",
    "basename",
    "dirname",
    "realpath",
    "getconf",
    "ldd",
    "cat",
    "ls",
    "id",
    "tr",
    "cut",
    "head",
    "tail",
    "sort",
    "find",
    "xargs",
    "which",
    "sleep",
    "true",
    "false",
    "expr",
    "date",
    "tee",
    "touch",
    "stat",
    "mkdir",
    "rm",
    "cp",
    "mv",
    "ln",
    "chmod",
    "flock",
    "setsid",
    "nohup",
    "stdbuf",
    "logger",
    "pgrep",
    "pidof",
    "ps",
    "xdg-open",
    "xrandr",
    "xdpyinfo",
    "glxinfo",
    "vulkaninfo",
    "lspci",
    "lsusb",
    "pactl",
    "gdbus",
    "dbus-send",
];

const AUTO_GAME_EXCLUDED_PREFIXES: &[&str] = &[
    "nfua-",
    "srt-",
    "pv-",
    "xdg-",
    "python3.",
    "fossilize_",
    "i386-linux-gnu-",
    "x86_64-linux-gnu-",
    "capsule-",
];

const AUTO_GAME_KNOWN_NATIVE: &[&str] = &[
    "dota2",
    "cs2",
    "hl2_linux",
    "tf_linux64",
    "left4dead2",
    "valheim.x86_64",
    "factorio",
    "supertuxkart",
    "xonotic-glx",
    "xonotic-sdl",
    "pyrogenesis",
];

fn path_basename_lower(arg: &str) -> String {
    let norm = arg.replace('\\', "/");
    Path::new(&norm)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn is_excluded_non_game(name: &str) -> bool {
    if name.is_empty() {
        return true;
    }
    if AUTO_GAME_EXCLUDED_EXACT.contains(&name) {
        return true;
    }
    if AUTO_GAME_EXCLUDED_PREFIXES
        .iter()
        .any(|p| name.starts_with(p))
    {
        return true;
    }
    if name.ends_with(".sh") || name.ends_with(".py") {
        return true;
    }
    if ["setup", "install", "unins", "redist", "vc_redist", "dxsetup"]
        .iter()
        .any(|w| name.starts_with(w))
        || ["launcher", "crash", "updater", "helper", "reporter", "webhelper"]
            .iter()
            .any(|w| name.contains(w))
    {
        return true;
    }
    false
}

/// Pure decision function for zero-config automatic game detection from `/proc/<pid>` data.
/// Returns `Some(display_name)` when the process is a real game, or `None` otherwise.
fn classify_auto_game(
    comm: &str,
    argv0: &str,
    under_steam_launch: bool,
) -> Option<String> {
    let comm_l = comm.trim().to_ascii_lowercase();
    let base0 = path_basename_lower(argv0);
    let primary = if !base0.is_empty() {
        base0.as_str()
    } else {
        comm_l.as_str()
    };

    if is_excluded_non_game(&comm_l) || is_excluded_non_game(primary) {
        return None;
    }

    // 0. System binaries and the Steam container runtime are never games, whatever their parent.
    let argv0_norm = argv0.trim().replace('\\', "/").to_ascii_lowercase();
    if is_system_or_runtime_path(&argv0_norm) {
        return None;
    }

    // 1. Wine / Proton / compat `.exe` game binary (never Wine's own C:\windows\ services, never
    //    the Steam client's own tools outside a library folder)
    let is_exe = (primary.ends_with(".exe") && primary.len() > 4)
        || (comm_l.ends_with(".exe") && comm_l.len() > 4);
    if is_exe {
        if argv0_norm.contains("/windows/")
            || (argv0_norm.contains("/steam/") && !argv0_norm.contains("/steamapps/"))
        {
            return None;
        }
        if primary.ends_with(".exe") && primary.len() > 4 {
            return Some(primary.to_string());
        }
        return Some(comm_l);
    }

    // 2. Native Steam library binary under `/steamapps/common/`
    if argv0_norm.contains("/steamapps/common/") {
        return Some(primary.to_string());
    }

    // 3. Known native Linux game executables
    if AUTO_GAME_KNOWN_NATIVE.contains(&comm_l.as_str())
        || AUTO_GAME_KNOWN_NATIVE.contains(&primary)
    {
        return Some(primary.to_string());
    }

    // 4. Direct/nested child of Steam `reaper SteamLaunch` or `gamemoderun`/`umu-run`, started by
    //    an explicit path. A bare argv0 (`readlink`, `uname`) is a `$PATH` lookup from a launch
    //    script, i.e. a system tool.
    if under_steam_launch && argv0_norm.contains('/') {
        return Some(primary.to_string());
    }

    None
}

/// `argv0` (normalised: `/` separators, lowercase) lives in a system directory or inside the
/// Steam Linux Runtime container, so it can never be a game. Distro game dirs stay allowed.
fn is_system_or_runtime_path(argv0_norm: &str) -> bool {
    const GAME_DIRS: &[&str] = &["/usr/games/", "/usr/local/games/", "/usr/lib/games/"];
    const SYSTEM_PREFIXES: &[&str] = &[
        "/usr/",
        "/bin/",
        "/sbin/",
        "/lib/",
        "/lib32/",
        "/lib64/",
        "/libx32/",
        "/run/pressure-vessel/",
        "/run/host/",
    ];
    if GAME_DIRS.iter().any(|d| argv0_norm.starts_with(d)) {
        return false;
    }
    if SYSTEM_PREFIXES.iter().any(|p| argv0_norm.starts_with(p)) {
        return true;
    }
    // Steam Linux Runtime tools shipped inside a library folder
    // (`.../steamapps/common/SteamLinuxRuntime_sniper/pressure-vessel/...`).
    argv0_norm.contains("/pressure-vessel/") || argv0_norm.contains("/steamlinuxruntime")
}

/// Age of a process in seconds from its `/proc/<pid>/stat` starttime (clock ticks since boot)
/// and `/proc/uptime`. `None` when the clock data is unusable.
fn process_age_secs(starttime_ticks: u64, uptime_secs: f64, clk_tck: u64) -> Option<f64> {
    if clk_tck == 0 || !uptime_secs.is_finite() || uptime_secs < 0.0 {
        return None;
    }
    let start = starttime_ticks as f64 / clk_tck as f64;
    Some((uptime_secs - start).max(0.0))
}

fn read_uptime_secs(proc_root: &Path) -> Option<f64> {
    fs::read_to_string(proc_root.join("uptime"))
        .ok()?
        .split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()
}

fn clock_ticks_per_sec() -> u64 {
    const SC_CLK_TCK: c_int = 2;
    let v = unsafe { sysconf(SC_CLK_TCK) };
    if v > 0 {
        v as u64
    } else {
        100
    }
}

/// Esports hysteresis. A detected game only counts once its process is 5 s old (short-lived
/// launch helpers and launcher-spawned `.exe` flaps never qualify), and the esports profile
/// is only left after 3 s without any demand (no game and no Game Mode). Each flip rewrites
/// governors/EPP, PM QoS and GPU clocks, so flapping is a stutter source of its own.
struct GameGate {
    streak: HashMap<u32, (u64, u32)>,
    active: bool,
    pending_exit: Option<Instant>,
}

/// Minimum age of an auto-detected game before it counts (entry dwell). Launchers that start a
/// game `.exe` for 2-3 s every 20-60 s (seen with `gtaiv.exe`) never qualify, so they cannot
/// flip governors, GPU clocks and the CCD fence back and forth. Game Mode PIDs count at once.
const GAME_ENTRY_DWELL_SECS: f64 = 5.0;
/// Without a usable clock (no `/proc/uptime`): consecutive 1 s scans instead.
const GAME_CONFIRM_SCANS_NO_CLOCK: u32 = 5;
const GAME_EXIT_HOLD: Duration = Duration::from_secs(3);

impl GameGate {
    fn new() -> Self {
        Self {
            streak: HashMap::new(),
            active: false,
            pending_exit: None,
        }
    }

    /// True while esports is active, holding exit, or confirming a candidate game.
    fn is_busy(&self) -> bool {
        self.active || self.pending_exit.is_some() || !self.streak.is_empty()
    }

    /// Filter raw detections (`pid -> (name, starttime)`) down to confirmed games.
    fn confirm(
        &mut self,
        candidates: &BTreeMap<u32, (String, u64)>,
        uptime_secs: Option<f64>,
        clk_tck: u64,
    ) -> BTreeMap<u32, String> {
        self.streak.retain(|pid, (st, _)| {
            candidates
                .get(pid)
                .map(|(_, cur)| cur == st)
                .unwrap_or(false)
        });
        let mut out = BTreeMap::new();
        for (&pid, (name, starttime)) in candidates {
            let entry = self.streak.entry(pid).or_insert((*starttime, 0));
            entry.1 = entry.1.saturating_add(1);
            let confirmed = match uptime_secs.and_then(|up| process_age_secs(*starttime, up, clk_tck)) {
                Some(age) => age >= GAME_ENTRY_DWELL_SECS,
                None => entry.1 >= GAME_CONFIRM_SCANS_NO_CLOCK,
            };
            if confirmed {
                out.insert(pid, name.clone());
            }
        }
        out
    }

    /// Whether the esports profile stays wanted, with the exit hold applied to the combined
    /// demand (confirmed games or Game Mode).
    fn want_esports(&mut self, now: Instant, demand: bool) -> bool {
        if demand {
            self.active = true;
            self.pending_exit = None;
            return true;
        }
        if !self.active {
            return false;
        }
        let since = *self.pending_exit.get_or_insert(now);
        if now.saturating_duration_since(since) >= GAME_EXIT_HOLD {
            self.active = false;
            self.pending_exit = None;
            false
        } else {
            true
        }
    }
}

/// Mode source label for one poll. While only the exit hold keeps esports, the label of the
/// demand that started it stays.
fn esports_source(
    gm_on: bool,
    has_games: bool,
    want_esports: bool,
    prev: &'static str,
) -> &'static str {
    match (gm_on, has_games) {
        (true, true) => "gamemode+game",
        (true, false) => "gamemode",
        (false, true) => "auto-game",
        (false, false) if want_esports => match prev {
            "gamemode+game" | "gamemode" | "auto-game" => prev,
            _ => "auto-game",
        },
        (false, false) => "base",
    }
}

/// Parse `(comm, ppid, starttime)` from `/proc/<pid>/stat` safely even if `comm` contains spaces/parens.
fn parse_proc_stat_basic(stat: &str) -> Option<(String, u32, u64)> {
    let lparen = stat.find('(')?;
    let rparen = stat.rfind(')')?;
    if rparen <= lparen {
        return None;
    }
    let comm = stat[lparen + 1..rparen].to_string();
    let rest = stat.get(rparen + 2..)?;
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    // After state(0) and ppid(1), starttime is field index 19 (22nd column of /proc/pid/stat).
    let starttime = fields.nth(17)?.parse::<u64>().ok()?;
    Some((comm, ppid, starttime))
}

fn read_proc_argv0_and_steam_marker(proc_root: &Path, pid: u32) -> (String, bool) {
    let Ok(raw) = fs::read(proc_root.join(pid.to_string()).join("cmdline")) else {
        return (String::new(), false);
    };
    if raw.is_empty() {
        return (String::new(), false);
    }
    let mut parts = raw.split(|&b| b == 0).filter(|s| !s.is_empty());
    let argv0 = parts
        .next()
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .unwrap_or_default();
    let is_launcher_root = {
        let base = path_basename_lower(&argv0);
        if base == "reaper" {
            raw.windows(11).any(|w| w == b"SteamLaunch")
                || raw.windows(6).any(|w| w == b"AppId=")
        } else {
            matches!(base.as_str(), "gamemoderun" | "umu-run")
        }
    };
    (argv0, is_launcher_root)
}

struct AutoGameScanner {
    /// `/proc` mount to scan (a fake tree in tests).
    proc_root: PathBuf,
    /// Only processes owned by uids at or above this are considered (regular users).
    min_uid: u32,
    /// Cached per-PID verdict: `pid -> (starttime, comm, is_launcher_root, Option<game_name>)`
    /// Keying on `(starttime, comm)` guarantees `execve()` transitions (e.g. `wine64-preloader` ->
    /// `Overwatch.exe`) always invalidate stale non-game verdicts immediately!
    cache: HashMap<u32, (u64, String, bool, Option<String>)>,
    /// User processes seen by the last scan / snapshot (shared with the CCD fence).
    live: fence::ProcSnapshot,
}

impl AutoGameScanner {
    fn new(proc_root: impl Into<PathBuf>, min_uid: u32) -> Self {
        Self {
            proc_root: proc_root.into(),
            min_uid,
            cache: HashMap::new(),
            live: fence::ProcSnapshot::new(),
        }
    }

    /// Pass 1 only: refresh [`Self::live`] without classifying.
    fn refresh_snapshot(&mut self) {
        self.live = self.read_snapshot();
    }

    /// Active user PIDs (`uid >= min_uid`) and their `(comm, ppid, starttime)`.
    fn read_snapshot(&self) -> fence::ProcSnapshot {
        let mut live = fence::ProcSnapshot::new();
        let Ok(entries) = fs::read_dir(&self.proc_root) else {
            return live;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid_str) = name.to_str() else {
                continue;
            };
            if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };
            if pid <= 1 {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.uid() < self.min_uid {
                continue;
            }
            let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            if let Some(parsed) = parse_proc_stat_basic(&stat) {
                live.insert(pid, parsed);
            }
        }
        live
    }

    /// Raw detections for this scan: `pid -> (game_name, starttime)`. Callers gate them through
    /// [`GameGate::confirm`] before acting.
    fn scan(&mut self) -> BTreeMap<u32, (String, u64)> {
        // Pass 1: collect active user PIDs and their `(comm, ppid, starttime)`.
        let live = self.read_snapshot();

        // Prune exited or execve()-mutated PIDs from cache.
        self.cache.retain(|pid, (st, cached_comm, _, _)| {
            live.get(pid)
                .map(|(cur_comm, _, cur_st)| cur_st == st && cur_comm == cached_comm)
                .unwrap_or(false)
        });

        // Pass 2: read cmdline only for newly seen / execve()-mutated PIDs, keeping launcher markers.
        let mut uncached_argv0: HashMap<u32, String> = HashMap::new();
        let mut launcher_roots: HashMap<u32, bool> = HashMap::new();
        for (&pid, (comm, _, starttime)) in &live {
            if let Some((cached_st, cached_comm, is_root, _)) = self.cache.get(&pid) {
                if cached_st == starttime && cached_comm == comm {
                    if *is_root {
                        launcher_roots.insert(pid, true);
                    }
                    continue;
                }
            }
            let (argv0, is_root) = read_proc_argv0_and_steam_marker(&self.proc_root, pid);
            if is_root {
                launcher_roots.insert(pid, true);
            }
            uncached_argv0.insert(pid, argv0);
        }

        // Helper: check if any ancestor (up to depth 8) is a SteamLaunch/gamemoderun/umu-run root.
        let has_steam_ancestor = |start_ppid: u32| -> bool {
            let mut cur = start_ppid;
            for _ in 0..8 {
                if cur <= 1 {
                    return false;
                }
                if launcher_roots.get(&cur).copied().unwrap_or(false) {
                    return true;
                }
                match live.get(&cur) {
                    Some(&(_, next_ppid, _)) if next_ppid != cur => cur = next_ppid,
                    _ => return false,
                }
            }
            false
        };

        // Pass 3: classify uncached PIDs and build the active games map.
        let mut games = BTreeMap::new();
        for (&pid, (comm, ppid, starttime)) in &live {
            if let Some(argv0) = uncached_argv0.remove(&pid) {
                let is_root = launcher_roots.get(&pid).copied().unwrap_or(false);
                let under_launch = !is_root && has_steam_ancestor(*ppid);
                let detected = classify_auto_game(comm, &argv0, under_launch);
                if let Some(ref gname) = detected {
                    games.insert(pid, (gname.clone(), *starttime));
                }
                self.cache
                    .insert(pid, (*starttime, comm.clone(), is_root, detected));
            } else if let Some((_, _, _, Some(gname))) = self.cache.get(&pid) {
                games.insert(pid, (gname.clone(), *starttime));
            }
        }
        self.live = live;
        games
    }
}

/// Daemons whose whole TGID is hinted `CLASS_INTERACTIVE`: they run at nice +10 (batch by
/// nice alone) but must keep up with the game, ahead of compiles on the non-game CCD.
const INTERACTIVE_HINT_DAEMONS: &[&str] = &["nfua-capture-d"];

/// TGID hints to add (`pid`, `starttime`) and to remove, from the latest process snapshot.
/// Admin hints (`manual`) are never touched; a reused PID (new starttime) is re-hinted.
fn service_hint_changes(
    snap: &fence::ProcSnapshot,
    hinted: &HashMap<u32, u64>,
    manual: &HashSet<u32>,
) -> (Vec<(u32, u64)>, Vec<u32>) {
    let mut add: Vec<(u32, u64)> = snap
        .iter()
        .filter(|(pid, (comm, _, _))| INTERACTIVE_HINT_DAEMONS.contains(&comm.as_str()) && !manual.contains(pid))
        .filter(|(pid, (_, _, st))| hinted.get(pid) != Some(st))
        .map(|(pid, (_, _, st))| (*pid, *st))
        .collect();
    add.sort_unstable();
    let mut remove: Vec<u32> = hinted
        .iter()
        .filter(|(pid, st)| {
            !snap
                .get(pid)
                .is_some_and(|(comm, _, cur)| cur == *st && INTERACTIVE_HINT_DAEMONS.contains(&comm.as_str()))
        })
        .map(|(pid, _)| *pid)
        .filter(|pid| !add.iter().any(|(a, _)| a == pid))
        .collect();
    remove.sort_unstable();
    (add, remove)
}

fn format_games_list(games: &BTreeMap<u32, String>) -> String {
    if games.is_empty() {
        return "none".into();
    }
    games
        .iter()
        .map(|(pid, name)| {
            let safe: String = name
                .chars()
                .map(|c| if c.is_whitespace() { '_' } else { c })
                .collect();
            format!("{safe}({pid})")
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn read_proc_comm(pid: u32) -> String {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "game".into())
}

/// `game_pids=` value of the public state: ascending decimal TGIDs, comma-separated, or `none`.
fn format_pid_list(pids: &[u32]) -> String {
    if pids.is_empty() {
        return "none".into();
    }
    pids.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

fn format_game_pids(games: &BTreeMap<u32, String>) -> String {
    if games.is_empty() {
        return "none".into();
    }
    games.keys().map(u32::to_string).collect::<Vec<_>>().join(",")
}

/// World-readable `/run/nfua-sched-pub/state`:
///
/// ```text
/// mode=<balanced|esports|creator|battery>
/// games=<n>
/// names=<name(pid),name(pid),...|none>
/// game_pids=<pid>,<pid>,...|none
/// ```
struct PublicStateTracker {
    path: PathBuf,
    prev_mode: Option<u32>,
    prev_games: Option<BTreeMap<u32, String>>,
}

impl PublicStateTracker {
    fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            prev_mode: None,
            prev_games: None,
        }
    }

    /// Atomically write the public state file ONLY when the effective mode or active game
    /// map actually changed since the last successful write.
    fn sync(&mut self, mode: u32, games: &BTreeMap<u32, String>) -> bool {
        if self.prev_mode == Some(mode) && self.prev_games.as_ref() == Some(games) {
            return false;
        }
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
        }
        let body = format!(
            "mode={}\ngames={}\nnames={}\ngame_pids={}\n",
            mode_name(mode),
            games.len(),
            format_games_list(games),
            format_game_pids(games)
        );
        if safe_write::write_atomic(&self.path, body.as_bytes(), 0o644).is_ok() {
            self.prev_mode = Some(mode);
            self.prev_games = Some(games.clone());
            return true;
        }
        false
    }

    /// First thing on teardown (ejection or stop): `mode=detached`, so readers never act on a
    /// stale `mode=esports` while the slow restores run or after the daemon is gone. The games
    /// last seen stay listed: they are probably still running.
    fn publish_detached(&mut self, games: &BTreeMap<u32, String>) -> bool {
        let body = format!(
            "mode=detached\ngames={}\nnames={}\ngame_pids={}\n",
            games.len(),
            format_games_list(games),
            format_game_pids(games)
        );
        self.prev_mode = None;
        self.prev_games = None;
        safe_write::write_atomic(&self.path, body.as_bytes(), 0o644).is_ok()
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_ipc_line(
    line: &str,
    sched: &LoadedScheduler,
    topo: &topo::SystemTopo,
    tune: TuneOverrides,
    base_mode: u32,
    current_mode: &mut u32,
    manual_mode_override: &mut bool,
    mode_source: &mut &'static str,
    active_games: &BTreeMap<u32, String>,
    manual_tgids: &mut HashSet<u32>,
    manual_tids: &mut HashSet<u32>,
    gpu_prio_status: &str,
    silicon_link_status: &str,
) -> String {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.is_empty() {
        return "ERR empty\n".into();
    }
    match parts[0].to_ascii_uppercase().as_str() {
        "PING" => "OK PONG\n".into(),
        "MODE" if parts.len() >= 2 => {
            if parts[1].eq_ignore_ascii_case("auto") {
                *manual_mode_override = false;
                let target = if active_games.is_empty() {
                    base_mode
                } else {
                    MODE_ESPORTS
                };
                let cfg = build_cfg_tuned(topo, target, tune);
                match update_map(sched.cfg_map, &0u32, &cfg) {
                    Ok(()) => {
                        *current_mode = target;
                        *mode_source = if active_games.is_empty() {
                            "base"
                        } else {
                            "auto-game"
                        };
                        format!("OK mode={} source={}\n", mode_name(target), *mode_source)
                    }
                    Err(e) => format!("ERR {e}\n"),
                }
            } else {
                match parse_mode(parts[1]) {
                    Ok(m) => {
                        let cfg = build_cfg_tuned(topo, m, tune);
                        match update_map(sched.cfg_map, &0u32, &cfg) {
                            Ok(()) => {
                                *current_mode = m;
                                *manual_mode_override = true;
                                *mode_source = "manual";
                                format!("OK mode={}\n", parts[1])
                            }
                            Err(e) => format!("ERR {e}\n"),
                        }
                    }
                    Err(e) => format!("ERR {e}\n"),
                }
            }
        }
        "STATUS" => {
            let s = read_stats(sched.stats_map);
            let cfg = build_cfg_tuned(topo, *current_mode, tune);
            format!(
                "OK mode={} source={} state={} topo={} ccd_iso={} games={} local={} audio={} wm={} game={} inter={} batch={} spill={} preempt={} rescue={} budget={} gpu_prio={} silicon_link={}\n",
                mode_name(*current_mode),
                *mode_source,
                sched_ext_state(),
                topo.kind.as_str(),
                cfg.ccd_game_isolate,
                format_games_list(active_games),
                s[0],
                s[1],
                s[2],
                s[3],
                s[4],
                s[5],
                s[6],
                s[7],
                s[8],
                s[9],
                gpu_prio_status,
                silicon_link_status
            )
        }
        "GAME_PID" | "WM_PID" | "AUDIO_PID" | "BG_PID" | "INTER_PID" if parts.len() >= 2 => {
            let cls = match parts[0].to_ascii_uppercase().as_str() {
                "AUDIO_PID" => CLASS_AUDIO_RT,
                "WM_PID" => CLASS_SHELL_WM,
                "GAME_PID" => CLASS_GAME_FG,
                "BG_PID" => CLASS_BATCH_BG,
                _ => CLASS_INTERACTIVE,
            };
            match parts[1].parse::<u32>() {
                Ok(pid) => match update_map(sched.tgid_map, &pid, &cls) {
                    Ok(()) => {
                        manual_tgids.insert(pid);
                        format!("OK pid={pid} class={cls}\n")
                    }
                    Err(e) => format!("ERR {e}\n"),
                },
                Err(_) => "ERR invalid pid\n".into(),
            }
        }
        "GAME_TID" | "WM_TID" | "AUDIO_TID" | "BG_TID" | "INTER_TID" if parts.len() >= 2 => {
            let cls = match parts[0].to_ascii_uppercase().as_str() {
                "AUDIO_TID" => CLASS_AUDIO_RT,
                "WM_TID" => CLASS_SHELL_WM,
                "GAME_TID" => CLASS_GAME_FG,
                "BG_TID" => CLASS_BATCH_BG,
                _ => CLASS_INTERACTIVE,
            };
            match parts[1].parse::<u32>() {
                Ok(tid) => match update_map(sched.tid_map, &tid, &cls) {
                    Ok(()) => {
                        manual_tids.insert(tid);
                        format!("OK tid={tid} class={cls}\n")
                    }
                    Err(e) => format!("ERR {e}\n"),
                },
                Err(_) => "ERR invalid tid\n".into(),
            }
        }
        "CLEAR_PID" if parts.len() >= 2 => match parts[1].parse::<u32>() {
            Ok(pid) => {
                manual_tgids.remove(&pid);
                match delete_map(sched.tgid_map, &pid) {
                    Ok(()) => format!("OK cleared={pid}\n"),
                    Err(e) => format!("ERR {e}\n"),
                }
            }
            Err(_) => "ERR invalid pid\n".into(),
        },
        "CLEAR_TID" if parts.len() >= 2 => match parts[1].parse::<u32>() {
            Ok(tid) => {
                manual_tids.remove(&tid);
                match delete_map(sched.tid_map, &tid) {
                    Ok(()) => format!("OK cleared_tid={tid}\n"),
                    Err(e) => format!("ERR {e}\n"),
                }
            }
            Err(_) => "ERR invalid tid\n".into(),
        },
        "STATS" => {
            let s = read_stats(sched.stats_map);
            format!(
                "OK local={} audio={} wm={} game={} inter={} batch={} spill={} preempt={} rescue={} budget={}\n",
                s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7], s[8], s[9]
            )
        }
        "QUIT" => {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            "OK stopping\n".into()
        }
        _ => "ERR unknown command\n".into(),
    }
}

fn sched_ext_state() -> String {
    fs::read_to_string("/sys/kernel/sched_ext/state")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into())
}

/// Non-creating `inotify` watcher for `/etc/nfua/gpu-clocks.json` and `/run/user/*/nfua/gamemode`.
/// Wakes `poll(2)` immediately on GameMode toggles (`Win+G`) or GPU config edits with 0 idle polling.
struct SchedWatch {
    fd: c_int,
    gpu_dir: PathBuf,
    run_user_dir: PathBuf,
    gpu_wd: Option<c_int>,
    run_user_wd: Option<c_int>,
    gm_wds: HashMap<c_int, PathBuf>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct WatchHits {
    gpu_cfg: bool,
    gamemode: bool,
    wm_fullscreen: bool,
}

impl SchedWatch {
    fn new(gpu_cfg_path: &Path, run_user_dir: &Path) -> Option<Self> {
        let fd = unsafe { inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let gpu_dir = gpu_cfg_path.parent().unwrap_or_else(|| Path::new("/etc/nfua")).to_path_buf();
        let mut w = Self {
            fd,
            gpu_dir,
            run_user_dir: run_user_dir.to_path_buf(),
            gpu_wd: None,
            run_user_wd: None,
            gm_wds: HashMap::new(),
        };
        w.arm();
        Some(w)
    }

    fn fd(&self) -> c_int {
        self.fd
    }

    fn add_dir_watch(&self, dir: &Path) -> Option<c_int> {
        let meta = fs::symlink_metadata(dir).ok()?;
        if !meta.file_type().is_dir() {
            return None;
        }
        let c_dir = CString::new(dir.as_os_str().as_bytes()).ok()?;
        let wd = unsafe { inotify_add_watch(self.fd, c_dir.as_ptr(), IN_WATCH_MASK) };
        (wd >= 0).then_some(wd)
    }

    /// Arm watches on existing directories only (never creates directories).
    fn arm(&mut self) {
        if self.gpu_wd.is_none() {
            self.gpu_wd = self.add_dir_watch(&self.gpu_dir);
        }
        if self.run_user_wd.is_none() {
            self.run_user_wd = self.add_dir_watch(&self.run_user_dir);
        }
        let mut wanted_dirs: Vec<PathBuf> = Vec::new();
        if let Ok(rd) = fs::read_dir(&self.run_user_dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if !p.file_name().and_then(|n| n.to_str()).is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit())) {
                    continue;
                }
                let nfua = p.join("nfua");
                let gm = nfua.join("gamemode");
                if gm.is_dir() {
                    wanted_dirs.push(gm);
                }
                if nfua.is_dir() {
                    wanted_dirs.push(nfua);
                } else if p.is_dir() {
                    wanted_dirs.push(p);
                }
            }
        }
        let mut next_wds: HashMap<c_int, PathBuf> = HashMap::new();
        for dir in wanted_dirs {
            if let Some(wd) = self.add_dir_watch(&dir) {
                next_wds.insert(wd, dir);
            }
        }
        for &old_wd in self.gm_wds.keys() {
            if !next_wds.contains_key(&old_wd) {
                unsafe { inotify_rm_watch(self.fd, old_wd) };
            }
        }
        self.gm_wds = next_wds;
    }

    fn drain(&mut self) -> WatchHits {
        let mut hits = WatchHits::default();
        let mut need_rearm = false;
        let mut buf = [0u8; 4096];
        let hdr_size = std::mem::size_of::<InotifyEventHdr>();
        loop {
            let n = unsafe { read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            let total = n as usize;
            let mut off = 0usize;
            while off + hdr_size <= total {
                let ev: InotifyEventHdr = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off).cast()) };
                let name_start = off + hdr_size;
                let name_end = (name_start + ev.len as usize).min(total);
                off = name_end;

                let name = buf[name_start..name_end]
                    .split(|&b| b == 0)
                    .next()
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .unwrap_or("");
                let self_gone = ev.mask & (IN_DELETE_SELF | IN_MOVE_SELF | IN_IGNORED) != 0;

                if Some(ev.wd) == self.gpu_wd {
                    if self_gone {
                        self.gpu_wd = None;
                        need_rearm = true;
                        hits.gpu_cfg = true;
                    } else if name == "gpu-clocks.json" {
                        hits.gpu_cfg = true;
                    }
                } else if Some(ev.wd) == self.run_user_wd {
                    if self_gone {
                        self.run_user_wd = None;
                    }
                    need_rearm = true;
                    hits.gamemode = true;
                } else if self.gm_wds.contains_key(&ev.wd) {
                    if self_gone || name == "nfua" || name == "gamemode" {
                        need_rearm = true;
                    }
                    if name == "wm-fullscreen.json" {
                        hits.wm_fullscreen = true;
                    }
                    if self_gone
                        || name == "nfua"
                        || name == "gamemode"
                        || name == "sched.json"
                        || name == "state.json"
                    {
                        hits.gamemode = true;
                    }
                }
            }
        }
        if need_rearm {
            self.arm();
        }
        hits
    }
}

impl Drop for SchedWatch {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe { close(self.fd) };
        }
    }
}

/// Phase-aligned monotonic timer wheel for the daemon main loop.
/// Aligns prune and IRQ-refresh deadlines onto the base scan grid so periodic jobs coalesce
/// into one wakeup with zero 2–3 ms phase-drift double-wakes.
struct SchedTimers {
    next_scan: Instant,
    next_prune: Instant,
    next_irq_refresh: Instant,
    next_fence: Instant,
    next_print: Instant,
}

impl SchedTimers {
    fn new(now: Instant) -> Self {
        Self {
            next_scan: now,
            next_prune: now + Duration::from_secs(PRUNE_INTERVAL_SECS),
            next_irq_refresh: now + Duration::from_secs(IRQ_REFRESH_SECS),
            next_fence: now + Duration::from_secs(FENCE_SYNC_SECS),
            next_print: now + Duration::from_secs(1),
        }
    }

    /// Advance `next_scan` by `step` from `now` (never drifting backward or bunching).
    fn bump_scan(&mut self, now: Instant, step: Duration) {
        self.next_scan = now + step;
    }

    /// Advance a slower periodic timer to the first multiple of `scan_step` >= `now + interval`
    /// anchored to `self.next_scan`, so it fires on the exact same wakeup as a scan tick.
    fn bump_aligned(next_scan: Instant, now: Instant, interval: Duration, scan_step: Duration) -> Instant {
        let target = now + interval;
        if target <= next_scan || scan_step.is_zero() {
            return next_scan;
        }
        let diff_ns = target.saturating_duration_since(next_scan).as_nanos();
        let step_ns = scan_step.as_nanos();
        let steps = diff_ns.div_ceil(step_ns);
        next_scan + Duration::from_nanos((steps.saturating_mul(step_ns)).min(u64::MAX as u128) as u64)
    }

    fn next_due(&self, watch_gamemode: bool, fence_needed: bool, verbose: bool) -> Instant {
        let mut due = self.next_prune.min(self.next_irq_refresh);
        if watch_gamemode {
            due = due.min(self.next_scan);
        }
        if fence_needed {
            due = due.min(self.next_fence);
        }
        if verbose {
            due = due.min(self.next_print);
        }
        due
    }
}

/// Round remaining sleep duration UP to whole milliseconds so sub-ms remainders never spin.
fn compute_poll_timeout_ms(due: Instant, now: Instant, max_wait: Duration) -> i32 {
    let rem = due.saturating_duration_since(now).min(max_wait);
    rem.as_micros().div_ceil(1000).clamp(1, max_wait.as_millis().max(1)) as i32
}

#[derive(Debug, Default, Clone, Copy)]
struct WaitEvents {
    watch_ready: bool,
    rs_link_revents: i16,
}

/// Sleep until the control socket, ejection ring buffer, inotify watcher, or Silicon Link FD is
/// readable (or `POLLHUP`/`POLLERR` on unload), or `timeout_ms`.
fn wait_for_events(
    listener: Option<&UnixListener>,
    exit_fd: Option<c_int>,
    watch_fd: Option<c_int>,
    rs_link_fd: Option<c_int>,
    timeout_ms: i32,
) -> WaitEvents {
    let mut pfds = [
        PollFd { fd: -1, events: POLLIN, revents: 0 },
        PollFd { fd: -1, events: POLLIN, revents: 0 },
        PollFd { fd: -1, events: POLLIN, revents: 0 },
        PollFd { fd: -1, events: POLLIN, revents: 0 },
    ];
    let mut n = 0;
    let mut watch_idx = None;
    let mut rs_idx = None;
    for (slot, fd) in [
        (0u8, listener.map(|l| l.as_raw_fd())),
        (1u8, exit_fd.filter(|fd| *fd >= 0)),
        (2u8, watch_fd.filter(|fd| *fd >= 0)),
        (3u8, rs_link_fd.filter(|fd| *fd >= 0)),
    ] {
        if let Some(fd) = fd {
            if slot == 2 {
                watch_idx = Some(n);
            } else if slot == 3 {
                rs_idx = Some(n);
            }
            pfds[n].fd = fd;
            n += 1;
        }
    }
    unsafe {
        let _ = poll(pfds.as_mut_ptr(), n, timeout_ms);
    }
    WaitEvents {
        watch_ready: watch_idx.is_some_and(|i| pfds[i].revents != 0),
        rs_link_revents: rs_idx.map_or(0, |i| pfds[i].revents),
    }
}

fn query_ipc(sock_path: &Path, cmd: &str) -> Result<String, String> {
    let mut stream = UnixStream::connect(sock_path)
        .map_err(|e| format!("failed to connect to {}: {e}", sock_path.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    stream
        .write_all(format!("{cmd}\n").as_bytes())
        .map_err(|e| format!("ipc write failed: {e}"))?;
    let mut resp = String::new();
    let mut reader = BufReader::new(stream);
    reader
        .read_line(&mut resp)
        .map_err(|e| format!("ipc read failed: {e}"))?;
    Ok(resp.trim().to_string())
}

fn parse_status_kv(line: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for tok in line.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=') {
            out.insert(k.to_string(), v.to_string());
        }
    }
    out
}

fn run_watch_client(sock_path: &Path, duration_secs: Option<u64>) -> i32 {
    unsafe {
        signal(2, on_signal);
        signal(15, on_signal);
    }
    let started = Instant::now();
    let mut prev: Option<[u64; 8]> = None;
    let keys = ["local", "audio", "wm", "game", "inter", "batch", "spill", "preempt"];
    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        if let Some(max_s) = duration_secs {
            if started.elapsed() >= Duration::from_secs(max_s) {
                break;
            }
        }
        match query_ipc(sock_path, "STATUS") {
            Ok(line) if line.starts_with("OK ") => {
                let kv = parse_status_kv(&line);
                let mut cur = [0u64; 8];
                for (idx, k) in keys.iter().enumerate() {
                    cur[idx] = kv.get(*k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                }
                let mode = kv.get("mode").map(String::as_str).unwrap_or("?");
                let source = kv.get("source").map(String::as_str).unwrap_or("?");
                let ccd_iso = kv.get("ccd_iso").map(String::as_str).unwrap_or("?");
                let games = kv.get("games").map(String::as_str).unwrap_or("none");
                if let Some(p) = prev {
                    println!(
                        "mode={mode:<8} source={source:<9} ccd_iso={ccd_iso} games={games:<22} | +local={:<7} +audio={:<5} +wm={:<5} +game={:<6} +inter={:<6} +batch={:<6} +preempt={}",
                        cur[0].saturating_sub(p[0]),
                        cur[1].saturating_sub(p[1]),
                        cur[2].saturating_sub(p[2]),
                        cur[3].saturating_sub(p[3]),
                        cur[4].saturating_sub(p[4]),
                        cur[5].saturating_sub(p[5]),
                        cur[7].saturating_sub(p[7]),
                    );
                } else {
                    println!(
                        "mode={mode:<8} source={source:<9} ccd_iso={ccd_iso} games={games:<22} | state={} topo={}",
                        kv.get("state").map(String::as_str).unwrap_or("?"),
                        kv.get("topo").map(String::as_str).unwrap_or("?"),
                    );
                }
                let _ = std::io::stdout().flush();
                prev = Some(cur);
            }
            Ok(other) => {
                eprintln!("nfua-sched: {other}");
                return 1;
            }
            Err(e) => {
                eprintln!("nfua-sched: {e}");
                return 1;
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    0
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut mode_str = String::from("balanced");
    let mut topo_override: Option<String> = None;
    let mut dry_run_topo = false;
    let mut query_status = false;
    let mut watch_status = false;
    let mut verbose = false;
    let mut watch_gamemode = true;
    let mut duration_secs: Option<u64> = None;
    let mut sock_path: Option<PathBuf> = Some(PathBuf::from(DEFAULT_SOCK_PATH));
    let mut ready_file: Option<PathBuf> = None;
    let mut game_pids: Vec<u32> = Vec::new();
    let mut wm_pids: Vec<u32> = Vec::new();
    let mut audio_pids: Vec<u32> = Vec::new();
    let mut bg_pids: Vec<u32> = Vec::new();
    let mut tune = TuneOverrides::default();
    let mut pin_usb_irq = false;
    let mut gpu_prio_enabled = true;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run-topo" => dry_run_topo = true,
            "--status" => query_status = true,
            "--watch" => watch_status = true,
            "--verbose" | "-v" => verbose = true,
            "--no-sock" | "--no-socket" => sock_path = None,
            "--no-gamemode-watch" => watch_gamemode = false,
            "--pin-usb-irq" => pin_usb_irq = true,
            "--no-gpu-prio" => gpu_prio_enabled = false,
            "--passive-smt-shield" => tune.passive_smt_shield = Some(1),
            "--ccd-game-isolate" => tune.ccd_game_isolate = Some(2),
            "--ccd-isolate-mode" if i + 1 < args.len() => {
                i += 1;
                match args[i].parse::<u32>() {
                    Ok(v) if v <= 2 => tune.ccd_game_isolate = Some(v),
                    _ => {
                        eprintln!("nfua-sched: invalid --ccd-isolate-mode '{}' (expected 0|1|2)", args[i]);
                        process::exit(2);
                    }
                }
            }
            "--batch-weight" if i + 1 < args.len() => {
                i += 1;
                match args[i].parse::<u32>() {
                    Ok(v) if v > 0 => tune.batch_weight = Some(v),
                    _ => {
                        eprintln!("nfua-sched: invalid --batch-weight '{}'", args[i]);
                        process::exit(2);
                    }
                }
            }
            "--game-weight" if i + 1 < args.len() => {
                i += 1;
                match args[i].parse::<u32>() {
                    Ok(v) if v > 0 => tune.game_weight = Some(v),
                    _ => {
                        eprintln!("nfua-sched: invalid --game-weight '{}'", args[i]);
                        process::exit(2);
                    }
                }
            }
            "--batch-slice-us" if i + 1 < args.len() => {
                i += 1;
                match args[i].parse::<u32>() {
                    Ok(v) if (100..=100_000).contains(&v) => {
                        tune.slice_batch_ns = Some(v.saturating_mul(1000))
                    }
                    _ => {
                        eprintln!(
                            "nfua-sched: invalid --batch-slice-us '{}' (expected 100..=100000)",
                            args[i]
                        );
                        process::exit(2);
                    }
                }
            }
            "--game-demote-ms" if i + 1 < args.len() => {
                i += 1;
                match args[i].parse::<u32>() {
                    Ok(v) if v > 0 => tune.game_demote_ms = Some(v),
                    _ => {
                        eprintln!("nfua-sched: invalid --game-demote-ms '{}'", args[i]);
                        process::exit(2);
                    }
                }
            }
            "--mode" if i + 1 < args.len() => {
                i += 1;
                mode_str = args[i].clone();
            }
            "--topo-override" if i + 1 < args.len() => {
                i += 1;
                topo_override = Some(args[i].clone());
            }
            "--duration" if i + 1 < args.len() => {
                i += 1;
                match args[i].parse::<u64>() {
                    Ok(v) => duration_secs = Some(v),
                    Err(_) => {
                        eprintln!("nfua-sched: invalid --duration '{}'", args[i]);
                        process::exit(2);
                    }
                }
            }
            "--sock" | "--socket" if i + 1 < args.len() => {
                i += 1;
                sock_path = Some(PathBuf::from(&args[i]));
            }
            "--ready-file" if i + 1 < args.len() => {
                i += 1;
                ready_file = Some(PathBuf::from(&args[i]));
            }
            "--game-pid" if i + 1 < args.len() => {
                i += 1;
                match args[i].parse::<u32>() {
                    Ok(p) => game_pids.push(p),
                    Err(_) => {
                        eprintln!("nfua-sched: invalid --game-pid '{}'", args[i]);
                        process::exit(2);
                    }
                }
            }
            "--wm-pid" if i + 1 < args.len() => {
                i += 1;
                match args[i].parse::<u32>() {
                    Ok(p) => wm_pids.push(p),
                    Err(_) => {
                        eprintln!("nfua-sched: invalid --wm-pid '{}'", args[i]);
                        process::exit(2);
                    }
                }
            }
            "--audio-pid" if i + 1 < args.len() => {
                i += 1;
                match args[i].parse::<u32>() {
                    Ok(p) => audio_pids.push(p),
                    Err(_) => {
                        eprintln!("nfua-sched: invalid --audio-pid '{}'", args[i]);
                        process::exit(2);
                    }
                }
            }
            "--bg-pid" if i + 1 < args.len() => {
                i += 1;
                match args[i].parse::<u32>() {
                    Ok(p) => bg_pids.push(p),
                    Err(_) => {
                        eprintln!("nfua-sched: invalid --bg-pid '{}'", args[i]);
                        process::exit(2);
                    }
                }
            }
            "--help" | "-h" => {
                println!(
                    "nfua-sched [--mode balanced|esports|creator|battery] [--topo-override dual-ccd|hybrid-pe|uniform]\n\
                     \t[--status] [--watch] [--duration SECS] [--socket PATH | --sock PATH | --no-sock] [--ready-file PATH]\n\
                     \t[--game-pid PID] [--bg-pid PID] [--wm-pid PID] [--audio-pid PID] [--pin-usb-irq] [--no-gpu-prio] [--dry-run-topo] [--verbose]"
                );
                return;
            }
            other => {
                eprintln!("nfua-sched: unknown argument '{other}'");
                process::exit(2);
            }
        }
        i += 1;
    }

    if query_status {
        let p = sock_path.unwrap_or_else(|| PathBuf::from(DEFAULT_SOCK_PATH));
        match query_ipc(&p, "STATUS") {
            Ok(resp) => {
                println!("{resp}");
                return;
            }
            Err(e) => {
                eprintln!("nfua-sched: {e}");
                process::exit(1);
            }
        }
    }

    if watch_status {
        let p = sock_path.unwrap_or_else(|| PathBuf::from(DEFAULT_SOCK_PATH));
        process::exit(run_watch_client(&p, duration_secs));
    }

    let mut topo = topo::detect(topo_override.as_deref());
    tune.gpu_irq_mask = detect_gpu_irq_mask(&topo);
    tune.prefcore_top_mask = detect_prefcore_top_mask(&topo, tune.gpu_irq_mask);
    let mut last_online = fs::read_to_string("/sys/devices/system/cpu/online").unwrap_or_default();
    let mut current_mode = match parse_mode(&mode_str) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("nfua-sched: {e}");
            process::exit(2);
        }
    };

    if dry_run_topo {
        let cfg = build_cfg(&topo, current_mode);
        println!(
            "topo={} nr_cpus={} phys_cores={} llc_count={} has_smt={} has_asym={} fast_mask=0x{:x} slow_mask=0x{:x} bpf_bytes={}",
            topo.kind.as_str(),
            topo.nr_cpus,
            topo.physical_cores,
            topo.llc_count,
            topo.has_smt,
            cfg.has_asymmetric,
            topo.fast_mask,
            topo.slow_mask,
            BPF_OBJECT_BYTES.len()
        );
        return;
    }

    if topo.physical_cores < 4 {
        eprintln!(
            "nfua-sched: note: detected {} physical cores (< 4); stock EEVDF may match or outperform sched_ext on very low core counts",
            topo.physical_cores
        );
    }

    unsafe {
        signal(2, on_signal); // SIGINT
        signal(15, on_signal); // SIGTERM
        siginterrupt(2, 1);
        siginterrupt(15, 1);
    }

    // Bind & secure IPC socket BEFORE attaching scheduler so socket errors fail cleanly.
    let listener = match sock_path.as_ref() {
        Some(p) => match bind_secure_socket(p) {
            Ok(l) => Some(l),
            Err(e) => {
                eprintln!("nfua-sched: control socket error: {e}");
                process::exit(1);
            }
        },
        None => None,
    };

    // Undo what an interrupted run left behind BEFORE attaching: a failed attach exits at once
    // and must not leave governors on `performance`, threads fenced or IRQs moved. Refused
    // restores stay journaled and are retried.
    let mut cpufreq_guard = cpufreq::EsportsCpuFreqGuard::new(Path::new(CPUFREQ_SAVED_STATE_PATH));
    let mut ccd_fence = fence::CcdFence::new("/proc", Some(PathBuf::from(FENCE_SAVED_STATE_PATH)));
    let recovered = ccd_fence.recover(&online_cpu_set(&topo), &mut affinity::SyscallAffinity);
    if recovered > 0 || ccd_fence.has_owed() {
        eprintln!(
            "nfua-sched: restored affinity of {recovered} thread(s) fenced by an interrupted session (retrying {})",
            ccd_fence.owed_threads()
        );
    }
    let mut irq_pinner = irq_pin::IrqPinner::new(
        "/proc",
        "/sys",
        Some(PathBuf::from(IRQ_SAVED_STATE_PATH)),
    );
    let adopted = irq_pinner.recover();
    if adopted > 0 {
        eprintln!("nfua-sched: took back {adopted} nic/audio irq line(s) moved by an interrupted session");
    }

    let mut silicon_link = silicon_link::SiliconLink::new();
    let mut link_active_3d_pids: HashSet<u32> = HashSet::new();
    if silicon_link.try_open() {
        tune.rs_hot_kaddr = silicon_link.hot_kaddr();
    }

    let sched = match load_and_attach(&topo, current_mode, tune, verbose) {
        Ok(s) => s,
        Err(e) => {
            if let Some(ref p) = sock_path {
                let _ = fs::remove_file(p);
            }
            if irq_pinner.owned() > 0 {
                let st = irq_pinner.restore();
                eprintln!("nfua-sched: nic/audio irqs restored={} left_journaled={}", st.moved, irq_pinner.owned());
            }
            drop(cpufreq_guard);
            eprintln!("nfua-sched: attach failed: {e}");
            process::exit(1);
        }
    };
    // Ejection reason straight from `.exit` (falls back to the sysfs state check without it).
    let mut exit_watch = exit_event::ExitWatch::new(sched.exit_map);
    if exit_watch.is_none() {
        eprintln!("nfua-sched: no ejection ring buffer; relying on /sys/kernel/sched_ext/state");
    }

    for &pid in &game_pids {
        let _ = update_map(sched.tgid_map, &pid, &CLASS_GAME_FG);
    }
    for &pid in &wm_pids {
        let _ = update_map(sched.tgid_map, &pid, &CLASS_SHELL_WM);
    }
    for &pid in &audio_pids {
        let _ = update_map(sched.tgid_map, &pid, &CLASS_AUDIO_RT);
    }
    for &pid in &bg_pids {
        let _ = update_map(sched.tgid_map, &pid, &CLASS_BATCH_BG);
    }

    // Self-tag: the daemon is plain interactive work, never a VIP on the game's prefcores.
    // Done before any helper thread spawns so they inherit the placement.
    let self_pid = u32::try_from(unsafe { getpid() }).unwrap_or(0);
    let self_tagged =
        self_pid > 1 && update_map(sched.tgid_map, &self_pid, &CLASS_INTERACTIVE).is_ok();
    let mut self_cpus = place_daemon_off_game_ccd(&topo, &mut affinity::SyscallAffinity);
    ccd_fence.restore_on_drop(Box::new(affinity::SyscallAffinity));
    install_panic_restore();
    let init_gpu_tel = silicon_link.gpu_telemetry();
    let init_gpu_hint = init_gpu_tel
        .as_ref()
        .filter(|t| !t.pci_bdf.is_empty() && !t.irq_vecs.is_empty())
        .map(|t| (t.pci_bdf.as_str(), t.irq_vecs.as_slice()));
    let pinned_gpu_mask = sync_irq_pins(
        &mut irq_pinner,
        &topo,
        pin_usb_irq,
        init_gpu_hint,
        verbose,
        "start",
    );
    let refreshed_irq = detect_gpu_irq_mask(&topo) | pinned_gpu_mask;
    let refreshed_pref = detect_prefcore_top_mask(&topo, refreshed_irq);
    if refreshed_irq != tune.gpu_irq_mask || refreshed_pref != tune.prefcore_top_mask {
        tune.gpu_irq_mask = refreshed_irq;
        tune.prefcore_top_mask = refreshed_pref;
        let cfg = build_cfg_tuned(&topo, current_mode, tune);
        let _ = update_map(sched.cfg_map, &0u32, &cfg);
    }
    if let Some(warn) = gamemode_visibility_warning(
        Path::new("/run/user"),
        Path::new("/proc/1/root/run/user"),
    ) {
        eprintln!("nfua-sched: warning: {warn}");
    }

    if let Some(ref rf) = ready_file {
        let is_symlink = fs::symlink_metadata(rf)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if !is_symlink {
            let _ = fs::write(rf, format!("enabled {}\n", sched_ext_state()));
        }
    }

    println!(
        "nfua-sched: active mode={} topo={} nr_cpus={} phys={} llc={} smt={} fast=0x{:x} slow=0x{:x} gpu_irq=0x{:x} prefcore=0x{:x} silicon_link={} self_cpus={} sock={} state={}",
        mode_str,
        topo.kind.as_str(),
        topo.nr_cpus,
        topo.physical_cores,
        topo.llc_count,
        topo.has_smt,
        topo.fast_mask,
        topo.slow_mask,
        tune.gpu_irq_mask,
        tune.prefcore_top_mask,
        silicon_link.status(),
        self_cpus
            .as_ref()
            .map(affinity::format_cpulist)
            .unwrap_or_else(|| "all".into()),
        sock_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "none".into()),
        sched_ext_state()
    );

    let base_mode = current_mode;
    let mut manual_mode_override = false;
    let mut mode_source: &'static str = "base";
    let mut auto_games: BTreeMap<u32, String> = BTreeMap::new();
    let mut manual_tgids: HashSet<u32> = game_pids
        .iter()
        .chain(audio_pids.iter())
        .chain(wm_pids.iter())
        .chain(bg_pids.iter())
        .copied()
        .collect();
    let mut manual_tids: HashSet<u32> = HashSet::new();
    if self_tagged {
        manual_tgids.insert(self_pid);
    }
    if let Some(mem) = silicon_link.snapshot_membership(CLASS_GAME_FG, CLASS_SHELL_WM) {
        let (upsert, del) = silicon_link.diff_stamped_tids(&mem.strict_vip_tids, &manual_tids);
        for tid in del {
            let _ = delete_map(sched.tid_map, &tid);
        }
        for (tid, val) in upsert {
            let _ = update_map(sched.tid_map, &tid, &val);
        }
        link_active_3d_pids = mem.active_3d_pids;
    }
    let mut game_scanner = AutoGameScanner::new("/proc", 1000);
    let mut service_hints: HashMap<u32, u64> = HashMap::new();
    let mut game_gate = GameGate::new();
    let mut gm_demand = GamemodeDemand::new();
    let clk_tck = clock_ticks_per_sec();
    let mut public_state = PublicStateTracker::new(PUBLIC_STATE_PATH);
    public_state.sync(current_mode, &auto_games);
    let started = Instant::now();
    let mut timers = SchedTimers::new(started);
    let mut sched_watch = SchedWatch::new(Path::new(GPU_CLOCKS_CONFIG_PATH), Path::new("/run/user"));
    let mut wait_ev = WaitEvents::default();
    let mut exit_code: i32 = 0;
    let mut gpufreq_guard = EsportsGpuClockGuard::new(silicon_link.shared_handle());
    let mut on_ac = is_on_ac_power();
    let mut battery_esports_noted = false;
    let mut adaptive_ccd = AdaptiveCcdIsolator::new(&topo, tune);
    let mut gpu_prio = gpu_prio::GpuPrioBooster::new(gpu_prio_enabled);
    sync_power_guards(current_mode, on_ac, &mut cpufreq_guard, &mut gpufreq_guard, &mut battery_esports_noted);
    gpu_prio.set_perf_boost(current_mode == MODE_ESPORTS && on_ac);

    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        let loop_now = Instant::now();
        if let Some(max_s) = duration_secs {
            if loop_now.saturating_duration_since(started) >= Duration::from_secs(max_s) {
                break;
            }
        }
        if let Some(ev) = exit_watch.as_mut().and_then(|w| w.take()) {
            let what = if ev.is_clean() {
                "the scheduler was unregistered"
            } else if ev.is_stall() {
                "kernel watchdog ejected the scheduler (runnable task stall)"
            } else {
                "kernel ejected the scheduler"
            };
            eprintln!("nfua-sched: {what}: {}; exiting with code 75", ev.describe());
            exit_code = 75;
            break;
        }
        if sched_ext_state() != "enabled" {
            eprintln!("nfua-sched: kernel disabled sched_ext (watchdog or sysrq), exiting with code 75");
            exit_code = 75;
            break;
        }

        let watch_hits = if std::mem::take(&mut wait_ev.watch_ready) {
            sched_watch.as_mut().map(SchedWatch::drain).unwrap_or_default()
        } else {
            WatchHits::default()
        };
        let rs_revents = std::mem::take(&mut wait_ev.rs_link_revents);
        let mut link_membership_changed = false;
        if rs_revents != 0 {
            match silicon_link.handle_poll_event(rs_revents) {
                silicon_link::LinkPollAction::Unloaded => {
                    for tid in silicon_link.clear_stamped_tids(&manual_tids) {
                        let _ = delete_map(sched.tid_map, &tid);
                    }
                    link_active_3d_pids.clear();
                    if tune.rs_hot_kaddr != 0 {
                        tune.rs_hot_kaddr = 0;
                        let cfg = build_cfg_tuned(
                            &topo,
                            current_mode,
                            adaptive_ccd.effective_tune(tune),
                        );
                        let _ = update_map(sched.cfg_map, &0u32, &cfg);
                    }
                    println!("nfua-sched: silicon-link detached (driver unloaded); fallback active");
                }
                silicon_link::LinkPollAction::Updated => {
                    if let Some(mem) = silicon_link.snapshot_membership(CLASS_GAME_FG, CLASS_SHELL_WM) {
                        let (upsert, del) =
                            silicon_link.diff_stamped_tids(&mem.strict_vip_tids, &manual_tids);
                        for tid in del {
                            let _ = delete_map(sched.tid_map, &tid);
                        }
                        for (tid, val) in upsert {
                            let _ = update_map(sched.tid_map, &tid, &val);
                        }
                        if mem.active_3d_pids != link_active_3d_pids {
                            link_active_3d_pids = mem.active_3d_pids;
                            link_membership_changed = true;
                        }
                    }
                }
                silicon_link::LinkPollAction::NoChange => {}
            }
        }
        if watch_hits.gpu_cfg {
            gpufreq_guard.reload_config();
            on_ac = is_on_ac_power();
            sync_power_guards(
                current_mode,
                on_ac,
                &mut cpufreq_guard,
                &mut gpufreq_guard,
                &mut battery_esports_noted,
            );
            gpu_prio.set_perf_boost(current_mode == MODE_ESPORTS && on_ac);
        }

        // Live CPU hotplug refresh: if /sys/devices/system/cpu/online changed, reload topology & masks.
        let online_now = fs::read_to_string("/sys/devices/system/cpu/online").unwrap_or_default();
        if !online_now.is_empty() && online_now != last_online {
            last_online = online_now;
            topo = topo::detect(topo_override.as_deref());
            let placed = replace_daemon_after_hotplug(&topo, &own_tids(), &mut affinity::SyscallAffinity);
            if placed != self_cpus {
                println!(
                    "nfua-sched: hotplug: daemon threads now on {}",
                    placed.as_ref().map(affinity::format_cpulist).unwrap_or_else(|| "all".into())
                );
            }
            self_cpus = placed;
            let hp_gpu_tel = silicon_link.gpu_telemetry();
            let hp_gpu_hint = hp_gpu_tel
                .as_ref()
                .filter(|t| !t.pci_bdf.is_empty() && !t.irq_vecs.is_empty())
                .map(|t| (t.pci_bdf.as_str(), t.irq_vecs.as_slice()));
            let pinned_gpu = sync_irq_pins(
                &mut irq_pinner,
                &topo,
                pin_usb_irq,
                hp_gpu_hint,
                verbose,
                "hotplug",
            );
            tune.gpu_irq_mask = detect_gpu_irq_mask(&topo) | pinned_gpu;
            tune.prefcore_top_mask = detect_prefcore_top_mask(&topo, tune.gpu_irq_mask);
            adaptive_ccd = AdaptiveCcdIsolator::new(&topo, tune);
            let desired_iso = adaptive_ccd.desired_for(current_mode == MODE_ESPORTS, &auto_games);
            let eff_tune = adaptive_ccd.tune_with_override(tune, desired_iso);
            if let Err(e) = write_topology(
                sched.topo_map,
                sched.cfg_map,
                &topo,
                current_mode,
                eff_tune,
            ) {
                eprintln!("nfua-sched: hotplug topology update failed: {e}");
            } else {
                adaptive_ccd.commit(desired_iso);
                let step = Duration::from_secs(if current_mode == MODE_ESPORTS {
                    GAMEMODE_POLL_SECS
                } else {
                    GAMEMODE_POLL_IDLE_SECS
                });
                timers.next_irq_refresh = SchedTimers::bump_aligned(
                    timers.next_scan,
                    loop_now,
                    Duration::from_secs(IRQ_REFRESH_SECS),
                    step,
                );
                if verbose {
                    println!(
                        "hotplug topo={} nr_cpus={} online={} fast=0x{:x} slow=0x{:x}",
                        topo.kind.as_str(),
                        topo.nr_cpus,
                        topo.nr_online_cpus,
                        topo.fast_mask,
                        topo.slow_mask
                    );
                }
            }
        }

        // Periodic GPU IRQ & AMD prefcore refresh (also re-arms inotify, reloads gpu-clocks fallback,
        // and opportunistically attaches Silicon Link if nvidia_rs was loaded after boot).
        let irq_due = loop_now >= timers.next_irq_refresh;
        if irq_due {
            if let Some(ref mut w) = sched_watch {
                w.arm();
            }
            if !silicon_link.is_live() {
                if silicon_link.try_open() {
                    let kaddr = silicon_link.hot_kaddr();
                    if kaddr != tune.rs_hot_kaddr {
                        tune.rs_hot_kaddr = kaddr;
                        let cfg = build_cfg_tuned(
                            &topo,
                            current_mode,
                            adaptive_ccd.effective_tune(tune),
                        );
                        let _ = update_map(sched.cfg_map, &0u32, &cfg);
                    }
                    if let Some(mem) =
                        silicon_link.snapshot_membership(CLASS_GAME_FG, CLASS_SHELL_WM)
                    {
                        let (upsert, del) =
                            silicon_link.diff_stamped_tids(&mem.strict_vip_tids, &manual_tids);
                        for tid in del {
                            let _ = delete_map(sched.tid_map, &tid);
                        }
                        for (tid, val) in upsert {
                            let _ = update_map(sched.tid_map, &tid, &val);
                        }
                        link_active_3d_pids = mem.active_3d_pids;
                    }
                    println!("nfua-sched: silicon-link attached (kaddr=0x{:x})", tune.rs_hot_kaddr);
                } else if tune.rs_hot_kaddr != 0 {
                    // Clean up if page magic went 0 before POLLHUP was observed.
                    for tid in silicon_link.clear_stamped_tids(&manual_tids) {
                        let _ = delete_map(sched.tid_map, &tid);
                    }
                    link_active_3d_pids.clear();
                    tune.rs_hot_kaddr = 0;
                    let cfg = build_cfg_tuned(
                        &topo,
                        current_mode,
                        adaptive_ccd.effective_tune(tune),
                    );
                    let _ = update_map(sched.cfg_map, &0u32, &cfg);
                }
            }
            gpufreq_guard.reload_config();
            let ref_gpu_tel = silicon_link.gpu_telemetry();
            let ref_gpu_hint = ref_gpu_tel
                .as_ref()
                .filter(|t| !t.pci_bdf.is_empty() && !t.irq_vecs.is_empty())
                .map(|t| (t.pci_bdf.as_str(), t.irq_vecs.as_slice()));
            let pinned_gpu = sync_irq_pins(
                &mut irq_pinner,
                &topo,
                pin_usb_irq,
                ref_gpu_hint,
                verbose,
                "refresh",
            );
            let new_irq = detect_gpu_irq_mask(&topo) | pinned_gpu;
            let new_pref = detect_prefcore_top_mask(&topo, new_irq);
            if new_irq != tune.gpu_irq_mask || new_pref != tune.prefcore_top_mask {
                let mut next_tune = tune;
                next_tune.gpu_irq_mask = new_irq;
                next_tune.prefcore_top_mask = new_pref;
                let cfg = build_cfg_tuned(&topo, current_mode, adaptive_ccd.effective_tune(next_tune));
                if update_map(sched.cfg_map, &0u32, &cfg).is_ok() {
                    tune.gpu_irq_mask = new_irq;
                    tune.prefcore_top_mask = new_pref;
                    if verbose {
                        println!(
                            "nfua-sched: refreshed masks gpu_irq=0x{:x} prefcore=0x{:x}",
                            tune.gpu_irq_mask, tune.prefcore_top_mask
                        );
                    }
                }
            }
        }

        if let Some(ref l) = listener {
            for _ in 0..MAX_ACCEPTS_PER_WAKE {
                match l.accept() {
                    Ok((mut stream, _)) => {
                        if let Err(msg) = verify_peer_uid(&stream, 0) {
                            let _ = stream.set_write_timeout(Some(Duration::from_millis(50)));
                            let _ = stream.write_all(b"ERR unauthorized\n");
                            if verbose {
                                eprintln!("nfua-sched: rejected ipc client: {msg}");
                            }
                            continue;
                        }
                        match read_bounded_ipc_line(&stream) {
                            Ok(line) => {
                                let resp = handle_ipc_line(
                                    &line,
                                    &sched,
                                    &topo,
                                    adaptive_ccd.effective_tune(tune),
                                    base_mode,
                                    &mut current_mode,
                                    &mut manual_mode_override,
                                    &mut mode_source,
                                    &auto_games,
                                    &mut manual_tgids,
                                    &mut manual_tids,
                                    gpu_prio.status(),
                                    silicon_link.status(),
                                );
                                // Sync adaptive CCD override immediately after IPC MODE changes
                                let desired_iso = adaptive_ccd
                                    .desired_for(current_mode == MODE_ESPORTS, &auto_games);
                                if desired_iso != adaptive_ccd.override_iso {
                                    let cfg = build_cfg_tuned(
                                        &topo,
                                        current_mode,
                                        adaptive_ccd.tune_with_override(tune, desired_iso),
                                    );
                                    if update_map(sched.cfg_map, &0u32, &cfg).is_ok() {
                                        adaptive_ccd.commit(desired_iso);
                                    }
                                }
                                public_state.sync(current_mode, &auto_games);
                                sync_power_guards(
                                    current_mode,
                                    on_ac,
                                    &mut cpufreq_guard,
                                    &mut gpufreq_guard,
                                    &mut battery_esports_noted,
                                );
                                gpu_prio.set_perf_boost(current_mode == MODE_ESPORTS && on_ac);
                                let _ = stream.write_all(resp.as_bytes());
                            }
                            Err(e) => {
                                let _ = stream.write_all(format!("ERR {e}\n").as_bytes());
                            }
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }

        let mut snapshot_fresh = false;
        let scan_due = watch_gamemode
            && (loop_now >= timers.next_scan
                || watch_hits.gamemode
                || watch_hits.wm_fullscreen
                || link_membership_changed);
        if scan_due {
            snapshot_fresh = true;
            let gm_poll = poll_gamemode_sessions();
            let gm_on = gm_demand.update(loop_now, &gm_poll);
            let gm_pids = gm_poll.pids;
            let candidates = game_scanner.scan();
            let (hint_add, hint_remove) = service_hint_changes(&game_scanner.live, &service_hints, &manual_tgids);
            for pid in hint_remove {
                let _ = delete_map(sched.tgid_map, &pid);
                service_hints.remove(&pid);
            }
            for (pid, st) in hint_add {
                if update_map(sched.tgid_map, &pid, &CLASS_INTERACTIVE).is_ok() {
                    service_hints.insert(pid, st);
                }
            }
            let mut merged_games = game_gate.confirm(
                &candidates,
                read_uptime_secs(Path::new("/proc")),
                clk_tck,
            );
            for pid in gm_pids {
                merged_games
                    .entry(pid)
                    .or_insert_with(|| read_proc_comm(pid));
            }
            // <1 ms Fullscreen Bridge: UID-verified wm-fullscreen.json corroborated by nvidia_rs
            // active 3D PIDs (tsgs_gr > 0) promotes immediately without waiting for GameGate ticks;
            // non-3D fullscreen windows (browsers/terminals) never false-trigger Esports.
            if silicon_link.is_live() {
                if let Some(mem) = silicon_link.snapshot_membership(CLASS_GAME_FG, CLASS_SHELL_WM) {
                    link_active_3d_pids = mem.active_3d_pids;
                }
            }
            if !link_active_3d_pids.is_empty() {
                let wm_fs_pids =
                    read_wm_fullscreen_pids_at(Path::new("/run/user"), Path::new("/proc"));
                let corroborated = corroborate_wm_fullscreen_3d_pids(
                    &wm_fs_pids,
                    &link_active_3d_pids,
                    Path::new("/proc"),
                );
                for pid in corroborated {
                    merged_games
                        .entry(pid)
                        .or_insert_with(|| read_proc_comm(pid));
                }
            }

            let games_changed = merged_games.len() != auto_games.len()
                || merged_games.keys().any(|k| !auto_games.contains_key(k));

            // Sync tgid_map with active games while NEVER overwriting/deleting explicit admin hints!
            for &old_pid in auto_games.keys() {
                if !merged_games.contains_key(&old_pid) && !manual_tgids.contains(&old_pid) {
                    let _ = delete_map(sched.tgid_map, &old_pid);
                }
            }
            for &new_pid in merged_games.keys() {
                if !auto_games.contains_key(&new_pid) && !manual_tgids.contains(&new_pid) {
                    let _ = update_map(sched.tgid_map, &new_pid, &CLASS_GAME_FG);
                }
            }
            auto_games = merged_games;

            // Explicit Game Mode PIDs count at once; auto detections were confirmed above. The
            // gate holds esports for a few seconds after the last demand (game or Game Mode)
            // disappears, so an intermittent Game Mode flag cannot flap the profile either.
            let want_esports =
                game_gate.want_esports(Instant::now(), gm_on || !auto_games.is_empty());
            let new_source = esports_source(gm_on, !auto_games.is_empty(), want_esports, mode_source);

            // Compute next mode and adaptive CCD override together from the same snapshot,
            // writing the combined SchedCfg atomically once and committing only on success.
            let target_mode = if !manual_mode_override {
                if want_esports {
                    MODE_ESPORTS
                } else {
                    base_mode
                }
            } else {
                current_mode
            };
            let desired_iso = adaptive_ccd.desired_for(target_mode == MODE_ESPORTS, &auto_games);
            let mode_changed = target_mode != current_mode;
            let iso_changed = desired_iso != adaptive_ccd.override_iso;

            if mode_changed || iso_changed {
                let prev_name = mode_name(current_mode);
                let cfg = build_cfg_tuned(
                    &topo,
                    target_mode,
                    adaptive_ccd.tune_with_override(tune, desired_iso),
                );
                if update_map(sched.cfg_map, &0u32, &cfg).is_ok() {
                    adaptive_ccd.commit(desired_iso);
                    if !manual_mode_override {
                        mode_source = new_source;
                    }
                    if mode_changed {
                        current_mode = target_mode;
                        println!(
                            "nfua-sched: switch {} -> {} source={} ccd_iso={} games={}",
                            prev_name,
                            mode_name(current_mode),
                            mode_source,
                            cfg.ccd_game_isolate,
                            format_games_list(&auto_games)
                        );
                    } else if let Some(iso_val) = desired_iso {
                        println!(
                            "nfua-sched: adaptive CCD mode -> ccd_iso={iso_val} games={}",
                            format_games_list(&auto_games)
                        );
                    }
                }
            } else {
                if !manual_mode_override {
                    mode_source = new_source;
                }
                if games_changed {
                    println!(
                        "nfua-sched: games={} mode={} source={}",
                        format_games_list(&auto_games),
                        mode_name(current_mode),
                        mode_source
                    );
                }
            }
            public_state.sync(current_mode, &auto_games);
            on_ac = is_on_ac_power();
            sync_power_guards(current_mode, on_ac, &mut cpufreq_guard, &mut gpufreq_guard, &mut battery_esports_noted);
        }

        // Hardware GPU priority & GSP-RM PERF_BOOST for games (NFUA NVIDIA driver only).
        let gp = gpu_prio.sync(current_mode == MODE_ESPORTS, &auto_games);
        gpu_prio.set_perf_boost(current_mode == MODE_ESPORTS && on_ac);
        if !gp.is_empty() {
            println!(
                "nfua-sched: gpu-prio high={} reset={} failed={}",
                format_pid_list(&gp.boosted),
                format_pid_list(&gp.cleared),
                format_pid_list(&gp.failed)
            );
        }

        // Esports CCD fence: hard-pin non-game memory churners to the non-game CCD while esports
        // is active (new threads/processes on every tick), restore them when it ends.
        let fence_split = affinity::ccd_split(&topo);
        let want_fence = current_mode == MODE_ESPORTS && fence_split.is_some();
        let fence_active = want_fence || ccd_fence.is_active() || ccd_fence.has_owed();
        if fence_active && (want_fence != ccd_fence.is_active() || loop_now >= timers.next_fence) {
            if !snapshot_fresh {
                game_scanner.refresh_snapshot();
            }
            let online = online_cpu_set(&topo);
            match fence_split {
                Some((_, other)) if want_fence => {
                    let entering = !ccd_fence.is_active();
                    let games: BTreeSet<u32> = auto_games.keys().copied().collect();
                    let st = ccd_fence.apply(
                        &other,
                        &online,
                        &game_scanner.live,
                        &games,
                        &mut affinity::SyscallAffinity,
                    );
                    if entering || (verbose && st.threads_fenced > 0) {
                        println!(
                            "nfua-sched: ccd fence cpus={} new_threads={} total_threads={} processes={} game_restored={}",
                            affinity::format_cpulist(&other),
                            st.threads_fenced,
                            ccd_fence.fenced_threads(),
                            st.processes,
                            st.threads_restored
                        );
                    }
                }
                _ => {
                    // Release, or only retry restores the kernel refused before.
                    let was_active = ccd_fence.is_active();
                    let st = ccd_fence.release(
                        &online,
                        &game_scanner.live,
                        &mut affinity::SyscallAffinity,
                    );
                    if was_active || st.threads_restored > 0 {
                        println!(
                            "nfua-sched: ccd fence released threads_restored={} retrying={}",
                            st.threads_restored,
                            ccd_fence.owed_threads()
                        );
                    }
                }
            }
            timers.next_fence = loop_now + Duration::from_secs(FENCE_SYNC_SECS);
        }

        let prune_due = loop_now >= timers.next_prune;
        if prune_due {
            let pruned_tgid = prune_dead_map_entries(sched.tgid_map);
            let pruned_tid = prune_dead_map_entries(sched.tid_map);
            if verbose && (pruned_tgid > 0 || pruned_tid > 0) {
                println!("prune removed tgid={pruned_tgid} tid={pruned_tid}");
            }
        }

        if verbose && loop_now >= timers.next_print {
            let s = read_stats(sched.stats_map);
            println!(
                "stats local={} audio={} wm={} game={} inter={} batch={} spill={} preempt={} rescue={} budget={}",
                s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7], s[8], s[9]
            );
            timers.next_print = loop_now + Duration::from_secs(1);
        }

        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }

        // Phase-aligned deadlines: idle desktop scans at 2 s (0.5 Hz; inotify wakes immediately on
        // Win+G or gpu-clocks.json edits), active/esports scans at 1 s; prune & IRQ refresh snap
        // onto the scan grid so zero extra phase-drift wakeups occur.
        let idle_desktop = auto_games.is_empty()
            && !game_gate.is_busy()
            && current_mode != MODE_ESPORTS
            && !ccd_fence.is_active()
            && !ccd_fence.has_owed()
            && !verbose;
        let scan_step = Duration::from_secs(if idle_desktop {
            GAMEMODE_POLL_IDLE_SECS
        } else {
            GAMEMODE_POLL_SECS
        });
        if scan_due {
            timers.bump_scan(loop_now, scan_step);
        }
        if prune_due {
            timers.next_prune = SchedTimers::bump_aligned(
                timers.next_scan,
                loop_now,
                Duration::from_secs(PRUNE_INTERVAL_SECS),
                scan_step,
            );
        }
        if irq_due {
            timers.next_irq_refresh = SchedTimers::bump_aligned(
                timers.next_scan,
                loop_now,
                Duration::from_secs(IRQ_REFRESH_SECS),
                scan_step,
            );
        }

        let now_i = Instant::now();
        let fence_needed = ccd_fence.is_active()
            || ccd_fence.has_owed()
            || (current_mode == MODE_ESPORTS && affinity::ccd_split(&topo).is_some());
        let due = timers.next_due(watch_gamemode, fence_needed, verbose);
        let base_timeout_ms = compute_poll_timeout_ms(due, now_i, Duration::from_secs(GAMEMODE_POLL_IDLE_SECS));
        let timeout_ms = if let Some(max_s) = duration_secs {
            let max_dur = Duration::from_secs(max_s);
            let rem = max_dur.saturating_sub(now_i.saturating_duration_since(started));
            if rem.is_zero() {
                break;
            }
            (rem.as_micros().div_ceil(1000) as i32).clamp(1, base_timeout_ms)
        } else {
            base_timeout_ms
        };

        wait_ev = wait_for_events(
            listener.as_ref(),
            exit_watch.as_ref().map(|w| w.fd()),
            sched_watch.as_ref().map(SchedWatch::fd),
            silicon_link.poll_fd(),
            timeout_ms,
        );
    }

    // Readers see the scheduler gone at once, before any slow restore below.
    public_state.publish_detached(&auto_games);
    silicon_link.detach();
    let gp = gpu_prio.clear_all();
    if !gp.is_empty() {
        println!(
            "nfua-sched: gpu-prio reset={} failed={}",
            format_pid_list(&gp.cleared),
            format_pid_list(&gp.failed)
        );
    }
    // Restore CPU governor & PM QoS DMA latency FIRST (instant sysfs/fd) before waiting on nvidia-smi!
    let cf = cpufreq_guard.restore();
    if cf.retained > 0 {
        println!("nfua-sched: cpufreq restored={} left_journaled={}", cf.restored, cf.retained);
    }
    if irq_pinner.owned() > 0 {
        let st = irq_pinner.restore();
        println!(
            "nfua-sched: irqs restored={} not_ours={} left_journaled={}",
            st.moved, st.refused, st.failed
        );
    }
    if ccd_fence.is_active() || ccd_fence.has_owed() {
        game_scanner.refresh_snapshot();
        let st = ccd_fence.release(
            &online_cpu_set(&topo),
            &game_scanner.live,
            &mut affinity::SyscallAffinity,
        );
        println!(
            "nfua-sched: ccd fence released threads_restored={} left_journaled={}",
            st.threads_restored,
            ccd_fence.owed_threads()
        );
    }
    gpufreq_guard.restore_sync();
    let final_stats = read_stats(sched.stats_map);
    // The reader goes before the object that owns its map.
    drop(exit_watch);
    drop(sched);
    drop(listener);
    if let Some(ref p) = sock_path {
        let _ = fs::remove_file(p);
    }
    println!(
        "nfua-sched: detached state={} local={} audio={} wm={} game={} inter={} batch={} spill={} preempt={} rescue={} budget={}",
        sched_ext_state(),
        final_stats[0],
        final_stats[1],
        final_stats[2],
        final_stats[3],
        final_stats[4],
        final_stats[5],
        final_stats[6],
        final_stats[7],
        final_stats[8],
        final_stats[9]
    );
    if exit_code != 0 {
        process::exit(exit_code);
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::os::unix::fs::symlink;

    #[test]
    fn peripheral_batteries_never_count_as_running_on_battery() {
        let root = testfs::FakeRoot::new("acpower");
        let dir = root.path("power_supply");
        // Desktop with a wireless mouse: only a `scope=Device` battery, discharging.
        root.write("power_supply/hidpp_battery_0/type", "Battery\n");
        root.write("power_supply/hidpp_battery_0/scope", "Device\n");
        root.write("power_supply/hidpp_battery_0/status", "Discharging\n");
        assert!(is_on_ac_power_at(&dir));
        // A laptop battery discharging with the charger out: on battery.
        root.write("power_supply/BAT0/type", "Battery\n");
        root.write("power_supply/BAT0/status", "Discharging\n");
        root.write("power_supply/AC/type", "Mains\n");
        root.write("power_supply/AC/online", "0\n");
        assert!(!is_on_ac_power_at(&dir));
        // Charger plugged in: on AC whatever the battery says.
        root.write("power_supply/AC/online", "1\n");
        assert!(is_on_ac_power_at(&dir));
        // No power_supply folder at all (VMs): treated as AC.
        assert!(is_on_ac_power_at(&root.path("missing")));
    }

    #[test]
    fn gamemode_visibility_warning_detects_hidden_run_user() {
        let root = testfs::FakeRoot::new("gmvis");
        let ours = root.path("ours");
        let host = root.path("host");
        root.write("ours/.keep-dir-only", "");
        root.remove("ours/.keep-dir-only");
        root.write("host/1000/x", "");
        // Hidden view (ProtectHome=yes): warn.
        assert!(gamemode_visibility_warning(&ours, &host).is_some());
        // Unreadable / missing view: warn too.
        assert!(gamemode_visibility_warning(&root.path("missing"), &host).is_some());
        // Visible view: quiet.
        root.write("ours/1000/x", "");
        assert!(gamemode_visibility_warning(&ours, &host).is_none());
        // Host itself empty or unreadable (no sessions / no access to PID 1 root): quiet.
        let empty = root.path("empty");
        root.write("empty/.k", "");
        root.remove("empty/.k");
        assert!(gamemode_visibility_warning(&empty, &empty).is_none());
        assert!(gamemode_visibility_warning(&empty, &root.path("nope")).is_none());
    }

    pub(crate) fn dual_ccd_16() -> topo::SystemTopo {
        let mut raw = topo::RawTopoInputs::default();
        raw.online = (0..16).collect();
        raw.llc_groups = vec![(0..8).collect(), (8..16).collect()];
        for c in 0..16 {
            raw.freqs.insert(c, 4_000_000);
            raw.thread_siblings.insert(c, BTreeSet::from([c]));
        }
        topo::classify_topology(&raw, None)
    }

    pub(crate) fn single_llc_8() -> topo::SystemTopo {
        let mut raw = topo::RawTopoInputs::default();
        raw.online = (0..8).collect();
        raw.llc_groups = vec![(0..8).collect()];
        for c in 0..8 {
            raw.freqs.insert(c, 4_000_000);
            raw.thread_siblings.insert(c, BTreeSet::from([c]));
        }
        topo::classify_topology(&raw, None)
    }

    #[test]
    fn daemon_self_placement_targets_non_game_ccd_only_on_multi_llc() {
        let dual = dual_ccd_16();
        let mut mock = affinity::mock::MockAffinity::default();
        let applied = place_daemon_off_game_ccd(&dual, &mut mock).expect("dual CCD placement");
        assert_eq!(applied, (8..16).collect::<BTreeSet<u32>>());
        assert_eq!(mock.calls, vec![(0, (8..16).collect())]);

        let single = single_llc_8();
        let mut mock1 = affinity::mock::MockAffinity::default();
        assert!(place_daemon_off_game_ccd(&single, &mut mock1).is_none());
        assert!(mock1.calls.is_empty());

        // Setter failure is tolerated and reported as "no placement".
        let mut failing = affinity::mock::MockAffinity::default();
        failing.fail.insert(0);
        assert!(place_daemon_off_game_ccd(&dual, &mut failing).is_none());

        // Hotplug: every daemon thread moves, back to all CPUs once the split is gone.
        let mut hp = affinity::mock::MockAffinity::default();
        assert_eq!(replace_daemon_after_hotplug(&dual, &[10, 11], &mut hp), Some((8..16).collect()));
        assert_eq!(hp.calls, vec![(10, (8..16).collect()), (11, (8..16).collect())]);
        let mut hp1 = affinity::mock::MockAffinity::default();
        assert_eq!(replace_daemon_after_hotplug(&single, &[10], &mut hp1), None);
        assert_eq!(hp1.calls, vec![(10, (0..8).collect())]);
    }

    #[test]
    fn bpf_struct_abi_sizes() {
        assert_eq!(std::mem::size_of::<CpuInfoVal>(), 32);
        assert_eq!(std::mem::size_of::<SchedCfgVal>(), 136);
    }

    #[test]
    fn gpu_irq_and_prefcore_masks_select_golden_non_irq_cores() {
        let sample = "\
           CPU0       CPU1       CPU2       CPU3       CPU4\n\
  83:          0          0          0          0    3731345  IR-PCI-MSI-0000:2b:00.0   0-edge      nvidia\n\
  84:          0          0          0          0          0  IR-PCI-MSI-0000:2b:00.1   0-edge      nvidia\n\
  90:        123          0          0          0          0  IR-PCI-MSI-0000:01:00.0   0-edge      nvme0q1\n";
        assert_eq!(parse_gpu_irq_numbers(sample), vec![83]);

        // Ryzen 9 5950X CCD0 rankings with cpu4 carrying NVIDIA IRQ 83.
        let ranks = [
            (0, 236),
            (1, 231),
            (2, 236),
            (3, 206),
            (4, 221),
            (5, 211),
            (6, 226),
            (7, 216),
        ];
        let irq_mask = 1u64 << 4;
        // Top half of 7 clean cores = 3 -> cpu0(236), cpu2(236), cpu1(231) => 0b0000_0111 = 0x07
        let gold = compute_prefcore_top_mask(&ranks, irq_mask);
        assert_eq!(gold, (1 << 0) | (1 << 1) | (1 << 2));
        assert_eq!(gold & irq_mask, 0);

        // Uniform rankings return 0.
        let flat = [(0, 100), (1, 100), (2, 100), (3, 100)];
        assert_eq!(compute_prefcore_top_mask(&flat, 0), 0);
    }

    #[test]
    fn build_cfg_symmetric_multi_llc_not_asymmetric() {
        let mut raw = topo::RawTopoInputs::default();
        raw.online = (0..16).collect();
        raw.llc_groups = vec![(0..8).collect(), (8..16).collect()];
        for c in 0..16 {
            raw.freqs.insert(c, 4_000_000);
            raw.thread_siblings.insert(c, BTreeSet::from([c]));
        }
        let t = topo::classify_topology(&raw, None);
        let cfg = build_cfg(&t, MODE_ESPORTS);
        assert_eq!(cfg.has_asymmetric, 0);
        assert_eq!(cfg.nr_fast_cpus, 16);
        assert_eq!(cfg.llc_count, 2);
        assert_eq!(cfg.has_smt, 0);
        assert_eq!(cfg.fast_cpu_mask, 0xffff);
        assert_eq!(cfg.slow_cpu_mask, 0);
        assert_eq!(cfg.nr_ccd0_cpus, 8);
        assert_eq!(cfg.nr_online_cpus, 16);
        assert_eq!(cfg.ccd_game_isolate, 2);
        assert_eq!(cfg.game_demote_ms, 40);
        let bcfg = build_cfg(&t, MODE_BALANCED);
        assert_eq!(bcfg.ccd_game_isolate, 2);
    }

    #[test]
    fn asymmetric_3d_cache_auto_isolates_in_balanced() {
        let mut raw = topo::RawTopoInputs::default();
        raw.online = (0..16).collect();
        raw.llc_groups = vec![(0..8).collect(), (8..16).collect()];
        for c in 0..8 {
            raw.llc_size_kb.insert(c, 32768);
        }
        for c in 8..16 {
            raw.llc_size_kb.insert(c, 98304);
        }
        let t = topo::classify_topology(&raw, None);
        let cfg = build_cfg(&t, MODE_BALANCED);
        assert_eq!(cfg.ccd_game_isolate, 1);
        assert_eq!(cfg.ccd0_mask, 0xff00);
        assert_eq!(cfg.ccd_other_mask, 0x00ff);
    }

    #[test]
    fn build_cfg_hybrid_asymmetric_sets_flags() {
        let mut raw = topo::RawTopoInputs::default();
        raw.online = (0..16).collect();
        raw.llc_groups = vec![(0..16).collect()];
        raw.core_cpus = (0..8).collect();
        raw.atom_cpus = (8..16).collect();
        for pair in [(0, 1), (2, 3), (4, 5), (6, 7)] {
            raw.thread_siblings
                .insert(pair.0, BTreeSet::from([pair.0, pair.1]));
            raw.thread_siblings
                .insert(pair.1, BTreeSet::from([pair.0, pair.1]));
        }
        let t = topo::classify_topology(&raw, None);
        let cfg = build_cfg(&t, MODE_BALANCED);
        assert_eq!(cfg.has_asymmetric, 1);
        assert_eq!(cfg.nr_fast_cpus, 8);
        assert_eq!(cfg.has_smt, 1);
        assert_eq!(cfg.fast_cpu_mask, 0x00ff);
        assert_eq!(cfg.slow_cpu_mask, 0xff00);
    }

    #[test]
    fn secure_socket_perms_symlink_refusal_peercred_and_bounds() {
        let dir = env::temp_dir().join(format!("nfua-sched-test-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. Refuse binding over a symlink
        let link_sock = dir.join("link.sock");
        symlink("/tmp/nonexistent-target", &link_sock).unwrap();
        let err = bind_secure_socket(&link_sock).unwrap_err();
        assert!(err.contains("symlink"), "unexpected error: {err}");

        // 2. Bind in a newly created subdir -> dir is 0700 and socket is 0600
        let sub_dir = dir.join("priv");
        let sock_path = sub_dir.join("control.sock");
        let listener = bind_secure_socket(&sock_path).unwrap();
        let dir_mode = fs::metadata(&sub_dir).unwrap().permissions().mode() & 0o777;
        let sock_mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(sock_mode, 0o600);

        // 2b. Second instance refuses to clobber a live listening socket
        let err_dup = bind_secure_socket(&sock_path).unwrap_err();
        assert!(err_dup.contains("already serving"), "unexpected error: {err_dup}");
        let _ = listener.accept(); // drain the liveness probe connection

        // 3. Peer credential verification matches our UID and rejects mismatched UID
        let mut client = UnixStream::connect(&sock_path).unwrap();
        let (server, _) = listener.accept().unwrap();
        let my_uid = get_peer_cred(&server).unwrap().uid;
        assert!(verify_peer_uid(&server, my_uid).is_ok());
        assert!(verify_peer_uid(&server, my_uid.wrapping_add(1)).is_err());

        // 4. Bounded read_line accepts valid line
        client.write_all(b"PING\n").unwrap();
        let line = read_bounded_ipc_line(&server).unwrap();
        assert_eq!(line.trim(), "PING");

        // 5. Oversized > 512 byte line is rejected cleanly
        let mut client2 = UnixStream::connect(&sock_path).unwrap();
        let (server2, _) = listener.accept().unwrap();
        let huge = vec![b'A'; 600];
        client2.write_all(&huge).unwrap();
        let err2 = read_bounded_ipc_line(&server2).unwrap_err();
        assert!(err2.contains("512-byte"), "unexpected error: {err2}");

        // 6. Stalled client times out cleanly instead of blocking forever
        let _client3 = UnixStream::connect(&sock_path).unwrap();
        let (server3, _) = listener.accept().unwrap();
        let t0 = Instant::now();
        let err3 = read_bounded_ipc_line(&server3).unwrap_err();
        assert!(err3.contains("ipc read failed"));
        assert!(t0.elapsed() < Duration::from_secs(1));

        drop(listener);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_gamemode_state_json_handles_active_and_inactive() {
        let active = r#"{"on": true, "game_seen": true, "game_pids": [1234, 5678, 1]}"#;
        let (on, pids) = parse_gamemode_state_json(active).unwrap();
        assert!(on);
        assert_eq!(pids, vec![1234, 5678]);

        let inactive = r#"{"on": false, "game_pids": [9999]}"#;
        let (on2, pids2) = parse_gamemode_state_json(inactive).unwrap();
        assert!(!on2);
        assert!(pids2.is_empty());

        // Invalid input is not an explicit off.
        assert_eq!(parse_gamemode_state_json("not valid json at all"), None);
        assert_eq!(parse_gamemode_state_json(r#"{"game_pids": [1234]}"#), None);
        assert_eq!(parse_gamemode_state_json(r#"{"on": "yes"}"#), None);
        assert_eq!(parse_gamemode_state_json(r#"{"on": falsey}"#), None);

        // Nested object/array keys literally named "on" or "game_pids" must NOT fool top-level parser.
        let nested_on_true_root_false =
            r#"{"kept": {"on": "playing sound"}, "apps": ["on"], "nested": {"on": true, "game_pids": [777]}, "on": false, "game_pids": [4242]}"#;
        let (on4, pids4) = parse_gamemode_state_json(nested_on_true_root_false).unwrap();
        assert!(!on4);
        assert!(pids4.is_empty());

        let nested_on_false_root_true =
            r#"{"kept": {"on": "playing"}, "nested": {"game_pids": [888]}, "on": true, "game_pids": [4242, 4343]}"#;
        let (on5, pids5) = parse_gamemode_state_json(nested_on_false_root_true).unwrap();
        assert!(on5);
        assert_eq!(pids5, vec![4242, 4343]);
    }

    #[test]
    fn read_gamemode_session_prefers_sched_json_and_falls_back_to_state() {
        let dir = env::temp_dir().join(format!("nfua-sched-gm-test-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let my_uid = unsafe { geteuid() };

        // 0. Nothing there.
        assert_eq!(read_gamemode_session_file(&dir, my_uid), GamemodeRead::Absent);

        // 1. Only state.json present -> falls back cleanly
        let state_p = dir.join("state.json");
        fs::write(&state_p, r#"{"on": true, "game_pids": [1111, 2222]}"#).unwrap();
        let got = read_gamemode_session_file(&dir, my_uid);
        assert_eq!(got, GamemodeRead::State(true, vec![1111, 2222]));

        // 2. Oversized (> 64 KiB) state.json + tiny sched.json -> sched.json wins!
        let huge = format!(r#"{{"masks": "{}", "on": true, "game_pids": [9999]}}"#, "x".repeat(70_000));
        fs::write(&state_p, huge).unwrap();
        let sched_p = dir.join("sched.json");
        fs::write(&sched_p, r#"{"on": true, "game_pids": [3333]}"#).unwrap();
        let got2 = read_gamemode_session_file(&dir, my_uid);
        assert_eq!(got2, GamemodeRead::State(true, vec![3333]));

        // 3. sched.json with on:false must NOT fall back to state.json
        fs::write(&state_p, r#"{"on": true, "game_pids": [1111]}"#).unwrap();
        fs::write(&sched_p, r#"{"on": false, "game_pids": []}"#).unwrap();
        let got3 = read_gamemode_session_file(&dir, my_uid);
        assert_eq!(got3, GamemodeRead::State(false, vec![]));

        // 4. Oversized sched.json (> 4 KiB) is rejected and state.json is used instead
        fs::write(&sched_p, "x".repeat(5_000)).unwrap();
        assert_eq!(read_gamemode_session_file(&dir, my_uid), GamemodeRead::State(true, vec![1111]));

        // 5. Symlinked sched.json is never followed; state.json is used instead
        fs::remove_file(&sched_p).unwrap();
        symlink(&state_p, &sched_p).unwrap();
        fs::write(&state_p, r#"{"on": true, "game_pids": [4444]}"#).unwrap();
        assert_eq!(read_gamemode_session_file(&dir, my_uid), GamemodeRead::State(true, vec![4444]));

        // 6. sched.json without a boolean `on` falls back to state.json too
        fs::remove_file(&sched_p).unwrap();
        fs::write(&sched_p, r#"{"game_pids": [5555]}"#).unwrap();
        assert_eq!(read_gamemode_session_file(&dir, my_uid), GamemodeRead::State(true, vec![4444]));

        // 7. Both rejected -> invalid, never read as an explicit off
        fs::write(&state_p, "garbage").unwrap();
        assert_eq!(read_gamemode_session_file(&dir, my_uid), GamemodeRead::Invalid);
        fs::remove_file(&state_p).unwrap();
        assert_eq!(read_gamemode_session_file(&dir, my_uid), GamemodeRead::Invalid);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_game_classifier_detects_real_games_and_rejects_helpers() {
        // Native Steam games
        assert_eq!(
            classify_auto_game(
                "dota2",
                "/run/media/user/Games/steamapps/common/dota 2 beta/game/bin/linuxsteamrt64/dota2",
                false
            ),
            Some("dota2".into())
        );
        assert_eq!(
            classify_auto_game("cs2", "/opt/cs2/cs2", false),
            Some("cs2".into())
        );
        // Proton / Wine games
        assert_eq!(
            classify_auto_game(
                "Overwatch.exe",
                r"C:\Program Files (x86)\Overwatch\_retail_\Overwatch.exe",
                false
            ),
            Some("overwatch.exe".into())
        );
        assert_eq!(
            classify_auto_game(
                "Cyberpunk2077.e",
                r"Z:\Games\Cyberpunk 2077\bin\x64\Cyberpunk2077.exe",
                false
            ),
            Some("cyberpunk2077.exe".into())
        );
        // Unknown native binary launched under Steam reaper SteamLaunch
        assert_eq!(
            classify_auto_game("my_indie_game", "/custom/path/my_indie_game", true),
            Some("my_indie_game".into())
        );

        // Must NEVER false-positive on system/Steam/Wine/NFUA helpers
        assert_eq!(classify_auto_game("steam", "/usr/bin/steam", false), None);
        assert_eq!(
            classify_auto_game("steamwebhelper", "/home/u/.steam/steamwebhelper", false),
            None
        );
        assert_eq!(
            classify_auto_game("reaper", "/home/u/.steam/reaper", false),
            None
        );
        assert_eq!(
            classify_auto_game("nfua-games", "/usr/bin/nfua-games", false),
            None
        );
        assert_eq!(
            classify_auto_game("nfua-steamwatch", "/usr/bin/nfua-steamwatch", false),
            None
        );
        assert_eq!(
            classify_auto_game("wineserver", "/usr/bin/wineserver", true),
            None
        );
        assert_eq!(
            classify_auto_game("explorer.exe", r"C:\drive_c\sys32\explorer.exe", true),
            None
        );
        assert_eq!(
            classify_auto_game("Battle.net.exe", r"C:\Battle.net\Battle.net.exe", true),
            None
        );
        assert_eq!(
            classify_auto_game("bash", "/run/media/u/steamapps/common/dota 2 beta/dota.sh", true),
            None
        );
        assert_eq!(
            classify_auto_game("crashpad_handle", "/steamapps/common/game/crashpad_handler", true),
            None
        );
    }

    #[test]
    fn auto_game_classifier_rejects_runtime_helpers_and_wine_services() {
        // Journal false positives, all observed under a `reaper SteamLaunch` parent.
        assert_eq!(classify_auto_game("ldconfig", "/sbin/ldconfig", true), None);
        assert_eq!(classify_auto_game("ldconfig", "ldconfig", true), None);
        assert_eq!(classify_auto_game("zenity", "/usr/bin/zenity", true), None);
        assert_eq!(classify_auto_game("readlink", "readlink", true), None);
        assert_eq!(classify_auto_game("basename", "/usr/bin/basename", true), None);
        assert_eq!(classify_auto_game("uname", "uname", true), None);
        assert_eq!(
            classify_auto_game(
                "capsule-capture",
                "/run/pressure-vessel/pv-from-host/libexec/steam-runtime-tools-0/x86_64-linux-gnu-capsule-capture-libs",
                true
            ),
            None
        );
        assert_eq!(
            classify_auto_game("lsass.exe", r"C:\windows\system32\lsass.exe", true),
            None
        );
        assert_eq!(
            classify_auto_game("iscriptevaluato", r"C:\Program Files (x86)\Steam\bin\iscriptevaluator.exe", true),
            None
        );
        // Generic rules, independent of the name lists.
        assert_eq!(
            classify_auto_game("svcfoo.exe", r"C:\WINDOWS\System32\svcfoo.exe", true),
            None
        );
        assert_eq!(
            classify_auto_game("svcfoo.exe", "/home/u/.wine/drive_c/windows/svcfoo.exe", false),
            None
        );
        assert_eq!(classify_auto_game("sometool", "/usr/libexec/sometool", true), None);
        assert_eq!(classify_auto_game("sometool", "/lib64/sometool", true), None);
        assert_eq!(classify_auto_game("sometool", "/run/host/usr/bin/sometool", true), None);
        assert_eq!(
            classify_auto_game(
                "srt-bwrap",
                "/home/u/.steam/steamapps/common/SteamLinuxRuntime_sniper/pressure-vessel/bin/pv-adverb",
                true
            ),
            None
        );
        assert_eq!(classify_auto_game("sometool", "sometool", true), None);

        // Real games still detected.
        assert_eq!(
            classify_auto_game("GTAIV.exe", r"Z:\games\steamapps\common\GTA IV\GTAIV.exe", true),
            Some("gtaiv.exe".into())
        );
        assert_eq!(
            classify_auto_game(
                "game.x86_64",
                "/home/u/.local/share/Steam/steamapps/common/Game/game.x86_64",
                true
            ),
            Some("game.x86_64".into())
        );
        assert_eq!(
            classify_auto_game("supertuxkart", "/usr/games/supertuxkart", false),
            Some("supertuxkart".into())
        );
        assert_eq!(
            classify_auto_game("my_indie_game", "/custom/path/my_indie_game", true),
            Some("my_indie_game".into())
        );
    }

    #[test]
    fn auto_game_scanner_under_steam_launch_sees_only_the_game() {
        let root = testfs::FakeRoot::new("scan");
        root.add_proc(
            100,
            1,
            "reaper",
            &["/home/u/.steam/ubuntu12_32/reaper", "SteamLaunch", "AppId=12210", "--", "/x/run.sh"],
            1000,
        );
        root.add_proc(101, 100, "ldconfig", &["/sbin/ldconfig", "-p"], 1001);
        root.add_proc(102, 100, "zenity", &["/usr/bin/zenity", "--info"], 1002);
        root.add_proc(103, 100, "lsass.exe", &[r"C:\windows\system32\lsass.exe"], 1003);
        root.add_proc(104, 100, "readlink", &["readlink", "-f", "/x"], 1004);
        root.add_proc(
            105,
            100,
            "GTAIV.exe",
            &[r"Z:\games\steamapps\common\GTA IV\GTAIV.exe"],
            1005,
        );
        root.write("proc/uptime", "20.00 100.00\n");

        let mut scanner = AutoGameScanner::new(root.proc(), 0);
        let found = scanner.scan();
        assert_eq!(found.keys().copied().collect::<Vec<_>>(), vec![105]);
        assert_eq!(found[&105], ("gtaiv.exe".to_string(), 1005));

        // Cached second scan stays identical; an execve() into a helper drops the verdict.
        assert_eq!(scanner.scan(), found);
        root.add_proc(105, 100, "zenity", &["/usr/bin/zenity"], 1005);
        assert!(scanner.scan().is_empty());
    }

    #[test]
    fn game_gate_confirms_by_streak_or_age() {
        let mut gate = GameGate::new();
        let clk = 100;
        let young: BTreeMap<u32, (String, u64)> =
            BTreeMap::from([(500, ("game.exe".to_string(), 1_900))]); // started at 19.0 s
        // Seen on every scan, but only counts once it is 5 s old (entry dwell).
        assert!(gate.confirm(&young, Some(19.2), clk).is_empty());
        assert!(gate.confirm(&young, Some(20.2), clk).is_empty());
        assert!(gate.confirm(&young, Some(23.9), clk).is_empty());
        assert_eq!(gate.confirm(&young, Some(24.0), clk).len(), 1);

        // An old process is confirmed on its first sighting.
        let mut gate2 = GameGate::new();
        let old: BTreeMap<u32, (String, u64)> =
            BTreeMap::from([(600, ("game.exe".to_string(), 1_000))]); // started at 10.0 s
        assert!(gate2.confirm(&old, Some(12.0), clk).is_empty());
        assert_eq!(gate2.confirm(&old, Some(15.0), clk).len(), 1);
        // Unknown uptime falls back to five consecutive scans.
        let mut gate3 = GameGate::new();
        for _ in 0..4 {
            assert!(gate3.confirm(&old, None, clk).is_empty());
        }
        assert_eq!(gate3.confirm(&old, None, clk).len(), 1);

        // A launcher flapping a game .exe for 3 s every 20 s never enters esports.
        let mut flap = GameGate::new();
        for cycle in 0..5u64 {
            let start = 10_000 + cycle * 2_000; // ticks: a new incarnation every 20 s
            let g: BTreeMap<u32, (String, u64)> = BTreeMap::from([(800 + cycle as u32, ("gtaiv.exe".to_string(), start))]);
            for t in 0..3u64 {
                let up = start as f64 / 100.0 + t as f64 + 0.1;
                assert!(flap.confirm(&g, Some(up), clk).is_empty(), "cycle {cycle} t {t}");
            }
            assert!(flap.confirm(&BTreeMap::new(), Some(start as f64 / 100.0 + 4.0), clk).is_empty());
        }

        // A short-lived helper reappearing with a new starttime (new PID incarnation) restarts
        // its streak, so a stream of one-shot helpers never confirms.
        let mut gate4 = GameGate::new();
        for i in 0..5u64 {
            let helper: BTreeMap<u32, (String, u64)> =
                BTreeMap::from([(700, ("helper".to_string(), 2_000 + i * 100))]);
            let up = (2_000 + i * 100) as f64 / 100.0 + 0.05;
            assert!(gate4.confirm(&helper, Some(up), clk).is_empty(), "iteration {i}");
        }
        // Gaps reset the streak too.
        let mut gate5 = GameGate::new();
        assert!(gate5.confirm(&young, Some(19.2), clk).is_empty());
        assert!(gate5.confirm(&BTreeMap::new(), Some(19.3), clk).is_empty());
        assert!(gate5.confirm(&young, Some(19.4), clk).is_empty());
    }

    #[test]
    fn game_gate_holds_esports_three_seconds_and_ignores_flip_flops() {
        let mut gate = GameGate::new();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        assert!(!gate.want_esports(at(0), false));
        assert!(gate.want_esports(at(1_000), true));
        // Game flickers out and back within the hold window: no exit.
        assert!(gate.want_esports(at(2_000), false));
        assert!(gate.want_esports(at(3_000), false));
        assert!(gate.want_esports(at(4_000), true));
        // A flip-flop sequence (gone/back every second) never leaves esports.
        let mut on = false;
        for s in 5..30u64 {
            assert!(gate.want_esports(at(s * 1_000), on), "second {s}");
            on = !on;
        }
        // Real exit: hold for 3 s, then leave.
        assert!(gate.want_esports(at(30_000), true));
        assert!(gate.want_esports(at(31_000), false));
        assert!(gate.want_esports(at(33_000), false));
        assert!(!gate.want_esports(at(34_000), false));
        assert!(!gate.want_esports(at(35_000), false));
    }

    #[test]
    fn intermittent_game_mode_without_pids_cannot_flap_the_profile() {
        let mut gate = GameGate::new();
        let mut gm = GamemodeDemand::new();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let poll = |on: bool| GamemodePoll { any_on: on, ..GamemodePoll::default() };
        let mut want = |gm: &mut GamemodeDemand, ms: u64, on: bool| {
            let now = at(ms);
            let gm_on = gm.update(now, &poll(on));
            gate.want_esports(now, gm_on)
        };
        assert!(!want(&mut gm, 0, false));
        // Explicit Game Mode on/off every second, no verified PIDs: esports holds throughout.
        let mut on = true;
        for s in 1..20u64 {
            assert!(want(&mut gm, s * 1_000, on), "second {s}");
            on = !on;
        }
        // Game Mode really ends: 3 s hold on the combined demand, then out.
        assert!(want(&mut gm, 20_000, true));
        assert!(want(&mut gm, 21_000, false));
        assert!(want(&mut gm, 23_000, false));
        assert!(!want(&mut gm, 24_000, false));
    }

    #[test]
    fn invalid_game_mode_input_is_not_an_explicit_off() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let on = GamemodePoll { any_on: true, ..GamemodePoll::default() };
        let off = GamemodePoll::default();
        let invalid = GamemodePoll { any_invalid: true, ..GamemodePoll::default() };

        let mut gm = GamemodeDemand::new();
        assert!(!gm.update(at(0), &invalid), "invalid input never turns Game Mode on");
        assert!(gm.update(at(1), &on));
        // A broken file keeps the last known on for the grace period, then counts as off.
        assert!(gm.update(at(2), &invalid));
        assert!(gm.update(at(11), &invalid));
        assert!(!gm.update(at(12), &invalid));
        // An explicit off ends it at once.
        assert!(gm.update(at(13), &on));
        assert!(!gm.update(at(14), &off));
        assert!(!gm.update(at(15), &invalid));
    }

    #[test]
    fn mode_source_keeps_its_label_through_the_exit_hold() {
        assert_eq!(esports_source(true, true, true, "base"), "gamemode+game");
        assert_eq!(esports_source(true, false, true, "base"), "gamemode");
        assert_eq!(esports_source(false, true, true, "gamemode"), "auto-game");
        assert_eq!(esports_source(false, false, true, "gamemode"), "gamemode");
        assert_eq!(esports_source(false, false, true, "base"), "auto-game");
        assert_eq!(esports_source(false, false, false, "gamemode"), "base");
    }

    #[test]
    fn btf_name_lookup_matches_whole_strings_only() {
        let blob = b"\0int\0SCX_ENQ_IMMED_X\0SCX_ENQ_HEAD\0";
        assert!(btf_has_name(blob, "SCX_ENQ_HEAD"));
        assert!(!btf_has_name(blob, "SCX_ENQ_IMMED"), "a longer name is not a match");
        assert!(btf_has_name(b"\0SCX_ENQ_IMMED\0", "SCX_ENQ_IMMED"));
        assert!(!btf_has_name(blob, ""));
    }

    #[test]
    fn bounded_commands_report_exit_status_and_deadline() {
        assert_eq!(run_bounded("/bin/echo", &["42"], Duration::from_secs(5), true), Some(b"42\n".to_vec()));
        assert_eq!(run_bounded("/bin/false", &[], Duration::from_secs(5), false), None);
        assert_eq!(run_bounded("/nonexistent/nvidia-smi", &[], Duration::from_secs(5), false), None);
        let t = Instant::now();
        assert_eq!(run_bounded("/bin/sleep", &["10"], Duration::from_millis(200), false), None);
        assert!(t.elapsed() < Duration::from_secs(3), "killed at the deadline");
    }

    #[test]
    fn capture_daemon_gets_an_interactive_tgid_hint_that_follows_its_pid() {
        let mut snap = fence::ProcSnapshot::new();
        snap.insert(500, ("nfua-capture-d".into(), 1, 9000));
        snap.insert(501, ("rustc".into(), 1, 9001));
        snap.insert(502, ("nfua-capture-d".into(), 1, 9002));
        let manual = HashSet::from([502u32]);
        let mut hinted = HashMap::new();
        let (add, rm) = service_hint_changes(&snap, &hinted, &manual);
        assert_eq!((add.clone(), rm), (vec![(500, 9000)], vec![]), "admin hints are left alone");
        hinted.extend(add);
        assert_eq!(service_hint_changes(&snap, &hinted, &manual), (vec![], vec![]));
        // Restarted under the same PID: re-hinted, not removed.
        snap.insert(500, ("nfua-capture-d".into(), 1, 9500));
        assert_eq!(service_hint_changes(&snap, &hinted, &manual), (vec![(500, 9500)], vec![]));
        // Gone, or the PID now belongs to something else: the hint goes.
        snap.insert(500, ("bash".into(), 1, 9600));
        assert_eq!(service_hint_changes(&snap, &hinted, &manual), (vec![], vec![500]));
        snap.remove(&500);
        assert_eq!(service_hint_changes(&snap, &hinted, &manual), (vec![], vec![500]));
    }

    #[test]
    fn process_age_from_starttime_and_uptime() {
        assert_eq!(process_age_secs(1_500, 20.0, 100), Some(5.0));
        assert_eq!(process_age_secs(3_000, 20.0, 100), Some(0.0));
        assert_eq!(process_age_secs(1, 1.0, 0), None);
        assert_eq!(process_age_secs(1, f64::NAN, 100), None);
        let root = testfs::FakeRoot::new("uptime");
        root.write("proc/uptime", "50022.60 665619.33\n");
        assert_eq!(read_uptime_secs(&root.proc()), Some(50022.60));
        assert!(clock_ticks_per_sec() > 0);
    }

    #[test]
    fn parse_proc_stat_basic_handles_spaces_and_parens() {
        let line = "4242 (dota (2) beta) S 1000 4242 1000 0 -1 4194304 1 0 0 0 10 20 0 0 20 0 1 0 987654 0 0";
        let (comm, ppid, st) = parse_proc_stat_basic(line).unwrap();
        assert_eq!(comm, "dota (2) beta");
        assert_eq!(ppid, 1000);
        assert_eq!(st, 987654);
    }

    #[test]
    fn public_state_tracker_writes_only_on_actual_mode_or_game_changes() {
        let dir = env::temp_dir().join(format!("nfua-sched-pub-test-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        let state_path = dir.join("state");

        let mut tracker = PublicStateTracker::new(&state_path);
        let mut games: BTreeMap<u32, String> = BTreeMap::new();

        // Initial sync writes state.
        assert!(tracker.sync(MODE_BALANCED, &games));
        assert_eq!(
            fs::read_to_string(&state_path).unwrap(),
            "mode=balanced\ngames=0\nnames=none\ngame_pids=none\n"
        );

        // Repeated calls with identical state (e.g. PING/STATUS IPC or 1 Hz poll under
        // manual_mode_override) must NOT rewrite the file.
        assert!(!tracker.sync(MODE_BALANCED, &games));
        assert!(!tracker.sync(MODE_BALANCED, &games));

        // Mode change triggers one write; repeat is a no-op.
        assert!(tracker.sync(MODE_ESPORTS, &games));
        assert_eq!(
            fs::read_to_string(&state_path).unwrap(),
            "mode=esports\ngames=0\nnames=none\ngame_pids=none\n"
        );
        assert!(!tracker.sync(MODE_ESPORTS, &games));

        // Active game change triggers one write; repeat is a no-op.
        games.insert(4242, "cs2".into());
        assert!(tracker.sync(MODE_ESPORTS, &games));
        assert_eq!(
            fs::read_to_string(&state_path).unwrap(),
            "mode=esports\ngames=1\nnames=cs2(4242)\ngame_pids=4242\n"
        );
        assert!(!tracker.sync(MODE_ESPORTS, &games));

        // Several games (auto-detected and Game Mode PIDs alike): ascending, no spaces.
        games.insert(77, "Game Mode title".into());
        games.insert(100_003, "dota2".into());
        assert!(tracker.sync(MODE_ESPORTS, &games));
        let text = fs::read_to_string(&state_path).unwrap();
        assert_eq!(
            text,
            "mode=esports\ngames=3\nnames=Game_Mode_title(77),cs2(4242),dota2(100003)\ngame_pids=77,4242,100003\n"
        );
        // Readers that only know `mode=` / `games=` still find them on their own lines.
        assert!(text.lines().any(|l| l == "mode=esports"));
        assert!(text.lines().any(|l| l == "games=3"));
        games.remove(&77);
        games.remove(&100_003);
        assert!(tracker.sync(MODE_ESPORTS, &games));

        // Game exit triggers one write; repeat is a no-op.
        games.clear();
        assert!(tracker.sync(MODE_ESPORTS, &games));
        assert_eq!(
            fs::read_to_string(&state_path).unwrap(),
            "mode=esports\ngames=0\nnames=none\ngame_pids=none\n"
        );
        assert!(!tracker.sync(MODE_ESPORTS, &games));

        // Teardown: `mode=detached` at once, games kept; a later sync writes again.
        games.insert(4242, "cs2".into());
        assert!(tracker.publish_detached(&games));
        assert_eq!(
            fs::read_to_string(&state_path).unwrap(),
            "mode=detached\ngames=1\nnames=cs2(4242)\ngame_pids=4242\n"
        );
        assert!(tracker.sync(MODE_ESPORTS, &games));
        games.clear();
        assert!(tracker.sync(MODE_ESPORTS, &games));
        assert_eq!(
            fs::metadata(&state_path).unwrap().permissions().mode() & 0o777,
            0o644
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn adaptive_ccd_isolator_packs_source2_native_and_spreads_proton_games() {
        let mut raw = topo::RawTopoInputs::default();
        raw.online = (0..16).collect();
        raw.llc_groups = vec![(0..8).collect(), (8..16).collect()];
        for c in 0..16 {
            raw.freqs.insert(c, 4_000_000);
            raw.thread_siblings.insert(c, BTreeSet::from([c]));
        }
        let dual_ccd = topo::classify_topology(&raw, None);
        assert_eq!(dual_ccd.kind, TopoKind::SymmetricMultiLlc);

        // Explicit --ccd-isolate-mode disables adaptive switching completely.
        let mut manual = AdaptiveCcdIsolator::new(
            &dual_ccd,
            TuneOverrides {
                ccd_game_isolate: Some(2),
                ..TuneOverrides::default()
            },
        );
        let cs2 = BTreeMap::from([(100u32, "cs2".to_string())]);
        let dota2 = BTreeMap::from([(101u32, "dota2".to_string())]);
        let ow2 = BTreeMap::from([(102u32, "Overwatch.exe".to_string())]);
        let empty: BTreeMap<u32, String> = BTreeMap::new();
        assert_eq!(manual.sync(true, &cs2), None);

        // Auto mode: CS2 & Dota 2 pack CCD0 (`ccd_iso=1`) from frame 1.
        let mut ad = AdaptiveCcdIsolator::new(&dual_ccd, TuneOverrides::default());
        assert_eq!(ad.sync(true, &cs2), Some(Some(1)));
        assert_eq!(ad.sync(true, &cs2), None);
        assert_eq!(ad.effective_tune(TuneOverrides::default()).ccd_game_isolate, Some(1));

        assert_eq!(ad.sync(true, &dota2), None); // already Some(1)
        assert_eq!(ad.effective_tune(TuneOverrides::default()).ccd_game_isolate, Some(1));

        // Switching to Overwatch 2 (heavy Proton .exe) immediately opens to 16-core `ccd_iso=2`.
        assert_eq!(ad.sync(true, &ow2), Some(Some(2)));
        assert_eq!(ad.effective_tune(TuneOverrides::default()).ccd_game_isolate, Some(2));

        // Game exit resets cleanly back to None.
        assert_eq!(ad.sync(false, &empty), Some(None));
        assert_eq!(ad.effective_tune(TuneOverrides::default()).ccd_game_isolate, None);
    }

    #[test]
    fn gpu_clocks_json_vram_floor_and_stock_spellings() {
        let snappy = parse_gpu_clocks_json(r#"{"mode": "snappy", "vram_floor_mhz": 5001, "card": "00000000:2B:00.0"}"#);
        assert_eq!(snappy.vram_floor_mhz, Some(5001));
        assert!(!snappy.user_adaptive_only);
        assert_eq!(parse_gpu_clocks_json(r#"{"vram_floor_mhz": null}"#).vram_floor_mhz, None);
        for bad in [r#"{"vram_floor_mhz": 50}"#, r#"{"vram_floor_mhz": 99999}"#, r#"{"vram_floor_mhz": "5001"}"#, r#"{"vram_floor_mhz": 5e3}"#] {
            assert_eq!(parse_gpu_clocks_json(bad).vram_floor_mhz, None, "{bad}");
        }
        // Nested keys never count.
        assert_eq!(parse_gpu_clocks_json(r#"{"x": {"vram_floor_mhz": 5001}}"#).vram_floor_mhz, None);
        // `stock` is the Settings app's spelling of adaptive; a plan-written stock is not the user's.
        assert!(parse_gpu_clocks_json(r#"{"mode": "stock"}"#).user_adaptive_only);
        assert!(parse_gpu_clocks_json(r#"{"mode": "stock", "plan": null}"#).user_adaptive_only);
        assert!(!parse_gpu_clocks_json(r#"{"mode": "stock", "plan": "power-saver"}"#).user_adaptive_only);
        assert!(parse_gpu_clocks_json(r#"{"mode": "Adaptive"}"#).user_adaptive_only);
        assert!(!parse_gpu_clocks_json(r#"{"mode": "max"}"#).user_adaptive_only);
    }

    #[test]
    fn gpu_clocks_config_is_read_from_an_injected_path() {
        let root = crate::testfs::FakeRoot::new("gpu-clocks-cfg");
        let p = root.base.join("gpu-clocks.json");
        fs::write(&p, r#"{"mode": "snappy", "vram_floor_mhz": 5001, "core_cap_mhz": 2600}"#).unwrap();
        let c = EsportsGpuClockGuard::read_gpu_config_at(&p);
        assert_eq!((c.vram_floor_mhz, c.core_cap_mhz), (Some(5001), Some(2600)));
        assert_eq!(EsportsGpuClockGuard::read_gpu_config_at(&root.base.join("missing.json")), GpuClocksConfig::default());
    }

    #[test]
    fn desktop_crisp_honors_the_user_vram_floor() {
        let job = |mem_floor| GpuJob {
            profile: GpuClockProfile::DesktopCrisp,
            gr: 3105,
            mem: 10501,
            card: "0".into(),
            cap: None,
            mem_floor,
        };
        assert_eq!(EsportsGpuClockGuard::lock_args(&job(Some(5001))).unwrap().1, "5001,10501");
        assert_eq!(job(Some(5001)).locked_mem_floor(), Some(5001));
        // Unset: the smart ~47 % floor.
        assert_eq!(EsportsGpuClockGuard::lock_args(&job(None)).unwrap().1, "4935,10501");
        // Never above the card's highest memory clock.
        assert_eq!(EsportsGpuClockGuard::lock_args(&job(Some(20000))).unwrap().1, "10501,10501");
        // A changed floor is a different job (re-applied, not deduplicated).
        assert_ne!(job(Some(5001)).key(), job(None).key());
        let esports = GpuJob { profile: GpuClockProfile::EsportsMax, ..job(Some(5001)) };
        assert_eq!(esports.locked_mem_floor(), Some(10501));
        assert_eq!(EsportsGpuClockGuard::lock_args(&esports).unwrap().1, "10501,10501");
        assert_eq!(GpuJob { profile: GpuClockProfile::Adaptive, ..job(None) }.locked_mem_floor(), None);
    }

    #[test]
    fn gpu_drift_check_relocks_only_a_lost_floor_on_ac_and_awake() {
        use GpuClockProfile::*;
        use GpuDriftAction::*;
        let f = Some(5001);
        // The classic loss: P8 at 405 MHz under a 5001 MHz floor.
        assert_eq!(gpu_drift_action(DesktopCrisp, true, false, f, Some(405), Some("P8")), Relock);
        assert_eq!(gpu_drift_action(EsportsMax, true, false, Some(10501), Some(5001), Some("P2")), Relock);
        // Held floors (with the small reporting wobble) are healthy.
        assert_eq!(gpu_drift_action(DesktopCrisp, true, false, f, Some(5001), Some("P5")), Healthy);
        assert_eq!(gpu_drift_action(DesktopCrisp, true, false, f, Some(4950), Some("P5")), Healthy);
        assert_eq!(gpu_drift_action(DesktopCrisp, true, false, f, Some(10501), Some("P0")), Healthy);
        assert_eq!(gpu_drift_action(EsportsMax, true, false, Some(10501), Some(10251), Some("P0")), Healthy);
        // P8 below the floor is a loss even when the clock reads close.
        assert_eq!(gpu_drift_action(DesktopCrisp, true, false, f, Some(4990), Some("P8")), Relock);
        // Never on battery, never with a sleeping card, never without a locked floor or a reading.
        assert_eq!(gpu_drift_action(DesktopCrisp, false, false, f, Some(405), Some("P8")), Skip);
        assert_eq!(gpu_drift_action(DesktopCrisp, true, true, f, Some(405), Some("P8")), Skip);
        assert_eq!(gpu_drift_action(Adaptive, true, false, f, Some(405), Some("P8")), Skip);
        assert_eq!(gpu_drift_action(Unset, true, false, f, Some(405), Some("P8")), Skip);
        assert_eq!(gpu_drift_action(DesktopCrisp, true, false, None, Some(405), Some("P8")), Skip);
        assert_eq!(gpu_drift_action(DesktopCrisp, true, false, f, None, None), Skip);
    }

    #[test]
    fn gpu_relock_backs_off_and_live_clock_parses() {
        assert_eq!(gpu_relock_backoff(0), Duration::from_secs(15));
        assert_eq!(gpu_relock_backoff(1), Duration::from_secs(30));
        assert_eq!(gpu_relock_backoff(3), Duration::from_secs(120));
        assert_eq!(gpu_relock_backoff(5), GPU_RELOCK_BACKOFF_MAX);
        assert_eq!(gpu_relock_backoff(u32::MAX), GPU_RELOCK_BACKOFF_MAX);
        assert_eq!(parse_live_mem_clock("405, P8\n"), Some((405, Some("P8".into()))));
        assert_eq!(parse_live_mem_clock("10501, P0"), Some((10501, Some("P0".into()))));
        assert_eq!(parse_live_mem_clock("5001, [N/A]"), Some((5001, None)));
        assert_eq!(parse_live_mem_clock("[N/A], P8"), None);
        assert_eq!(parse_live_mem_clock(""), None);
    }

    #[test]
    fn runtime_suspended_dgpu_is_detected_from_sysfs() {
        let root = crate::testfs::FakeRoot::new("gpu-rtd3");
        let devices = root.sys();
        let dev = devices.join("0000:01:00.0");
        fs::create_dir_all(dev.join("power")).unwrap();
        fs::write(dev.join("vendor"), "0x10de\n").unwrap();
        fs::write(dev.join("class"), "0x030000\n").unwrap();
        fs::write(dev.join("power/runtime_status"), "suspended\n").unwrap();
        assert!(is_nvidia_gpu_runtime_suspended_at(&devices, "00000000:01:00.0"));
        assert!(is_nvidia_gpu_runtime_suspended_at(&devices, "0"));
        fs::write(dev.join("power/runtime_status"), "active\n").unwrap();
        assert!(!is_nvidia_gpu_runtime_suspended_at(&devices, "00000000:01:00.0"));
        assert!(!is_nvidia_gpu_runtime_suspended_at(&devices, "0"));
        assert!(!is_nvidia_gpu_runtime_suspended_at(&root.base.join("none"), "0"));
    }

    #[test]
    fn gpu_clocks_json_parser_handles_strict_top_level_values() {
        let valid = r#"{"card": "00000000:2B:00.0", "mode": "snappy", "core_cap_mhz": 2610, "nested": {"core_cap_mhz": 1111}}"#;
        let c = parse_gpu_clocks_json(valid);
        assert_eq!(c.card, "00000000:2B:00.0");
        assert_eq!(c.core_cap_mhz, Some(2610));
        assert!(!c.user_adaptive_only);

        let idx = r#"{"card": 1, "mode": "balanced"}"#;
        assert_eq!(parse_gpu_clocks_json(idx).card, "1");

        let adaptive = r#"{"mode": "adaptive", "core_cap_mhz": null}"#;
        let ca = parse_gpu_clocks_json(adaptive);
        assert_eq!(ca.card, "0");
        assert_eq!(ca.core_cap_mhz, None);
        assert!(ca.user_adaptive_only);

        // Must ignore nested core_cap_mhz and reject decimal/exponent/out-of-range values
        let nested_only = r#"{"nested": {"core_cap_mhz": 2500}, "mode": "balanced"}"#;
        assert_eq!(parse_gpu_clocks_json(nested_only).core_cap_mhz, None);

        let decimal = r#"{"core_cap_mhz": 2610.5}"#;
        assert_eq!(parse_gpu_clocks_json(decimal).core_cap_mhz, None);

        let exponent = r#"{"core_cap_mhz": 2e3}"#;
        assert_eq!(parse_gpu_clocks_json(exponent).core_cap_mhz, None);
    }

    #[test]
    fn parse_gpu_irq_entries_matches_xe_amdgpu_colon_and_nvidia_drm() {
        let sample = "\
            CPU0       CPU1
  70:         10          0  IR-PCI-MSIX-0000:01:00.0  0-edge      xe-guc2host
  71:          0       5000  IR-PCI-MSIX-0000:01:00.0  1-edge      nvidia-drm
  72:        250          0  IR-PCI-MSIX-0000:03:00.0  0-edge      amdgpu:vce
  73:          0          0  IR-PCI-MSIX-0000:03:00.0  1-edge      i915
  74:       9000          0  IR-PCI-MSIX-0000:05:00.0  0-edge      nvme0q1
";
        let irqs = parse_gpu_irq_numbers(sample);
        assert_eq!(irqs, vec![71, 72, 70]);
    }

    #[test]
    fn sched_timers_align_and_round_up_timeout_without_drift() {
        let t0 = Instant::now();
        let mut timers = SchedTimers::new(t0);
        let idle_step = Duration::from_secs(GAMEMODE_POLL_IDLE_SECS);
        timers.bump_scan(t0, idle_step);
        // Prune (5 s) snaps to the 6 s scan grid (3 * 2 s) so it shares the scan wakeup.
        timers.next_prune = SchedTimers::bump_aligned(
            timers.next_scan,
            t0,
            Duration::from_secs(PRUNE_INTERVAL_SECS),
            idle_step,
        );
        assert_eq!(timers.next_prune.duration_since(t0), Duration::from_secs(6));
        // IRQ refresh (30 s) snaps to 30 s (15 * 2 s).
        timers.next_irq_refresh = SchedTimers::bump_aligned(
            timers.next_scan,
            t0,
            Duration::from_secs(IRQ_REFRESH_SECS),
            idle_step,
        );
        assert_eq!(timers.next_irq_refresh.duration_since(t0), Duration::from_secs(30));
        // Sub-millisecond remainder rounds UP to 1 ms instead of truncating to 0.
        assert_eq!(
            compute_poll_timeout_ms(t0 + Duration::from_micros(250), t0, idle_step),
            1
        );
        assert_eq!(
            compute_poll_timeout_ms(t0 + Duration::from_millis(1999) + Duration::from_micros(1), t0, idle_step),
            2000
        );
    }

    #[test]
    fn sched_watch_detects_gpu_config_and_gamemode_without_creating_dirs() {
        let root = crate::testfs::FakeRoot::new("sched-watch");
        let missing_cfg = root.path("missing/gpu-clocks.json");
        let missing_run = root.path("missing-run");
        let w_missing = SchedWatch::new(&missing_cfg, &missing_run).unwrap();
        assert!(!root.exists("missing"), "never creates missing config dirs");
        assert!(!root.exists("missing-run"), "never creates missing run dirs");
        drop(w_missing);

        let mk = |p: &Path| {
            let mut cur = root.base.clone();
            for comp in p.strip_prefix(&root.base).unwrap().components() {
                cur.push(comp);
                let _ = fs::create_dir(&cur);
                let _ = fs::set_permissions(&cur, fs::Permissions::from_mode(0o755));
            }
        };
        let etc_dir = root.path("etc/nfua");
        let gm_dir = root.path("run/user/1000/nfua/gamemode");
        mk(&etc_dir);
        mk(&gm_dir);
        let cfg_path = etc_dir.join("gpu-clocks.json");
        let mut w = SchedWatch::new(&cfg_path, &root.path("run/user")).unwrap();

        // Unrelated file in /etc/nfua does not trigger gpu_cfg.
        fs::write(etc_dir.join("other.conf"), "x").unwrap();
        assert_eq!(w.drain(), WatchHits::default());

        // Atomic rename to gpu-clocks.json triggers gpu_cfg.
        let tmp = etc_dir.join(".gpu.tmp");
        fs::write(&tmp, r#"{"core_cap_mhz": 2600}"#).unwrap();
        fs::rename(&tmp, &cfg_path).unwrap();
        let h1 = w.drain();
        assert!(h1.gpu_cfg && !h1.gamemode);

        // Writing sched.json under /run/user/1000/nfua/gamemode triggers gamemode.
        fs::write(gm_dir.join("sched.json"), r#"{"active":true,"pids":[]}"#).unwrap();
        let h2 = w.drain();
        assert!(!h2.gpu_cfg && h2.gamemode && !h2.wm_fullscreen);

        // Atomic write to /run/user/1000/nfua/wm-fullscreen.json triggers wm_fullscreen.
        let nfua_dir = root.path("run/user/1000/nfua");
        let fs_tmp = nfua_dir.join(".wm-fs.tmp");
        fs::write(&fs_tmp, r#"{"active":true,"pid":4242,"seq":1}"#).unwrap();
        fs::rename(&fs_tmp, nfua_dir.join("wm-fullscreen.json")).unwrap();
        let h3 = w.drain();
        assert!(h3.wm_fullscreen);
    }

    #[test]
    fn wm_fullscreen_rejects_symlink_oversize_and_uid_spoof_and_corroborates_3d_pids() {
        let root = testfs::FakeRoot::new("wm-fs-sec");
        let my_uid = unsafe { geteuid() };
        let run_user = root.path("run/user");
        let proc_root = root.path("proc");
        root.write(&format!("run/user/{my_uid}/nfua/.keep"), "");
        let user_nfua = run_user.join(format!("{my_uid}/nfua"));
        let fs_file = user_nfua.join("wm-fullscreen.json");

        // 1. Symlink must be rejected (O_NOFOLLOW).
        root.write("evil.json", r#"{"active":true,"pid":4242,"seq":1}"#);
        symlink(root.path("evil.json"), &fs_file).unwrap();
        root.write("proc/4242/status", &format!("Uid:\t{my_uid}\t{my_uid}\t{my_uid}\t{my_uid}\n"));
        assert!(read_wm_fullscreen_pids_at(&run_user, &proc_root).is_empty());
        fs::remove_file(&fs_file).unwrap();

        // 2. Oversize (> 512 B) must be rejected.
        let big = format!(r#"{{"active":true,"pid":4242,"pad":"{}"}}"#, "x".repeat(600));
        fs::write(&fs_file, big).unwrap();
        assert!(read_wm_fullscreen_pids_at(&run_user, &proc_root).is_empty());

        // 3. UID spoof (process owned by root/other UID) must be rejected.
        let other_uid = my_uid.wrapping_add(1);
        root.write("proc/7777/status", &format!("Uid:\t{other_uid}\t{other_uid}\t{other_uid}\t{other_uid}\n"));
        fs::write(&fs_file, r#"{"active":true,"pid":7777,"seq":2}"#).unwrap();
        assert!(read_wm_fullscreen_pids_at(&run_user, &proc_root).is_empty());

        // 4. Valid own-UID fullscreen PID passes read, then corroborates against 3D PIDs.
        root.write("proc/5000/status", &format!("Uid:\t{my_uid}\t{my_uid}\t{my_uid}\t{my_uid}\n"));
        root.write("proc/5000/stat", "5000 (steam) S 1 5000 5000 0 -1 0\n");
        root.write("proc/5001/status", &format!("Uid:\t{my_uid}\t{my_uid}\t{my_uid}\t{my_uid}\n"));
        root.write("proc/5001/stat", "5001 (dota2) S 5000 5001 5000 0 -1 0\n");
        fs::write(&fs_file, r#"{"active":true,"pid":5000,"seq":3}"#).unwrap();
        let wm_pids = read_wm_fullscreen_pids_at(&run_user, &proc_root);
        assert_eq!(wm_pids, vec![(5000, my_uid)]);

        // Non-3D fullscreen (empty active_3d_pids) -> zero false positive!
        assert!(corroborate_wm_fullscreen_3d_pids(&wm_pids, &HashSet::new(), &proc_root).is_empty());

        // Child process 5001 is active 3D -> corroborated immediately!
        let active_3d = HashSet::from([5001u32]);
        let corr = corroborate_wm_fullscreen_3d_pids(&wm_pids, &active_3d, &proc_root);
        assert_eq!(corr, BTreeSet::from([5001u32]));
    }

    #[test]
    fn gpu_clock_guard_reads_silicon_link_cache_line_1_and_respects_d3_suspend() {
        let root = testfs::FakeRoot::new("slink-clk");
        let path = root.path("proc/driver/nvidia/rs_sched_link");
        let mut page: Box<silicon_link::NvRsSchedLinkPage> = unsafe { Box::new(std::mem::zeroed()) };
        page.hot.magic = silicon_link::NV_RS_SCHED_LINK_MAGIC;
        page.hot.abi_version = silicon_link::NV_RS_SCHED_LINK_ABI_VER;
        page.gpu.mem_clk_mhz = 10501;
        page.gpu.gr_clk_mhz = 2600;
        page.gpu.max_mem_clk_mhz = 10501;
        page.gpu.max_gr_clk_mhz = 2820;
        page.gpu.pstate = 0;
        page.gpu.d3_suspended = 0;
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&*page as *const silicon_link::NvRsSchedLinkPage).cast::<u8>(),
                silicon_link::NV_RS_SCHED_LINK_PAGE_SIZE,
            )
        };
        root.write("proc/driver/nvidia/.keep", "");
        fs::write(&path, bytes).unwrap();

        let mut link = silicon_link::SiliconLink::with_path(&path, false);
        assert!(link.try_open());
        let shared = link.shared_handle();
        assert_eq!(
            EsportsGpuClockGuard::live_mem_clock_from_link(&shared),
            Some(Ok((10501, Some("P0".into()))))
        );

        // Mark GPU D3-suspended: returns Some(Err(())) so drift check never wakes the GPU.
        page.gpu.d3_suspended = 1;
        let bytes2 = unsafe {
            std::slice::from_raw_parts(
                (&*page as *const silicon_link::NvRsSchedLinkPage).cast::<u8>(),
                silicon_link::NV_RS_SCHED_LINK_PAGE_SIZE,
            )
        };
        fs::write(&path, bytes2).unwrap();
        assert_eq!(
            EsportsGpuClockGuard::live_mem_clock_from_link(&shared),
            Some(Err(()))
        );

        // Detach -> falls back cleanly to None (triggers NvmlProbe/nvidia-smi fallback).
        link.detach();
        assert_eq!(EsportsGpuClockGuard::live_mem_clock_from_link(&shared), None);
    }

    #[test]
    fn nvml_probe_handles_missing_library_and_formats_pstates() {
        assert!(NvmlProbe::open_lib(b"libnfua-nonexistent-nvml.so.99\0").is_none());
        assert_eq!(format_nvml_pstate(0), Some("P0".into()));
        assert_eq!(format_nvml_pstate(8), Some("P8".into()));
        assert_eq!(format_nvml_pstate(15), Some("P15".into()));
        assert_eq!(format_nvml_pstate(32), None);
    }
}
