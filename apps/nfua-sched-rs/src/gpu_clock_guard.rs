//! Zero-fork, event-driven in-process NVML GPU clock & thermal guard for `nfua-sched`.
//!
//! Replaces periodic `nvidia-smi` subprocess polling with direct `libnvidia-ml.so.1` FFI
//! (`dlopen`/`dlsym`) + Silicon Link Cache Line 1 telemetry:
//! - When `games == 0` (desktop idle): clocks remain unlocked (adaptive `~10 W` P8) and the
//!   background worker sleeps on a `Condvar` with **0 idle wakeups / 0 CPU overhead**.
//! - When `games > 0` on AC power: wakes immediately and locks the sweet-spot P0 min-GPCCLK floor
//!   (respecting any user `core_cap_mhz`, never exceeding it) plus max P0 memory clock so
//!   lightweight 30–40% load esports workloads cannot downclock mid-game.
//! - Monitors `gr_clk`, `mem_clk`, `pstate`, and GPU temperature while active: releases locks
//!   immediately at `temp >= 76 °C` (configurable `thermal_ceiling_c`) and re-engages only when
//!   `temp <= ceiling - 6 °C` (`70 °C` default hysteresis). Never disables HW thermal/power caps.
//! - On `games == 0` (after `1500 ms` grace) or daemon exit / `Drop` / `SIGTERM`: calls
//!   `nvmlDeviceResetGpuLockedClocks` + `nvmlDeviceResetMemoryLockedClocks` cleanly.

use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_uint, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::{
    find_top_level_json_field, is_nvidia_gpu_runtime_suspended, read_bounded_regular_file,
    safe_write, silicon_link, MAX_GPU_CLOCKS_CONFIG_BYTES,
};

/// System GPU clock policy file (shared with `nfua-helperd`'s `io.github.nfuaos.Gpu1`).
pub const GPU_CLOCKS_CONFIG_PATH: &str = "/etc/nfua/gpu-clocks.json";
/// Card whose clocks this daemon locked; a restart resets it (crash recovery).
pub const GPU_SAVED_STATE_PATH: &str = "/run/nfua-sched/gpu-locked";

/// Default software thermal ceiling (°C) above which clock locks are released immediately.
pub const DEFAULT_THERMAL_CEILING_C: u32 = 76;
/// Thermal hysteresis (°C): re-engage only after cooling at least this far below ceiling (`70 °C`).
pub const THERMAL_HYSTERESIS_C: u32 = 6;

/// Grace period after `games == 0` before resetting GPU/VRAM locked clocks back to idle P8.
pub const GPU_EXIT_GRACE: Duration = Duration::from_millis(1500);
/// Active-game telemetry/drift check interval (only used while `games > 0`; `0` idle wakeups!).
pub const GPU_ACTIVE_MONITOR_EVERY: Duration = Duration::from_secs(2);
/// Base wait between two re-lock attempts when the driver keeps refusing the floor.
pub const GPU_RELOCK_BACKOFF_BASE: Duration = Duration::from_secs(15);
/// Longest wait between two re-lock attempts when the driver keeps refusing the floor.
pub const GPU_RELOCK_BACKOFF_MAX: Duration = Duration::from_secs(300);

const RTLD_LAZY: c_int = 0x0001;
const RTLD_LOCAL: c_int = 0x0000;

const NVML_SUCCESS: c_int = 0;
const NVML_ERROR_NOT_SUPPORTED: c_int = 3;
const NVML_CLOCK_GRAPHICS: c_uint = 0;
const NVML_CLOCK_MEM: c_uint = 2;
const NVML_TEMPERATURE_GPU: c_uint = 0;

extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuClocksConfig {
    pub card: String,
    pub core_cap_mhz: Option<u32>,
    pub vram_floor_mhz: Option<u32>,
    pub thermal_ceiling_c: Option<u32>,
    pub user_adaptive_only: bool,
}

impl Default for GpuClocksConfig {
    fn default() -> Self {
        Self {
            card: "0".into(),
            core_cap_mhz: None,
            vram_floor_mhz: None,
            thermal_ceiling_c: None,
            user_adaptive_only: false,
        }
    }
}

impl GpuClocksConfig {
    pub fn effective_thermal_ceiling(&self) -> u32 {
        self.thermal_ceiling_c.unwrap_or(DEFAULT_THERMAL_CEILING_C)
    }
}

fn parse_top_level_json_u32(
    text: &str,
    key: &str,
    min: u32,
    max: u32,
) -> Result<Option<u32>, String> {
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
        return Err(format!(
            "out-of-range '{key}'={parsed} (expected {min}..={max})"
        ));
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

pub fn parse_gpu_clocks_json(text: &str) -> GpuClocksConfig {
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
            eprintln!(
                "nfua-sched: warning: /etc/nfua/gpu-clocks.json {e}; ignoring vram_floor_mhz"
            );
            None
        }
    };
    let thermal_ceiling_c = match parse_top_level_json_u32(text, "thermal_ceiling_c", 55, 90) {
        Ok(v) => v,
        Err(e) => {
            eprintln!(
                "nfua-sched: warning: /etc/nfua/gpu-clocks.json {e}; using default thermal ceiling"
            );
            None
        }
    };
    let mode = find_top_level_json_field(text, "mode")
        .and_then(|v| v.strip_prefix('"'))
        .and_then(|v| v.split('"').next())
        .unwrap_or("");
    let set_by_plan = find_top_level_json_field(text, "plan")
        .is_some_and(|v| v.starts_with('"') && !v.starts_with("\"\""));
    let user_adaptive_only =
        mode.eq_ignore_ascii_case("adaptive") || (mode.eq_ignore_ascii_case("stock") && !set_by_plan);
    GpuClocksConfig {
        card,
        core_cap_mhz,
        vram_floor_mhz,
        thermal_ceiling_c,
        user_adaptive_only,
    }
}

/// Compute locked `(gr_floor, gr_cap, mem_floor, mem_cap)` for active games.
///
/// Raises only the min GPCCLK floor (~84% sweet spot, e.g. 2608 MHz on a 3105 MHz RTX 4070 Ti)
/// clamped to `core_cap_mhz` when configured (e.g. `2600` -> `[2600, 2600]`), so user power/clock
/// caps are never exceeded while 30–40% load games cannot downclock.
pub fn compute_esports_clock_targets(
    max_gr: u32,
    max_mem: u32,
    core_cap_mhz: Option<u32>,
) -> (u32, u32, u32, u32) {
    let gr_cap = core_cap_mhz.map_or(max_gr, |c| c.min(max_gr));
    let min_sane = 1500u64.min(max_gr as u64);
    let gr_floor = ((max_gr as u64 * 84) / 100)
        .max(min_sane)
        .min(gr_cap as u64) as u32;
    (gr_floor, gr_cap, max_mem, max_mem)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThermalDecision {
    Normal,
    PauseForThermal,
    KeepPaused,
    ResumeFromThermal,
}

/// Thermal hysteresis state transition (`>= ceiling` releases immediately, `<= ceiling - 6` resumes).
pub fn evaluate_thermal_hysteresis(
    paused: bool,
    temp_c: Option<u32>,
    ceiling_c: u32,
) -> ThermalDecision {
    let resume_c = ceiling_c.saturating_sub(THERMAL_HYSTERESIS_C);
    if !paused {
        if temp_c.is_some_and(|t| t >= ceiling_c) {
            ThermalDecision::PauseForThermal
        } else {
            ThermalDecision::Normal
        }
    } else if temp_c.is_some_and(|t| t <= resume_c) {
        ThermalDecision::ResumeFromThermal
    } else {
        ThermalDecision::KeepPaused
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuDriftAction {
    Skip,
    Healthy,
    Relock,
}

/// Pure clock/P-state drift check covering BOTH `gr_clk` and `mem_clk` plus P-state (`P0`).
#[allow(clippy::too_many_arguments)]
pub fn gpu_drift_action(
    active: bool,
    on_ac: bool,
    suspended: bool,
    thermal_paused: bool,
    gr_floor: Option<u32>,
    mem_floor: Option<u32>,
    live_gr: Option<u32>,
    live_mem: Option<u32>,
    pstate: Option<u32>,
) -> GpuDriftAction {
    if !active || !on_ac || suspended || thermal_paused {
        return GpuDriftAction::Skip;
    }
    if live_gr.is_none() && live_mem.is_none() && pstate.is_none() {
        return GpuDriftAction::Skip;
    }
    if pstate.is_some_and(|p| p != 0 && p <= 15) {
        return GpuDriftAction::Relock;
    }
    if let (Some(gf), Some(lg)) = (gr_floor, live_gr) {
        let slack = (gf / 10).max(100);
        if lg.saturating_add(slack) < gf {
            return GpuDriftAction::Relock;
        }
    }
    if let (Some(mf), Some(lm)) = (mem_floor, live_mem) {
        let slack = (mf / 10).max(100);
        if lm.saturating_add(slack) < mf {
            return GpuDriftAction::Relock;
        }
    }
    GpuDriftAction::Healthy
}

pub fn gpu_relock_backoff(failed_streak: u32) -> Duration {
    GPU_RELOCK_BACKOFF_BASE
        .saturating_mul(1u32 << failed_streak.min(8))
        .min(GPU_RELOCK_BACKOFF_MAX)
}

pub fn format_nvml_pstate(pstate: u32) -> Option<String> {
    (pstate <= 15).then(|| format!("P{pstate}"))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NvmlTelemetry {
    pub gr_clk_mhz: Option<u32>,
    pub mem_clk_mhz: Option<u32>,
    pub pstate: Option<u32>,
    pub temp_c: Option<u32>,
}

/// Abstract NVML backend implemented by [`NvmlClient`] (`libnvidia-ml.so.1`) and test mocks.
pub trait GpuNvmlBackend: Send {
    fn max_clocks(&mut self, card: &str) -> Option<(u32, u32)>;
    fn query_telemetry(&mut self, card: &str) -> Option<NvmlTelemetry>;
    fn set_locked_clocks(
        &mut self,
        card: &str,
        gr_min: u32,
        gr_max: u32,
        mem_min: u32,
        mem_max: u32,
    ) -> bool;
    fn reset_locked_clocks(&mut self, card: &str) -> bool;
}

type NvmlInitFn = unsafe extern "C" fn() -> c_int;
type NvmlShutdownFn = unsafe extern "C" fn() -> c_int;
type NvmlHandleByIndexFn = unsafe extern "C" fn(c_uint, *mut *mut c_void) -> c_int;
type NvmlHandleByPciFn = unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int;
type NvmlGetClockFn = unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int;
type NvmlGetPstateFn = unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int;
type NvmlGetTempFn = unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int;
type NvmlSetLockedClocksFn = unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int;
type NvmlResetLockedClocksFn = unsafe extern "C" fn(*mut c_void) -> c_int;

/// C-ABI NVML function vtable resolved dynamically via `dlopen("libnvidia-ml.so.1")` + `dlsym`.
#[derive(Clone, Copy)]
pub struct NvmlVtable {
    pub init: NvmlInitFn,
    pub shutdown: NvmlShutdownFn,
    pub handle_by_index: NvmlHandleByIndexFn,
    pub handle_by_pci: NvmlHandleByPciFn,
    pub get_clock: NvmlGetClockFn,
    pub get_max_clock: Option<NvmlGetClockFn>,
    pub get_pstate: NvmlGetPstateFn,
    pub get_temp: Option<NvmlGetTempFn>,
    pub set_gpu_locked_clocks: Option<NvmlSetLockedClocksFn>,
    pub reset_gpu_locked_clocks: Option<NvmlResetLockedClocksFn>,
    pub set_mem_locked_clocks: Option<NvmlSetLockedClocksFn>,
    pub reset_mem_locked_clocks: Option<NvmlResetLockedClocksFn>,
}

/// In-process NVML client (zero subprocess forks).
pub struct NvmlClient {
    lib: *mut c_void,
    vtable: NvmlVtable,
}

// SAFETY: `NvmlClient` is exclusively owned by the single serialized `gpu-clock-guard` worker
// thread, and libnvidia-ml handles thread-safe API synchronization internally.
unsafe impl Send for NvmlClient {}

impl NvmlClient {
    pub fn open() -> Option<Self> {
        Self::open_lib(b"libnvidia-ml.so.1\0")
    }

    /// Fast (< 1 ms), strictly read-only check that `libnvidia-ml.so.1` and its clock-lock
    /// symbols exist on this host without calling `nvmlInit_v2` or opening `/dev/nvidia*`.
    pub fn library_ready() -> bool {
        unsafe {
            let lib = dlopen(c"libnvidia-ml.so.1".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
            if lib.is_null() {
                return false;
            }
            let ok = !dlsym(lib, c"nvmlInit_v2".as_ptr()).is_null()
                && !dlsym(lib, c"nvmlDeviceSetGpuLockedClocks".as_ptr()).is_null()
                && !dlsym(lib, c"nvmlDeviceResetGpuLockedClocks".as_ptr()).is_null();
            let _ = dlclose(lib);
            ok
        }
    }

    pub fn open_lib(soname_nul: &[u8]) -> Option<Self> {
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
            let opt_sym = |name: &[u8]| -> Option<*mut c_void> {
                let p = sym(name);
                (!p.is_null()).then_some(p)
            };
            let vtable = NvmlVtable {
                init: std::mem::transmute::<*mut c_void, NvmlInitFn>(p_init),
                shutdown: std::mem::transmute::<*mut c_void, NvmlShutdownFn>(p_shut),
                handle_by_index: std::mem::transmute::<*mut c_void, NvmlHandleByIndexFn>(p_idx),
                handle_by_pci: std::mem::transmute::<*mut c_void, NvmlHandleByPciFn>(p_pci),
                get_clock: std::mem::transmute::<*mut c_void, NvmlGetClockFn>(p_clk),
                get_max_clock: opt_sym(b"nvmlDeviceGetMaxClockInfo\0")
                    .map(|p| std::mem::transmute::<*mut c_void, NvmlGetClockFn>(p)),
                get_pstate: std::mem::transmute::<*mut c_void, NvmlGetPstateFn>(p_ps),
                get_temp: opt_sym(b"nvmlDeviceGetTemperature\0")
                    .map(|p| std::mem::transmute::<*mut c_void, NvmlGetTempFn>(p)),
                set_gpu_locked_clocks: opt_sym(b"nvmlDeviceSetGpuLockedClocks\0")
                    .map(|p| std::mem::transmute::<*mut c_void, NvmlSetLockedClocksFn>(p)),
                reset_gpu_locked_clocks: opt_sym(b"nvmlDeviceResetGpuLockedClocks\0")
                    .map(|p| std::mem::transmute::<*mut c_void, NvmlResetLockedClocksFn>(p)),
                set_mem_locked_clocks: opt_sym(b"nvmlDeviceSetMemoryLockedClocks\0")
                    .map(|p| std::mem::transmute::<*mut c_void, NvmlSetLockedClocksFn>(p)),
                reset_mem_locked_clocks: opt_sym(b"nvmlDeviceResetMemoryLockedClocks\0")
                    .map(|p| std::mem::transmute::<*mut c_void, NvmlResetLockedClocksFn>(p)),
            };
            if (vtable.init)() != NVML_SUCCESS {
                dlclose(lib);
                return None;
            }
            Some(Self { lib, vtable })
        }
    }

    #[cfg(test)]
    pub fn from_vtable(vtable: NvmlVtable) -> Option<Self> {
        let rc = unsafe { (vtable.init)() };
        if rc != NVML_SUCCESS {
            return None;
        }
        Some(Self {
            lib: std::ptr::null_mut(),
            vtable,
        })
    }

    fn resolve_device(&self, card: &str) -> Option<*mut c_void> {
        let mut dev: *mut c_void = std::ptr::null_mut();
        let rc = if let Ok(idx) = card.parse::<u32>() {
            unsafe { (self.vtable.handle_by_index)(idx as c_uint, &mut dev) }
        } else {
            let c_bus = CString::new(card).ok()?;
            unsafe { (self.vtable.handle_by_pci)(c_bus.as_ptr(), &mut dev) }
        };
        if rc == NVML_SUCCESS && !dev.is_null() {
            Some(dev)
        } else {
            None
        }
    }
}

impl Drop for NvmlClient {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.vtable.shutdown)();
            if !self.lib.is_null() {
                let _ = dlclose(self.lib);
            }
        }
    }
}

impl GpuNvmlBackend for NvmlClient {
    fn max_clocks(&mut self, card: &str) -> Option<(u32, u32)> {
        let get_max = self.vtable.get_max_clock?;
        let dev = self.resolve_device(card)?;
        let mut max_gr: c_uint = 0;
        let mut max_mem: c_uint = 0;
        let rc_gr = unsafe { get_max(dev, NVML_CLOCK_GRAPHICS, &mut max_gr) };
        let rc_mem = unsafe { get_max(dev, NVML_CLOCK_MEM, &mut max_mem) };
        if rc_gr != NVML_SUCCESS || rc_mem != NVML_SUCCESS {
            return None;
        }
        if (300..=6000).contains(&max_gr) && (300..=30_000).contains(&max_mem) {
            Some((max_gr, max_mem))
        } else {
            None
        }
    }

    fn query_telemetry(&mut self, card: &str) -> Option<NvmlTelemetry> {
        let dev = self.resolve_device(card)?;
        let mut gr: c_uint = 0;
        let gr_clk_mhz = if unsafe { (self.vtable.get_clock)(dev, NVML_CLOCK_GRAPHICS, &mut gr) }
            == NVML_SUCCESS
            && (1..=10_000).contains(&gr)
        {
            Some(gr)
        } else {
            None
        };
        let mut mem: c_uint = 0;
        let mem_clk_mhz = if unsafe { (self.vtable.get_clock)(dev, NVML_CLOCK_MEM, &mut mem) }
            == NVML_SUCCESS
            && (1..=100_000).contains(&mem)
        {
            Some(mem)
        } else {
            None
        };
        let mut ps: c_uint = 32;
        let pstate = if unsafe { (self.vtable.get_pstate)(dev, &mut ps) } == NVML_SUCCESS
            && ps <= 15
        {
            Some(ps)
        } else {
            None
        };
        let temp_c = self.vtable.get_temp.and_then(|get_temp| {
            let mut t: c_uint = 0;
            (unsafe { get_temp(dev, NVML_TEMPERATURE_GPU, &mut t) } == NVML_SUCCESS
                && t <= 150)
                .then_some(t)
        });
        Some(NvmlTelemetry {
            gr_clk_mhz,
            mem_clk_mhz,
            pstate,
            temp_c,
        })
    }

    fn set_locked_clocks(
        &mut self,
        card: &str,
        gr_min: u32,
        gr_max: u32,
        mem_min: u32,
        mem_max: u32,
    ) -> bool {
        let Some(set_gpu) = self.vtable.set_gpu_locked_clocks else {
            return false;
        };
        let Some(dev) = self.resolve_device(card) else {
            return false;
        };
        let rc_gpu = unsafe { set_gpu(dev, gr_min as c_uint, gr_max as c_uint) };
        if rc_gpu != NVML_SUCCESS {
            return false;
        }
        if let Some(set_mem) = self.vtable.set_mem_locked_clocks {
            let rc_mem = unsafe { set_mem(dev, mem_min as c_uint, mem_max as c_uint) };
            if rc_mem != NVML_SUCCESS && rc_mem != NVML_ERROR_NOT_SUPPORTED {
                return false;
            }
        }
        true
    }

    fn reset_locked_clocks(&mut self, card: &str) -> bool {
        let Some(dev) = self.resolve_device(card) else {
            return false;
        };
        let mut ok = true;
        if let Some(reset_gpu) = self.vtable.reset_gpu_locked_clocks {
            let rc = unsafe { reset_gpu(dev) };
            if rc != NVML_SUCCESS && rc != NVML_ERROR_NOT_SUPPORTED {
                ok = false;
            }
        }
        if let Some(reset_mem) = self.vtable.reset_mem_locked_clocks {
            let rc = unsafe { reset_mem(dev) };
            if rc != NVML_SUCCESS && rc != NVML_ERROR_NOT_SUPPORTED {
                ok = false;
            }
        }
        ok
    }
}

type BackendFactory = Box<dyn FnMut() -> Option<Box<dyn GpuNvmlBackend>> + Send>;
type SuspendCheck = Box<dyn Fn(&str) -> bool + Send + Sync>;

struct GpuWorkerShared {
    active: bool,
    cfg: GpuClocksConfig,
    grace_until: Option<Instant>,
    notify_check: bool,
    shutdown: bool,
    exited: bool,
    locked: bool,
    thermal_paused: bool,
    last_targets: Option<(u32, u32, u32, u32)>,
    worker_wakeups: u64,
}

struct GuardWorkerOptions {
    journal: PathBuf,
    exit_grace: Duration,
    monitor_interval: Duration,
    backend_factory: BackendFactory,
    is_suspended: SuspendCheck,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GuardStatusSnapshot {
    pub locked: bool,
    pub thermal_paused: bool,
    pub last_targets: Option<(u32, u32, u32, u32)>,
    pub worker_wakeups: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkClockReading {
    pub gr: Option<u32>,
    pub mem: Option<u32>,
    pub pstate: Option<u32>,
}

/// Manages zero-fork NVML min-GPCCLK & VRAM clock locking during active games on AC power.
pub struct EsportsGpuClockGuard {
    cached_cfg: GpuClocksConfig,
    exit_grace: Duration,
    worker_state: Option<Arc<(Mutex<GpuWorkerShared>, Condvar)>>,
    worker_handle: Option<std::thread::JoinHandle<()>>,
}

impl EsportsGpuClockGuard {
    pub fn read_gpu_config() -> GpuClocksConfig {
        Self::read_gpu_config_at(Path::new(GPU_CLOCKS_CONFIG_PATH))
    }

    pub fn read_gpu_config_at(path: &Path) -> GpuClocksConfig {
        match read_bounded_regular_file(path, None, MAX_GPU_CLOCKS_CONFIG_BYTES) {
            Ok(Some(raw)) => parse_gpu_clocks_json(&raw),
            _ => GpuClocksConfig::default(),
        }
    }

    pub fn reload_config(&mut self) {
        self.cached_cfg = Self::read_gpu_config();
    }

    /// Zero-syscall Cache Line 1 live clock read when Silicon Link v1 is active.
    pub fn live_clocks_from_link(
        link: &silicon_link::SharedLinkPage,
    ) -> Option<Result<LinkClockReading, ()>> {
        let tel = link.read_gpu_telemetry()?;
        if tel.d3_suspended {
            return Some(Err(()));
        }
        let gr = (1..=10_000)
            .contains(&tel.gr_clk_mhz)
            .then_some(tel.gr_clk_mhz);
        let mem = (1..=100_000)
            .contains(&tel.mem_clk_mhz)
            .then_some(tel.mem_clk_mhz);
        let ps = (tel.pstate <= 15).then_some(u32::from(tel.pstate));
        if gr.is_some() || mem.is_some() || ps.is_some() {
            Some(Ok(LinkClockReading { gr, mem, pstate: ps }))
        } else {
            None
        }
    }

    /// The card a crashed run left locked (journal), if any.
    pub fn journaled_card(journal: &Path) -> Option<String> {
        let text = safe_write::read_bounded(journal, 128).ok()?;
        let card = text.trim();
        (!card.is_empty()
            && card.len() <= 64
            && card
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'-')))
        .then(|| card.to_string())
    }

    pub fn new(shared_link: silicon_link::SharedLinkPage) -> Self {
        let cfg = Self::read_gpu_config();
        let opts = GuardWorkerOptions {
            journal: PathBuf::from(GPU_SAVED_STATE_PATH),
            exit_grace: GPU_EXIT_GRACE,
            monitor_interval: GPU_ACTIVE_MONITOR_EVERY,
            backend_factory: Box::new(|| {
                NvmlClient::open().map(|c| Box::new(c) as Box<dyn GpuNvmlBackend>)
            }),
            is_suspended: Box::new(is_nvidia_gpu_runtime_suspended),
        };
        Self::with_options(cfg, shared_link, opts)
    }

    fn with_options(
        cfg: GpuClocksConfig,
        shared_link: silicon_link::SharedLinkPage,
        opts: GuardWorkerOptions,
    ) -> Self {
        let pair = Arc::new((
            Mutex::new(GpuWorkerShared {
                active: false,
                cfg: cfg.clone(),
                grace_until: None,
                notify_check: false,
                shutdown: false,
                exited: false,
                locked: false,
                thermal_paused: false,
                last_targets: None,
                worker_wakeups: 0,
            }),
            Condvar::new(),
        ));
        let pair_bg = Arc::clone(&pair);
        let link_bg = shared_link.clone();
        let initial_card = cfg.card.clone();
        let exit_grace = opts.exit_grace;
        let handle = std::thread::Builder::new()
            .name("gpu-clock-guard".into())
            .spawn(move || Self::worker_loop(pair_bg, link_bg, initial_card, opts))
            .ok();
        Self {
            cached_cfg: cfg,
            exit_grace,
            worker_state: Some(pair),
            worker_handle: handle,
        }
    }

    /// Synchronize active game clock-lock demand (`games > 0` on AC power).
    ///
    /// - `active == true`: cancels any exit grace and wakes worker immediately (`0 ms`).
    /// - `active == false, immediate == false`: starts `1500 ms` exit grace before resetting.
    /// - `active == false, immediate == true`: resets immediately (e.g. battery switch).
    /// - When already idle (`active == false`), performs **0** worker wakeups.
    pub fn sync_active(&mut self, active: bool, immediate_reset: bool, now: Instant) {
        let Some(ref pair) = self.worker_state else {
            return;
        };
        let (lock, cvar) = &**pair;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let cfg_changed = st.cfg != self.cached_cfg;
        if cfg_changed {
            st.cfg = self.cached_cfg.clone();
        }
        if active && !self.cached_cfg.user_adaptive_only {
            let was_active = st.active;
            let had_grace = st.grace_until.take().is_some();
            st.active = true;
            if !was_active || had_grace || cfg_changed {
                cvar.notify_one();
            }
        } else if st.active {
            st.active = false;
            let force_immediate = immediate_reset || self.cached_cfg.user_adaptive_only;
            st.grace_until = if force_immediate || self.exit_grace.is_zero() {
                None
            } else {
                Some(now + self.exit_grace)
            };
            cvar.notify_one();
        } else if (immediate_reset || self.cached_cfg.user_adaptive_only) && st.grace_until.is_some()
        {
            st.grace_until = None;
            cvar.notify_one();
        } else if st.locked && st.grace_until.is_none() {
            cvar.notify_one();
        }
    }

    /// Wake the active monitor early if Silicon Link signaled a telemetry change while active.
    pub fn notify_telemetry_event(&self) {
        let Some(ref pair) = self.worker_state else {
            return;
        };
        let (lock, cvar) = &**pair;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.active {
            st.notify_check = true;
            cvar.notify_one();
        }
    }

    #[cfg(test)]
    pub fn status_snapshot(&self) -> GuardStatusSnapshot {
        let Some(ref pair) = self.worker_state else {
            return GuardStatusSnapshot::default();
        };
        let (lock, _) = &**pair;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        GuardStatusSnapshot {
            locked: st.locked,
            thermal_paused: st.thermal_paused,
            last_targets: st.last_targets,
            worker_wakeups: st.worker_wakeups,
        }
    }

    /// Reset any locked clocks immediately (no grace) and join the worker cleanly.
    pub fn restore_sync(&mut self) {
        if let Some(ref pair) = self.worker_state {
            let (lock, cvar) = &**pair;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.active = false;
            st.grace_until = None;
            st.shutdown = true;
            cvar.notify_all();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !st.exited {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                st = cvar
                    .wait_timeout(st, left)
                    .map(|r| r.0)
                    .unwrap_or_else(|e| e.into_inner().0);
            }
            if !st.exited {
                eprintln!(
                    "nfua-sched: warning: gpu clock worker still busy at exit; not waiting"
                );
                self.worker_handle = None;
            }
        }
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
    }

    fn worker_loop(
        pair: Arc<(Mutex<GpuWorkerShared>, Condvar)>,
        link: silicon_link::SharedLinkPage,
        initial_card: String,
        mut opts: GuardWorkerOptions,
    ) {
        let (lock, cvar) = &*pair;
        let mut backend: Option<Box<dyn GpuNvmlBackend>> = None;
        let mut backend_probed = false;
        let mut max_clocks: Option<(u32, u32)> = None;
        let mut applied_card = initial_card;
        let mut locked = false;
        let mut thermal_paused = false;
        let mut locked_targets: Option<(u32, u32, u32, u32)> = None;
        let mut failed_streak = 0u32;
        let mut last_attempt: Option<Instant> = None;
        let mut last_monitor: Option<Instant> = None;

        // Crash recovery: if a prior run crashed while clocks were locked, reset that card once.
        if let Some(leftover) = Self::journaled_card(&opts.journal) {
            if !(opts.is_suspended)(&leftover) {
                backend_probed = true;
                backend = (opts.backend_factory)();
                if let Some(ref mut nvml) = backend {
                    let _ = nvml.reset_locked_clocks(&leftover);
                }
            }
            let _ = safe_write::remove(&opts.journal);
        }

        loop {
            let (active, cfg, grace_until, shutdown) = {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if st.shutdown {
                        break;
                    }
                    if st.active && !st.cfg.user_adaptive_only {
                        let targets_changed = locked
                            && max_clocks.is_some_and(|(mgr, mmem)| {
                                let t = compute_esports_clock_targets(
                                    mgr,
                                    mmem,
                                    st.cfg.core_cap_mhz,
                                );
                                locked_targets != Some(t)
                            });
                        let need_immediate = st.notify_check
                            || st.cfg.card != applied_card
                            || (!backend_probed && last_monitor.is_none())
                            || (!locked
                                && !thermal_paused
                                && backend.is_some()
                                && last_monitor.is_none()
                                && last_attempt.is_none())
                            || targets_changed;
                        if need_immediate {
                            break;
                        }
                        if !locked && !thermal_paused && backend_probed && backend.is_none() {
                            // Backend absent (non-NVIDIA / missing NVML): wait until state changes.
                            st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                            continue;
                        }
                        let rem = match (!locked && !thermal_paused, last_attempt) {
                            (true, Some(prev)) => {
                                gpu_relock_backoff(failed_streak).saturating_sub(prev.elapsed())
                            }
                            _ => match last_monitor {
                                Some(t) => opts.monitor_interval.saturating_sub(t.elapsed()),
                                None => Duration::ZERO,
                            },
                        };
                        if rem.is_zero() {
                            break;
                        }
                        st = cvar
                            .wait_timeout(st, rem)
                            .map(|r| r.0)
                            .unwrap_or_else(|e| e.into_inner().0);
                    } else if let Some(deadline) = st.grace_until {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        st = cvar
                            .wait_timeout(st, deadline.saturating_duration_since(now))
                            .map(|r| r.0)
                            .unwrap_or_else(|e| e.into_inner().0);
                    } else if locked || thermal_paused {
                        break;
                    } else {
                        // Zero idle wakeups / zero CPU overhead when `games == 0`.
                        st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                }
                st.notify_check = false;
                st.worker_wakeups = st.worker_wakeups.saturating_add(1);
                (st.active, st.cfg.clone(), st.grace_until, st.shutdown)
            };

            if shutdown {
                if locked {
                    if let Some(ref mut nvml) = backend {
                        let _ = nvml.reset_locked_clocks(&applied_card);
                    }
                    let _ = safe_write::remove(&opts.journal);
                } else if let Some(leftover) = Self::journaled_card(&opts.journal) {
                    if let Some(ref mut nvml) = backend {
                        let _ = nvml.reset_locked_clocks(&leftover);
                    }
                    let _ = safe_write::remove(&opts.journal);
                }
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                st.locked = false;
                st.thermal_paused = false;
                st.last_targets = None;
                st.exited = true;
                cvar.notify_all();
                return;
            }

            if !active || cfg.user_adaptive_only {
                if locked {
                    if let Some(ref mut nvml) = backend {
                        let _ = nvml.reset_locked_clocks(&applied_card);
                    }
                    let _ = safe_write::remove(&opts.journal);
                }
                locked = false;
                thermal_paused = false;
                locked_targets = None;
                failed_streak = 0;
                last_attempt = None;
                last_monitor = None;
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                if !st.active && st.grace_until == grace_until {
                    st.grace_until = None;
                }
                st.locked = false;
                st.thermal_paused = false;
                st.last_targets = None;
                continue;
            }

            // Active game path:
            if cfg.card != applied_card {
                if locked {
                    if let Some(ref mut nvml) = backend {
                        let _ = nvml.reset_locked_clocks(&applied_card);
                    }
                    let _ = safe_write::remove(&opts.journal);
                    locked = false;
                    locked_targets = None;
                }
                applied_card = cfg.card.clone();
                max_clocks = None;
                thermal_paused = false;
                failed_streak = 0;
                last_attempt = None;
            }

            let link_reading = Self::live_clocks_from_link(&link);
            let suspended = match link_reading {
                Some(Err(())) => true,
                _ => (opts.is_suspended)(&cfg.card),
            };
            if suspended {
                if locked {
                    let _ = safe_write::remove(&opts.journal);
                    locked = false;
                    locked_targets = None;
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    st.locked = false;
                    st.last_targets = None;
                }
                last_monitor = Some(Instant::now());
                continue;
            }

            if !backend_probed {
                backend_probed = true;
                backend = (opts.backend_factory)();
            }
            let Some(ref mut nvml) = backend else {
                last_monitor = Some(Instant::now());
                continue;
            };

            let nvml_tel = nvml.query_telemetry(&cfg.card);
            let link_tel = match link_reading {
                Some(Ok(t)) => Some(t),
                _ => None,
            };
            let live_gr = nvml_tel
                .and_then(|t| t.gr_clk_mhz)
                .or_else(|| link_tel.and_then(|t| t.gr));
            let live_mem = nvml_tel
                .and_then(|t| t.mem_clk_mhz)
                .or_else(|| link_tel.and_then(|t| t.mem));
            let live_ps = nvml_tel
                .and_then(|t| t.pstate)
                .or_else(|| link_tel.and_then(|t| t.pstate));
            let temp_c = nvml_tel.and_then(|t| t.temp_c);

            let ceiling_c = cfg.effective_thermal_ceiling();
            let mut resumed_now = false;
            match evaluate_thermal_hysteresis(thermal_paused, temp_c, ceiling_c) {
                ThermalDecision::PauseForThermal => {
                    thermal_paused = true;
                    if locked {
                        let _ = nvml.reset_locked_clocks(&cfg.card);
                        let _ = safe_write::remove(&opts.journal);
                        locked = false;
                        locked_targets = None;
                    }
                    eprintln!(
                        "nfua-sched: gpu clock guard: card {} temp {}C >= {}C; releasing lock (resume <= {}C)",
                        cfg.card,
                        temp_c.unwrap_or(ceiling_c),
                        ceiling_c,
                        ceiling_c.saturating_sub(THERMAL_HYSTERESIS_C)
                    );
                }
                ThermalDecision::KeepPaused => {}
                ThermalDecision::ResumeFromThermal => {
                    thermal_paused = false;
                    resumed_now = true;
                    println!(
                        "nfua-sched: gpu clock guard: card {} temp {}C <= {}C; re-engaging P0 clock floor",
                        cfg.card,
                        temp_c.unwrap_or(0),
                        ceiling_c.saturating_sub(THERMAL_HYSTERESIS_C)
                    );
                }
                ThermalDecision::Normal => {}
            }

            if !thermal_paused {
                if max_clocks.is_none() {
                    max_clocks = Self::probe_max_clocks(&link, nvml.as_mut(), &cfg.card);
                }
                if let Some((max_gr, max_mem)) = max_clocks {
                    let targets @ (gr_floor, gr_cap, mem_floor, mem_cap) =
                        compute_esports_clock_targets(max_gr, max_mem, cfg.core_cap_mhz);
                    let target_changed = locked_targets != Some(targets);
                    let drift = if locked && !target_changed && !resumed_now {
                        gpu_drift_action(
                            true,
                            true,
                            false,
                            false,
                            Some(gr_floor),
                            Some(mem_floor),
                            live_gr,
                            live_mem,
                            live_ps,
                        )
                    } else {
                        GpuDriftAction::Skip
                    };
                    let need_lock = !locked
                        || target_changed
                        || resumed_now
                        || drift == GpuDriftAction::Relock;
                    if need_lock {
                        let backoff_ok = last_attempt
                            .is_none_or(|t| t.elapsed() >= gpu_relock_backoff(failed_streak));
                        if backoff_ok {
                            if safe_write::write_atomic(
                                &opts.journal,
                                format!("{}\n", cfg.card).as_bytes(),
                                0o600,
                            )
                            .is_ok()
                            {
                                if nvml.set_locked_clocks(
                                    &cfg.card, gr_floor, gr_cap, mem_floor, mem_cap,
                                ) {
                                    if drift == GpuDriftAction::Relock {
                                        println!(
                                            "nfua-sched: gpu clock guard: restored card {} lock (gr={}..{} mem={}..{}; was gr={} mem={} P={})",
                                            cfg.card,
                                            gr_floor,
                                            gr_cap,
                                            mem_floor,
                                            mem_cap,
                                            live_gr.unwrap_or(0),
                                            live_mem.unwrap_or(0),
                                            live_ps.and_then(format_nvml_pstate).unwrap_or_else(|| "?".into()),
                                        );
                                    }
                                    locked = true;
                                    locked_targets = Some(targets);
                                    failed_streak = 0;
                                    last_attempt = None;
                                } else {
                                    failed_streak = failed_streak.saturating_add(1);
                                    last_attempt = Some(Instant::now());
                                    if !locked {
                                        let _ = safe_write::remove(&opts.journal);
                                    }
                                }
                            } else {
                                failed_streak = failed_streak.saturating_add(1);
                                last_attempt = Some(Instant::now());
                            }
                        }
                    } else if drift == GpuDriftAction::Healthy {
                        failed_streak = 0;
                    }
                }
            }

            last_monitor = Some(Instant::now());
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.locked = locked;
            st.thermal_paused = thermal_paused;
            st.last_targets = locked_targets;
        }
    }

    fn probe_max_clocks(
        link: &silicon_link::SharedLinkPage,
        nvml: &mut dyn GpuNvmlBackend,
        card: &str,
    ) -> Option<(u32, u32)> {
        if let Some(tel) = link.read_gpu_telemetry() {
            if tel.d3_suspended {
                return None;
            }
            if (300..=6000).contains(&tel.max_gr_clk_mhz)
                && (300..=30_000).contains(&tel.max_mem_clk_mhz)
            {
                return Some((tel.max_gr_clk_mhz, tel.max_mem_clk_mhz));
            }
        }
        nvml.max_clocks(card)
    }
}

impl Drop for EsportsGpuClockGuard {
    fn drop(&mut self) {
        self.restore_sync();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfs::FakeRoot;
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Clone, Default)]
    struct MockNvmlState {
        max_gr: u32,
        max_mem: u32,
        live_gr: u32,
        live_mem: u32,
        pstate: u32,
        temp_c: u32,
        locked_gr: Option<(u32, u32)>,
        locked_mem: Option<(u32, u32)>,
        set_calls: usize,
        reset_calls: usize,
        telemetry_calls: usize,
        fail_set: bool,
    }

    struct MockNvml {
        state: Arc<Mutex<MockNvmlState>>,
    }

    impl GpuNvmlBackend for MockNvml {
        fn max_clocks(&mut self, _card: &str) -> Option<(u32, u32)> {
            let st = self.state.lock().unwrap();
            Some((st.max_gr, st.max_mem))
        }

        fn query_telemetry(&mut self, _card: &str) -> Option<NvmlTelemetry> {
            let mut st = self.state.lock().unwrap();
            st.telemetry_calls += 1;
            Some(NvmlTelemetry {
                gr_clk_mhz: Some(st.live_gr),
                mem_clk_mhz: Some(st.live_mem),
                pstate: Some(st.pstate),
                temp_c: Some(st.temp_c),
            })
        }

        fn set_locked_clocks(
            &mut self,
            _card: &str,
            gr_min: u32,
            gr_max: u32,
            mem_min: u32,
            mem_max: u32,
        ) -> bool {
            let mut st = self.state.lock().unwrap();
            st.set_calls += 1;
            if st.fail_set {
                return false;
            }
            st.locked_gr = Some((gr_min, gr_max));
            st.locked_mem = Some((mem_min, mem_max));
            st.live_gr = gr_min;
            st.live_mem = mem_min;
            st.pstate = 0;
            true
        }

        fn reset_locked_clocks(&mut self, _card: &str) -> bool {
            let mut st = self.state.lock().unwrap();
            st.reset_calls += 1;
            st.locked_gr = None;
            st.locked_mem = None;
            st.live_gr = 210;
            st.live_mem = 405;
            st.pstate = 8;
            true
        }
    }

    fn default_mock_state() -> Arc<Mutex<MockNvmlState>> {
        Arc::new(Mutex::new(MockNvmlState {
            max_gr: 3105,
            max_mem: 10501,
            live_gr: 210,
            live_mem: 405,
            pstate: 8,
            temp_c: 55,
            ..Default::default()
        }))
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        pred()
    }

    #[test]
    fn clock_targets_respect_user_core_cap_and_sweet_spot() {
        assert_eq!(
            compute_esports_clock_targets(3105, 10501, None),
            (2608, 3105, 10501, 10501)
        );
        assert_eq!(
            compute_esports_clock_targets(3105, 10501, Some(2600)),
            (2600, 2600, 10501, 10501)
        );
        assert_eq!(
            compute_esports_clock_targets(3105, 10501, Some(2610)),
            (2608, 2610, 10501, 10501)
        );
        assert_eq!(
            compute_esports_clock_targets(3105, 10501, Some(2400)),
            (2400, 2400, 10501, 10501)
        );
        assert_eq!(
            compute_esports_clock_targets(1200, 7000, None),
            (1200, 1200, 7000, 7000)
        );
    }

    #[test]
    fn thermal_hysteresis_pauses_at_76_and_resumes_at_70() {
        use ThermalDecision::*;
        assert_eq!(evaluate_thermal_hysteresis(false, Some(75), 76), Normal);
        assert_eq!(
            evaluate_thermal_hysteresis(false, Some(76), 76),
            PauseForThermal
        );
        assert_eq!(
            evaluate_thermal_hysteresis(false, Some(82), 76),
            PauseForThermal
        );
        assert_eq!(evaluate_thermal_hysteresis(true, Some(76), 76), KeepPaused);
        assert_eq!(evaluate_thermal_hysteresis(true, Some(71), 76), KeepPaused);
        assert_eq!(
            evaluate_thermal_hysteresis(true, Some(70), 76),
            ResumeFromThermal
        );
        assert_eq!(
            evaluate_thermal_hysteresis(true, Some(65), 76),
            ResumeFromThermal
        );
        assert_eq!(evaluate_thermal_hysteresis(true, None, 76), KeepPaused);
    }

    #[test]
    fn drift_action_detects_gr_clk_mem_clk_and_pstate_drops() {
        use GpuDriftAction::*;
        let gf = Some(2600);
        let mf = Some(10501);
        assert_eq!(
            gpu_drift_action(true, true, false, false, gf, mf, Some(2600), Some(10501), Some(0)),
            Healthy
        );
        // Core clock downclocking while mem clock stays at 10501 -> Relock!
        assert_eq!(
            gpu_drift_action(true, true, false, false, gf, mf, Some(1500), Some(10501), Some(0)),
            Relock
        );
        // Memory clock drop -> Relock!
        assert_eq!(
            gpu_drift_action(true, true, false, false, gf, mf, Some(2600), Some(5001), Some(0)),
            Relock
        );
        // Dropped out of P0 (e.g. P2/P5/P8) -> Relock!
        assert_eq!(
            gpu_drift_action(true, true, false, false, gf, mf, Some(2600), Some(10501), Some(2)),
            Relock
        );
        // Skips when thermal paused, suspended, off AC, or idle.
        assert_eq!(
            gpu_drift_action(true, true, false, true, gf, mf, Some(210), Some(405), Some(8)),
            Skip
        );
        assert_eq!(
            gpu_drift_action(true, true, true, false, gf, mf, Some(210), Some(405), Some(8)),
            Skip
        );
        assert_eq!(
            gpu_drift_action(true, false, false, false, gf, mf, Some(210), Some(405), Some(8)),
            Skip
        );
        assert_eq!(
            gpu_drift_action(false, true, false, false, gf, mf, Some(210), Some(405), Some(8)),
            Skip
        );
    }

    #[test]
    fn nvml_vtable_c_abi_dispatch_and_missing_library() {
        assert!(NvmlClient::open_lib(b"libnfua-nonexistent-nvml.so.99\0").is_none());
        assert_eq!(format_nvml_pstate(0), Some("P0".into()));
        assert_eq!(format_nvml_pstate(8), Some("P8".into()));
        assert_eq!(format_nvml_pstate(15), Some("P15".into()));
        assert_eq!(format_nvml_pstate(32), None);

        static VTABLE_GUARD: Mutex<()> = Mutex::new(());
        static INIT_CALLED: AtomicBool = AtomicBool::new(false);
        static SHUTDOWN_CALLED: AtomicBool = AtomicBool::new(false);
        static SET_GPU_CALLS: AtomicUsize = AtomicUsize::new(0);
        static SET_MEM_CALLS: AtomicUsize = AtomicUsize::new(0);
        static RESET_GPU_CALLS: AtomicUsize = AtomicUsize::new(0);
        static RESET_MEM_CALLS: AtomicUsize = AtomicUsize::new(0);
        static mut DUMMY_DEV: usize = 0x1234;

        unsafe extern "C" fn mock_init() -> c_int {
            INIT_CALLED.store(true, Ordering::SeqCst);
            NVML_SUCCESS
        }
        unsafe extern "C" fn mock_shutdown() -> c_int {
            SHUTDOWN_CALLED.store(true, Ordering::SeqCst);
            NVML_SUCCESS
        }
        unsafe extern "C" fn mock_by_idx(_idx: c_uint, dev: *mut *mut c_void) -> c_int {
            unsafe { *dev = (&raw mut DUMMY_DEV).cast::<c_void>() };
            NVML_SUCCESS
        }
        unsafe extern "C" fn mock_by_pci(_pci: *const c_char, dev: *mut *mut c_void) -> c_int {
            unsafe { *dev = (&raw mut DUMMY_DEV).cast::<c_void>() };
            NVML_SUCCESS
        }
        unsafe extern "C" fn mock_get_clk(
            _dev: *mut c_void,
            ctype: c_uint,
            out: *mut c_uint,
        ) -> c_int {
            unsafe {
                *out = match ctype {
                    NVML_CLOCK_GRAPHICS => 2600,
                    NVML_CLOCK_MEM => 10501,
                    _ => 0,
                };
            }
            NVML_SUCCESS
        }
        unsafe extern "C" fn mock_get_max_clk(
            _dev: *mut c_void,
            ctype: c_uint,
            out: *mut c_uint,
        ) -> c_int {
            unsafe {
                *out = match ctype {
                    NVML_CLOCK_GRAPHICS => 3105,
                    NVML_CLOCK_MEM => 10501,
                    _ => 0,
                };
            }
            NVML_SUCCESS
        }
        unsafe extern "C" fn mock_get_ps(_dev: *mut c_void, out: *mut c_uint) -> c_int {
            unsafe { *out = 0 };
            NVML_SUCCESS
        }
        unsafe extern "C" fn mock_get_temp(
            _dev: *mut c_void,
            _sensor: c_uint,
            out: *mut c_uint,
        ) -> c_int {
            unsafe { *out = 61 };
            NVML_SUCCESS
        }
        unsafe extern "C" fn mock_set_gpu(
            _dev: *mut c_void,
            min_clk: c_uint,
            max_clk: c_uint,
        ) -> c_int {
            assert_eq!((min_clk, max_clk), (2600, 2600));
            SET_GPU_CALLS.fetch_add(1, Ordering::SeqCst);
            NVML_SUCCESS
        }
        unsafe extern "C" fn mock_set_mem(
            _dev: *mut c_void,
            min_clk: c_uint,
            max_clk: c_uint,
        ) -> c_int {
            assert_eq!((min_clk, max_clk), (10501, 10501));
            SET_MEM_CALLS.fetch_add(1, Ordering::SeqCst);
            NVML_SUCCESS
        }
        unsafe extern "C" fn mock_reset_gpu(_dev: *mut c_void) -> c_int {
            RESET_GPU_CALLS.fetch_add(1, Ordering::SeqCst);
            NVML_SUCCESS
        }
        unsafe extern "C" fn mock_reset_mem(_dev: *mut c_void) -> c_int {
            RESET_MEM_CALLS.fetch_add(1, Ordering::SeqCst);
            NVML_SUCCESS
        }

        let _lock = VTABLE_GUARD.lock().unwrap();
        INIT_CALLED.store(false, Ordering::SeqCst);
        SHUTDOWN_CALLED.store(false, Ordering::SeqCst);
        SET_GPU_CALLS.store(0, Ordering::SeqCst);
        SET_MEM_CALLS.store(0, Ordering::SeqCst);
        RESET_GPU_CALLS.store(0, Ordering::SeqCst);
        RESET_MEM_CALLS.store(0, Ordering::SeqCst);

        let vtable = NvmlVtable {
            init: mock_init,
            shutdown: mock_shutdown,
            handle_by_index: mock_by_idx,
            handle_by_pci: mock_by_pci,
            get_clock: mock_get_clk,
            get_max_clock: Some(mock_get_max_clk),
            get_pstate: mock_get_ps,
            get_temp: Some(mock_get_temp),
            set_gpu_locked_clocks: Some(mock_set_gpu),
            reset_gpu_locked_clocks: Some(mock_reset_gpu),
            set_mem_locked_clocks: Some(mock_set_mem),
            reset_mem_locked_clocks: Some(mock_reset_mem),
        };
        let mut client = NvmlClient::from_vtable(vtable).expect("mock init succeeds");
        assert!(INIT_CALLED.load(Ordering::SeqCst));
        assert_eq!(client.max_clocks("00000000:2B:00.0"), Some((3105, 10501)));
        assert_eq!(
            client.query_telemetry("0"),
            Some(NvmlTelemetry {
                gr_clk_mhz: Some(2600),
                mem_clk_mhz: Some(10501),
                pstate: Some(0),
                temp_c: Some(61),
            })
        );
        assert!(client.set_locked_clocks("00000000:2B:00.0", 2600, 2600, 10501, 10501));
        assert!(client.reset_locked_clocks("00000000:2B:00.0"));
        assert_eq!(SET_GPU_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(SET_MEM_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(RESET_GPU_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(RESET_MEM_CALLS.load(Ordering::SeqCst), 1);
        drop(client);
        assert!(SHUTDOWN_CALLED.load(Ordering::SeqCst));
    }

    #[test]
    fn guard_instant_engage_thermal_hysteresis_1500ms_grace_and_zero_idle_wakeups() {
        let root = FakeRoot::new("gpu-guard-lifecycle");
        let journal = root.path("run/nfua-sched/gpu-locked");
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        let mock = default_mock_state();
        let mock_factory_state = Arc::clone(&mock);

        let cfg = GpuClocksConfig {
            card: "00000000:2B:00.0".into(),
            core_cap_mhz: Some(2600),
            vram_floor_mhz: None,
            thermal_ceiling_c: None, // default 76C pause / 70C resume
            user_adaptive_only: false,
        };
        let mut guard = EsportsGpuClockGuard::with_options(
            cfg,
            silicon_link::SharedLinkPage::new(),
            GuardWorkerOptions {
                journal: journal.clone(),
                exit_grace: Duration::from_millis(1500),
                monitor_interval: Duration::from_millis(25),
                backend_factory: Box::new(move || {
                    Some(Box::new(MockNvml {
                        state: Arc::clone(&mock_factory_state),
                    }))
                }),
                is_suspended: Box::new(|_| false),
            },
        );

        // Idle at startup (`games == 0`): zero wakeups, zero NVML calls, clocks unlocked.
        std::thread::sleep(Duration::from_millis(80));
        {
            let st = mock.lock().unwrap();
            assert_eq!(st.set_calls, 0);
            assert_eq!(st.telemetry_calls, 0);
            assert_eq!(guard.status_snapshot().worker_wakeups, 0);
        }

        // Instant engage on `games > 0` (must NOT wait 60s).
        let t_start = Instant::now();
        guard.sync_active(true, false, t_start);
        assert!(wait_until(Duration::from_millis(500), || {
            guard.status_snapshot().locked
        }));
        assert!(t_start.elapsed() < Duration::from_millis(500));
        {
            let st = mock.lock().unwrap();
            assert_eq!(st.locked_gr, Some((2600, 2600)));
            assert_eq!(st.locked_mem, Some((10501, 10501)));
            assert!(journal.exists());
        }

        // Mid-game core downclock while mem stays at 10501 -> monitor catches and relocks.
        let prev_sets = {
            let mut st = mock.lock().unwrap();
            st.live_gr = 1100;
            st.set_calls
        };
        assert!(wait_until(Duration::from_millis(500), || {
            mock.lock().unwrap().set_calls > prev_sets
        }));
        assert_eq!(mock.lock().unwrap().locked_gr, Some((2600, 2600)));

        // Mid-game P-state drop (P0 -> P2) -> monitor catches and relocks.
        let prev_sets_ps = {
            let mut st = mock.lock().unwrap();
            st.pstate = 2;
            st.set_calls
        };
        assert!(wait_until(Duration::from_millis(500), || {
            mock.lock().unwrap().set_calls > prev_sets_ps
        }));
        assert_eq!(mock.lock().unwrap().pstate, 0);

        // Thermal spike >= 76C -> releases clock lock immediately!
        {
            mock.lock().unwrap().temp_c = 76;
        }
        assert!(wait_until(Duration::from_millis(500), || {
            guard.status_snapshot().thermal_paused
        }));
        {
            let st = mock.lock().unwrap();
            assert_eq!(st.locked_gr, None);
            assert_eq!(st.locked_mem, None);
            assert!(!guard.status_snapshot().locked);
        }

        // Cooling to 71C (still > 70C) MUST stay paused (hysteresis!).
        {
            mock.lock().unwrap().temp_c = 71;
        }
        std::thread::sleep(Duration::from_millis(80));
        assert!(guard.status_snapshot().thermal_paused);
        assert_eq!(mock.lock().unwrap().locked_gr, None);

        // Cooling to <= 70C re-engages lock cleanly!
        {
            mock.lock().unwrap().temp_c = 70;
        }
        assert!(wait_until(Duration::from_millis(500), || {
            let snap = guard.status_snapshot();
            !snap.thermal_paused && snap.locked
        }));
        assert_eq!(mock.lock().unwrap().locked_gr, Some((2600, 2600)));

        // Brief exit (< 1500ms) followed by game re-entry cancels grace with ZERO reset!
        let resets_before_cancel = mock.lock().unwrap().reset_calls;
        guard.sync_active(false, false, Instant::now());
        std::thread::sleep(Duration::from_millis(300));
        assert!(guard.status_snapshot().locked);
        guard.sync_active(true, false, Instant::now());
        std::thread::sleep(Duration::from_millis(100));
        assert!(guard.status_snapshot().locked);
        assert_eq!(mock.lock().unwrap().reset_calls, resets_before_cancel);

        // Game exits (`games == 0`): stays locked during 1500ms grace, resets right after 1500ms!
        let t_exit = Instant::now();
        guard.sync_active(false, false, t_exit);
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            guard.status_snapshot().locked,
            "must remain locked during 1500ms grace"
        );
        assert!(wait_until(Duration::from_millis(1600), || {
            !guard.status_snapshot().locked
        }));
        assert!(t_exit.elapsed() >= Duration::from_millis(1450));
        {
            let st = mock.lock().unwrap();
            assert_eq!(st.locked_gr, None);
            assert_eq!(st.locked_mem, None);
            assert!(!journal.exists());
        }

        // After returning to idle (`games == 0`), worker wakeups remain completely frozen (0 idle wakeups!).
        let wakeups_at_idle = guard.status_snapshot().worker_wakeups;
        let tel_at_idle = mock.lock().unwrap().telemetry_calls;
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(guard.status_snapshot().worker_wakeups, wakeups_at_idle);
        assert_eq!(mock.lock().unwrap().telemetry_calls, tel_at_idle);
    }

    #[test]
    fn guard_drop_resets_locked_clocks_immediately_and_recovers_leftover_journal() {
        let root = FakeRoot::new("gpu-guard-drop");
        let journal = root.path("run/nfua-sched/gpu-locked");
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        fs::write(&journal, "00000000:2B:00.0\n").unwrap();

        let mock = default_mock_state();
        {
            let mut st = mock.lock().unwrap();
            st.locked_gr = Some((2600, 2600));
            st.locked_mem = Some((10501, 10501));
        }
        let mock_factory_state = Arc::clone(&mock);

        let mut guard = EsportsGpuClockGuard::with_options(
            GpuClocksConfig::default(),
            silicon_link::SharedLinkPage::new(),
            GuardWorkerOptions {
                journal: journal.clone(),
                exit_grace: Duration::from_millis(1500),
                monitor_interval: Duration::from_millis(25),
                backend_factory: Box::new(move || {
                    Some(Box::new(MockNvml {
                        state: Arc::clone(&mock_factory_state),
                    }))
                }),
                is_suspended: Box::new(|_| false),
            },
        );

        // Crash-recovery reset on leftover journal at startup.
        assert!(wait_until(Duration::from_millis(500), || {
            mock.lock().unwrap().reset_calls >= 1 && !journal.exists()
        }));

        // Lock during active game, then Drop immediately (no 1500ms grace on Drop!).
        guard.sync_active(true, false, Instant::now());
        assert!(wait_until(Duration::from_millis(500), || {
            guard.status_snapshot().locked
        }));
        let resets_before_drop = mock.lock().unwrap().reset_calls;
        let t_drop = Instant::now();
        drop(guard);
        assert!(t_drop.elapsed() < Duration::from_millis(500));
        let st = mock.lock().unwrap();
        assert_eq!(st.reset_calls, resets_before_drop + 1);
        assert_eq!(st.locked_gr, None);
        assert_eq!(st.locked_mem, None);
        assert!(!journal.exists());
    }

    #[test]
    fn guard_no_nvml_fallback_is_graceful_and_silent() {
        let root = FakeRoot::new("gpu-guard-nonvml");
        let journal = root.path("run/nfua-sched/gpu-locked");
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        let probes = Arc::new(AtomicUsize::new(0));
        let probes_bg = Arc::clone(&probes);

        let mut guard = EsportsGpuClockGuard::with_options(
            GpuClocksConfig::default(),
            silicon_link::SharedLinkPage::new(),
            GuardWorkerOptions {
                journal: journal.clone(),
                exit_grace: Duration::from_millis(50),
                monitor_interval: Duration::from_millis(20),
                backend_factory: Box::new(move || {
                    probes_bg.fetch_add(1, Ordering::SeqCst);
                    None
                }),
                is_suspended: Box::new(|_| false),
            },
        );

        guard.sync_active(true, false, Instant::now());
        std::thread::sleep(Duration::from_millis(80));
        assert!(!guard.status_snapshot().locked);
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        assert!(!journal.exists());
        guard.sync_active(false, false, Instant::now());
        drop(guard);
    }

    #[test]
    fn gpu_clocks_json_reads_thermal_ceiling_and_validates_bounds() {
        let c = parse_gpu_clocks_json(
            r#"{"card":"00000000:2B:00.0","core_cap_mhz":2600,"thermal_ceiling_c":72,"mode":"snappy"}"#,
        );
        assert_eq!(c.core_cap_mhz, Some(2600));
        assert_eq!(c.thermal_ceiling_c, Some(72));
        assert_eq!(c.effective_thermal_ceiling(), 72);

        // Out-of-bounds thermal ceiling falls back cleanly to default 76C.
        let bad = parse_gpu_clocks_json(r#"{"thermal_ceiling_c":120}"#);
        assert_eq!(bad.thermal_ceiling_c, None);
        assert_eq!(bad.effective_thermal_ceiling(), DEFAULT_THERMAL_CEILING_C);
    }

    #[test]
    fn guard_respects_user_adaptive_only_and_never_spins_when_dgpu_suspended() {
        let root = FakeRoot::new("gpu-guard-adaptive-susp");
        let journal = root.path("run/nfua-sched/gpu-locked");
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        let mock = default_mock_state();
        let mock_factory_state = Arc::clone(&mock);
        let suspended_flag = Arc::new(AtomicBool::new(true));
        let suspended_bg = Arc::clone(&suspended_flag);

        let mut cfg = GpuClocksConfig {
            user_adaptive_only: true,
            ..Default::default()
        };
        let mut guard = EsportsGpuClockGuard::with_options(
            cfg.clone(),
            silicon_link::SharedLinkPage::new(),
            GuardWorkerOptions {
                journal: journal.clone(),
                exit_grace: Duration::from_millis(50),
                monitor_interval: Duration::from_millis(40),
                backend_factory: Box::new(move || {
                    Some(Box::new(MockNvml {
                        state: Arc::clone(&mock_factory_state),
                    }))
                }),
                is_suspended: Box::new(move |_| suspended_bg.load(Ordering::SeqCst)),
            },
        );

        // Adaptive-only config: even when active, zero locks and zero wakeups.
        guard.sync_active(true, false, Instant::now());
        std::thread::sleep(Duration::from_millis(80));
        assert!(!guard.status_snapshot().locked);
        assert_eq!(mock.lock().unwrap().set_calls, 0);
        assert_eq!(guard.status_snapshot().worker_wakeups, 0);

        // Switch to snappy while dGPU is runtime-suspended: must NOT busy-spin.
        cfg.user_adaptive_only = false;
        guard.cached_cfg = cfg.clone();
        guard.sync_active(true, false, Instant::now());
        std::thread::sleep(Duration::from_millis(130));
        let wakeups_while_susp = guard.status_snapshot().worker_wakeups;
        assert!(
            wakeups_while_susp <= 8,
            "suspended dGPU must sleep monitor_interval, not spin (wakeups={wakeups_while_susp})"
        );
        assert_eq!(mock.lock().unwrap().set_calls, 0);

        // Wake dGPU from D3: engages Solid-P0 immediately on next monitor cycle.
        suspended_flag.store(false, Ordering::SeqCst);
        guard.notify_telemetry_event();
        assert!(wait_until(Duration::from_millis(500), || {
            guard.status_snapshot().locked
        }));

        // User switches back to adaptive mid-game: resets immediately with zero grace!
        cfg.user_adaptive_only = true;
        guard.cached_cfg = cfg;
        guard.sync_active(true, false, Instant::now());
        assert!(wait_until(Duration::from_millis(500), || {
            !guard.status_snapshot().locked
        }));
        assert!(!journal.exists());
    }
}
