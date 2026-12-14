//! Multi-GPU telemetry engine: lazy `dlopen("libnvidia-ml.so.1")` NVIDIA NVML +
//! full Linux DRM sysfs/hwmon/fdinfo reader for AMD (`amdgpu`/`radeon`),
//! Intel (`i915`/`xe` integrated & Arc), and multi-GPU laptops (`GPU 0`, `GPU 1`, ...).
//!
//! NVML is loaded while the Task Manager window is visible. On hide it is unloaded via
//! `nvmlShutdown` + `dlclose`, unless an NVIDIA card is the primary display GPU (`boot_vga`)
//! and no NVIDIA card is runtime-suspended: such a desktop GPU never autosuspends, so the tray
//! keeps polling it and its history stays continuous.
//! Sleeping dGPUs (`runtime_status == suspended|suspending|error`) are NEVER woken.

use std::collections::{HashMap, HashSet};
use std::ffi::CStr;
use std::fs;
use std::path::{Path, PathBuf};

pub const GPU_HAS_ENGINES: u32 = 1 << 0;
pub const GPU_HAS_VRAM: u32 = 1 << 1;
pub const GPU_HAS_SHARED: u32 = 1 << 2;
pub const GPU_HAS_TEMP: u32 = 1 << 3;
pub const GPU_HAS_POWER: u32 = 1 << 4;
pub const GPU_HAS_POWER_LIMIT: u32 = 1 << 5;
pub const GPU_HAS_FAN: u32 = 1 << 6;
pub const GPU_HAS_CLOCK_GFX: u32 = 1 << 7;
pub const GPU_HAS_CLOCK_MEM: u32 = 1 << 8;
pub const GPU_HAS_PCIE: u32 = 1 << 9;
#[allow(dead_code)]
pub const GPU_HAS_ALL: u32 = 0x3ff;

const NVML_SUCCESS: libc::c_int = 0;
const NVML_ERROR_INSUFFICIENT_SIZE: libc::c_int = 7;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NvmlUtil {
    gpu: libc::c_uint,
    memory: libc::c_uint,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NvmlMem {
    total: libc::c_ulonglong,
    free: libc::c_ulonglong,
    used: libc::c_ulonglong,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NvmlPciInfo {
    bus_id_legacy: [libc::c_char; 16],
    domain: libc::c_uint,
    bus: libc::c_uint,
    device: libc::c_uint,
    pci_device_id: libc::c_uint,
    pci_sub_system_id: libc::c_uint,
    bus_id: [libc::c_char; 32],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NvmlProcInfo {
    pid: libc::c_uint,
    used_gpu_memory: libc::c_ulonglong,
    gpu_instance_id: libc::c_uint,
    compute_instance_id: libc::c_uint,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NvmlProcUtil {
    pid: libc::c_uint,
    time_stamp: libc::c_ulonglong,
    sm_util: libc::c_uint,
    mem_util: libc::c_uint,
    enc_util: libc::c_uint,
    dec_util: libc::c_uint,
}

#[derive(Debug, Clone, Default)]
pub struct GpuProcStat {
    pub sm_pct: u32,
    #[allow(dead_code)]
    pub vram_kb: u64,
    #[allow(dead_code)]
    pub shared_kb: u64,
    pub engine: String,
}

#[derive(Debug, Clone)]
pub struct GpuSample {
    pub available: bool,
    pub index: usize,
    pub id: String,
    pub slot: String,
    pub name: String,
    pub driver: String,
    pub is_nvml: bool,
    pub is_igpu: bool,
    pub video_unsplit: bool,
    pub clock_idle: bool,
    pub asleep: bool,
    /// PCI `boot_vga == 1`: the primary display GPU, which stays powered while the desktop runs.
    pub boot_vga: bool,
    pub has: u32,
    pub util_3d: f32,
    pub util_copy: f32,
    pub util_enc: f32,
    pub util_dec: f32,
    pub vram_used_kb: u64,
    pub vram_total_kb: u64,
    pub shared_used_kb: u64,
    pub shared_total_kb: u64,
    pub temp_c: i32,
    pub power_w: f32,
    pub power_limit_w: f32,
    pub fan_pct: i32,
    pub clock_gfx_mhz: u32,
    pub clock_mem_mhz: u32,
    pub pcie_gen: u32,
    pub pcie_width: u32,
    pub procs: HashMap<u32, GpuProcStat>,
}

impl Default for GpuSample {
    fn default() -> Self {
        Self {
            available: false,
            index: 0,
            id: "gpu".into(),
            slot: String::new(),
            name: "GPU 0".into(),
            driver: String::new(),
            is_nvml: false,
            is_igpu: false,
            video_unsplit: false,
            clock_idle: false,
            asleep: false,
            boot_vga: false,
            has: 0,
            util_3d: 0.0,
            util_copy: 0.0,
            util_enc: 0.0,
            util_dec: 0.0,
            vram_used_kb: 0,
            vram_total_kb: 0,
            shared_used_kb: 0,
            shared_total_kb: 0,
            temp_c: 0,
            power_w: 0.0,
            power_limit_w: 0.0,
            fan_pct: -1,
            clock_gfx_mhz: 0,
            clock_mem_mhz: 0,
            pcie_gen: 0,
            pcie_width: 0,
            procs: HashMap::new(),
        }
    }
}

struct NvmlDev {
    dev: *mut libc::c_void,
    name: String,
    slot: String,
    last_ts: u64,
}

pub struct NvmlReader {
    handle: *mut libc::c_void,
    devs: Vec<NvmlDev>,
    driver: String,
    fn_shutdown: Option<unsafe extern "C" fn() -> libc::c_int>,
    fn_util: Option<unsafe extern "C" fn(*mut libc::c_void, *mut NvmlUtil) -> libc::c_int>,
    fn_mem: Option<unsafe extern "C" fn(*mut libc::c_void, *mut NvmlMem) -> libc::c_int>,
    fn_enc: Option<unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_uint, *mut libc::c_uint) -> libc::c_int>,
    fn_dec: Option<unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_uint, *mut libc::c_uint) -> libc::c_int>,
    fn_temp: Option<unsafe extern "C" fn(*mut libc::c_void, libc::c_int, *mut libc::c_uint) -> libc::c_int>,
    fn_power: Option<unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_uint) -> libc::c_int>,
    fn_plimit: Option<unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_uint) -> libc::c_int>,
    fn_fan: Option<unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_uint) -> libc::c_int>,
    fn_clock: Option<unsafe extern "C" fn(*mut libc::c_void, libc::c_int, *mut libc::c_uint) -> libc::c_int>,
    fn_pcie_gen: Option<unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_uint) -> libc::c_int>,
    fn_pcie_width: Option<unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_uint) -> libc::c_int>,
    fn_gfx_procs: Option<unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_uint, *mut NvmlProcInfo) -> libc::c_int>,
    fn_compute_procs: Option<unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_uint, *mut NvmlProcInfo) -> libc::c_int>,
    fn_proc_util: Option<unsafe extern "C" fn(*mut libc::c_void, *mut NvmlProcUtil, *mut libc::c_uint, libc::c_ulonglong) -> libc::c_int>,
}

fn query_nvml_vec<T: Default + Clone, F>(initial_cap: usize, max_cap: usize, mut call: F) -> Vec<T>
where
    F: FnMut(&mut [T], &mut libc::c_uint) -> libc::c_int,
{
    let mut cap = initial_cap.clamp(1, max_cap);
    let mut buf = vec![T::default(); cap];
    for _ in 0..4 {
        let mut n = buf.len() as libc::c_uint;
        let rc = call(&mut buf, &mut n);
        if rc == NVML_SUCCESS {
            buf.truncate((n as usize).min(buf.len()));
            return buf;
        }
        if rc == NVML_ERROR_INSUFFICIENT_SIZE {
            let needed = (n as usize).saturating_add(16).min(max_cap);
            if needed <= buf.len() {
                if buf.len() >= max_cap {
                    break;
                }
                cap = buf.len().saturating_mul(2).min(max_cap);
            } else {
                cap = needed;
            }
            buf.resize(cap, T::default());
            continue;
        }
        return Vec::new();
    }
    Vec::new()
}

fn strip_gpu_prefix(eng: &str) -> &str {
    if let Some(rest) = eng.strip_prefix("GPU ") {
        if let Some((num, tail)) = rest.split_once(" - ") {
            if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
                return tail;
            }
        }
    }
    eng
}

fn apply_nvml_proc_samples(
    idx: usize,
    procs: &mut HashMap<u32, GpuProcStat>,
    gfx: &[NvmlProcInfo],
    compute: &[NvmlProcInfo],
    utils: &[NvmlProcUtil],
    last_ts: &mut u64,
) {
    for info in gfx {
        let vkb = if info.used_gpu_memory == u64::MAX {
            0
        } else {
            info.used_gpu_memory / 1024
        };
        let ent = procs.entry(info.pid).or_insert_with(|| GpuProcStat {
            sm_pct: 0,
            vram_kb: vkb,
            shared_kb: 0,
            engine: "3D".into(),
        });
        ent.vram_kb = ent.vram_kb.max(vkb);
        if ent.engine.is_empty() {
            ent.engine = "3D".into();
        }
    }
    for info in compute {
        let vkb = if info.used_gpu_memory == u64::MAX {
            0
        } else {
            info.used_gpu_memory / 1024
        };
        let ent = procs.entry(info.pid).or_insert_with(|| GpuProcStat {
            sm_pct: 0,
            vram_kb: vkb,
            shared_kb: 0,
            engine: "Compute".into(),
        });
        ent.vram_kb = ent.vram_kb.max(vkb);
        if ent.engine.is_empty() {
            ent.engine = "Compute".into();
        }
    }
    let mut max_ts = *last_ts;
    for u in utils {
        max_ts = max_ts.max(u.time_stamp);
        let pct = u.sm_util.max(u.enc_util).max(u.dec_util).min(100);
        let eng = if u.enc_util > u.sm_util && u.enc_util >= u.dec_util {
            "Video Encode"
        } else if u.dec_util > u.sm_util {
            "Video Decode"
        } else {
            "3D"
        };
        let ent = procs.entry(u.pid).or_insert_with(|| GpuProcStat {
            sm_pct: 0,
            vram_kb: 0,
            shared_kb: 0,
            engine: eng.into(),
        });
        if pct > ent.sm_pct || (pct > 0 && pct >= ent.sm_pct) {
            ent.sm_pct = pct;
            if !(eng == "3D" && ent.engine == "Compute") {
                ent.engine = eng.into();
            }
        } else if ent.engine.is_empty() {
            ent.engine = eng.into();
        }
    }
    *last_ts = max_ts;
    for ent in procs.values_mut() {
        if !ent.engine.is_empty() {
            let suf = strip_gpu_prefix(&ent.engine).to_string();
            ent.engine = format!("GPU {idx} - {suf}");
        }
    }
}

fn normalize_pci_slot(raw: &str) -> String {
    let s = raw.trim().to_ascii_lowercase();
    // NVML returns "00000000:01:00.0" (8-digit domain) while sysfs uses "0000:01:00.0" (4-digit)
    if s.len() == 16 && s.starts_with("0000") && s.as_bytes().get(8) == Some(&b':') {
        s[4..].to_string()
    } else {
        s
    }
}

impl NvmlReader {
    pub fn try_open() -> Option<Self> {
        if std::env::var("NFUA_TASKMGR_NO_GPU").as_deref() == Ok("1") {
            return None;
        }
        unsafe {
            let h = libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if h.is_null() {
                return None;
            }
            macro_rules! opt_sym {
                ($s:literal, $ty:ty) => {{
                    let p = libc::dlsym(h, $s.as_ptr());
                    if p.is_null() {
                        None
                    } else {
                        Some(std::mem::transmute::<*mut libc::c_void, $ty>(p))
                    }
                }};
            }
            let fn_init = opt_sym!(c"nvmlInit_v2", unsafe extern "C" fn() -> libc::c_int);
            let fn_shutdown = opt_sym!(c"nvmlShutdown", unsafe extern "C" fn() -> libc::c_int);
            let fn_count = opt_sym!(
                c"nvmlDeviceGetCount_v2",
                unsafe extern "C" fn(*mut libc::c_uint) -> libc::c_int
            );
            let fn_handle = opt_sym!(
                c"nvmlDeviceGetHandleByIndex_v2",
                unsafe extern "C" fn(libc::c_uint, *mut *mut libc::c_void) -> libc::c_int
            );
            let fn_name = opt_sym!(
                c"nvmlDeviceGetName",
                unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_char, libc::c_uint) -> libc::c_int
            );
            let fn_pci = opt_sym!(
                c"nvmlDeviceGetPciInfo_v3",
                unsafe extern "C" fn(*mut libc::c_void, *mut NvmlPciInfo) -> libc::c_int
            )
            .or_else(|| {
                opt_sym!(
                    c"nvmlDeviceGetPciInfo",
                    unsafe extern "C" fn(*mut libc::c_void, *mut NvmlPciInfo) -> libc::c_int
                )
            });
            let fn_drv = opt_sym!(
                c"nvmlSystemGetDriverVersion",
                unsafe extern "C" fn(*mut libc::c_char, libc::c_uint) -> libc::c_int
            );

            let Some(init) = fn_init else {
                libc::dlclose(h);
                return None;
            };
            if init() != 0 {
                libc::dlclose(h);
                return None;
            }
            let mut count: libc::c_uint = 0;
            if fn_count.is_none_or(|f| f(&mut count) != 0) || count == 0 {
                if let Some(sh) = fn_shutdown {
                    sh();
                }
                libc::dlclose(h);
                return None;
            }
            let Some(get_handle) = fn_handle else {
                if let Some(sh) = fn_shutdown {
                    sh();
                }
                libc::dlclose(h);
                return None;
            };
            let mut dbuf = [0i8; 64];
            let driver = if let Some(f) = fn_drv {
                if f(dbuf.as_mut_ptr(), 64) == 0 {
                    CStr::from_ptr(dbuf.as_ptr()).to_string_lossy().into_owned()
                } else {
                    String::new()
                }
            } else {
                String::new()
            };

            let mut devs = Vec::new();
            for i in 0..count.min(16) {
                let mut dev: *mut libc::c_void = std::ptr::null_mut();
                if get_handle(i, &mut dev) != 0 || dev.is_null() {
                    continue;
                }
                let mut nbuf = [0i8; 96];
                let name = if let Some(f) = fn_name {
                    if f(dev, nbuf.as_mut_ptr(), 96) == 0 {
                        CStr::from_ptr(nbuf.as_ptr()).to_string_lossy().into_owned()
                    } else {
                        "NVIDIA GPU".into()
                    }
                } else {
                    "NVIDIA GPU".into()
                };
                let mut slot = String::new();
                if let Some(f) = fn_pci {
                    let mut pi = NvmlPciInfo::default();
                    if f(dev, &mut pi) == 0 {
                        let raw = CStr::from_ptr(pi.bus_id.as_ptr()).to_string_lossy();
                        if !raw.is_empty() {
                            slot = normalize_pci_slot(&raw);
                        } else {
                            let leg = CStr::from_ptr(pi.bus_id_legacy.as_ptr()).to_string_lossy();
                            slot = normalize_pci_slot(&leg);
                        }
                    }
                }
                devs.push(NvmlDev {
                    dev,
                    name,
                    slot,
                    last_ts: 0,
                });
            }
            if devs.is_empty() {
                if let Some(sh) = fn_shutdown {
                    sh();
                }
                libc::dlclose(h);
                return None;
            }

            Some(Self {
                handle: h,
                devs,
                driver,
                fn_shutdown,
                fn_util: opt_sym!(
                    c"nvmlDeviceGetUtilizationRates",
                    unsafe extern "C" fn(*mut libc::c_void, *mut NvmlUtil) -> libc::c_int
                ),
                fn_mem: opt_sym!(
                    c"nvmlDeviceGetMemoryInfo",
                    unsafe extern "C" fn(*mut libc::c_void, *mut NvmlMem) -> libc::c_int
                ),
                fn_enc: opt_sym!(
                    c"nvmlDeviceGetEncoderUtilization",
                    unsafe extern "C" fn(*mut libc::c_void, *mut u32, *mut u32) -> libc::c_int
                ),
                fn_dec: opt_sym!(
                    c"nvmlDeviceGetDecoderUtilization",
                    unsafe extern "C" fn(*mut libc::c_void, *mut u32, *mut u32) -> libc::c_int
                ),
                fn_temp: opt_sym!(
                    c"nvmlDeviceGetTemperature",
                    unsafe extern "C" fn(*mut libc::c_void, libc::c_int, *mut u32) -> libc::c_int
                ),
                fn_power: opt_sym!(
                    c"nvmlDeviceGetPowerUsage",
                    unsafe extern "C" fn(*mut libc::c_void, *mut u32) -> libc::c_int
                ),
                fn_plimit: opt_sym!(
                    c"nvmlDeviceGetEnforcedPowerLimit",
                    unsafe extern "C" fn(*mut libc::c_void, *mut u32) -> libc::c_int
                ),
                fn_fan: opt_sym!(
                    c"nvmlDeviceGetFanSpeed",
                    unsafe extern "C" fn(*mut libc::c_void, *mut u32) -> libc::c_int
                ),
                fn_clock: opt_sym!(
                    c"nvmlDeviceGetClockInfo",
                    unsafe extern "C" fn(*mut libc::c_void, libc::c_int, *mut u32) -> libc::c_int
                ),
                fn_pcie_gen: opt_sym!(
                    c"nvmlDeviceGetCurrPcieLinkGeneration",
                    unsafe extern "C" fn(*mut libc::c_void, *mut u32) -> libc::c_int
                ),
                fn_pcie_width: opt_sym!(
                    c"nvmlDeviceGetCurrPcieLinkWidth",
                    unsafe extern "C" fn(*mut libc::c_void, *mut u32) -> libc::c_int
                ),
                fn_gfx_procs: opt_sym!(
                    c"nvmlDeviceGetGraphicsRunningProcesses_v3",
                    unsafe extern "C" fn(*mut libc::c_void, *mut u32, *mut NvmlProcInfo) -> libc::c_int
                ),
                fn_compute_procs: opt_sym!(
                    c"nvmlDeviceGetComputeRunningProcesses_v3",
                    unsafe extern "C" fn(*mut libc::c_void, *mut u32, *mut NvmlProcInfo) -> libc::c_int
                ),
                fn_proc_util: opt_sym!(
                    c"nvmlDeviceGetProcessUtilization",
                    unsafe extern "C" fn(*mut libc::c_void, *mut NvmlProcUtil, *mut u32, u64) -> libc::c_int
                ),
            })
        }
    }

    pub fn sample_all(&mut self, want_procs: bool) -> Vec<GpuSample> {
        let mut out = Vec::with_capacity(self.devs.len());
        let drv = self.driver.clone();
        for (idx, d) in self.devs.iter_mut().enumerate() {
            let mut s = GpuSample {
                available: true,
                index: idx,
                id: if idx == 0 { "gpu".into() } else { format!("gpu:{idx}") },
                slot: d.slot.clone(),
                name: d.name.clone(),
                driver: drv.clone(),
                is_nvml: true,
                is_igpu: false,
                has: 0,
                fan_pct: -1,
                ..Default::default()
            };
            unsafe {
                if let Some(f) = self.fn_util {
                    let mut u = NvmlUtil::default();
                    if f(d.dev, &mut u) == 0 {
                        s.util_3d = (u.gpu as f32).min(100.0);
                        s.util_copy = (u.memory as f32).min(100.0);
                        s.has |= GPU_HAS_ENGINES;
                    }
                }
                if let Some(f) = self.fn_mem {
                    let mut m = NvmlMem::default();
                    if f(d.dev, &mut m) == 0 {
                        s.vram_used_kb = m.used / 1024;
                        s.vram_total_kb = m.total / 1024;
                        s.has |= GPU_HAS_VRAM;
                    }
                }
                if let Some(f) = self.fn_enc {
                    let (mut u, mut sp) = (0u32, 0u32);
                    if f(d.dev, &mut u, &mut sp) == 0 {
                        s.util_enc = (u as f32).min(100.0);
                        s.has |= GPU_HAS_ENGINES;
                    }
                }
                if let Some(f) = self.fn_dec {
                    let (mut u, mut sp) = (0u32, 0u32);
                    if f(d.dev, &mut u, &mut sp) == 0 {
                        s.util_dec = (u as f32).min(100.0);
                        s.has |= GPU_HAS_ENGINES;
                    }
                }
                if let Some(f) = self.fn_temp {
                    let mut t = 0u32;
                    if f(d.dev, 0, &mut t) == 0 {
                        s.temp_c = t as i32;
                        s.has |= GPU_HAS_TEMP;
                    }
                }
                if let Some(f) = self.fn_power {
                    let mut mw = 0u32;
                    if f(d.dev, &mut mw) == 0 {
                        s.power_w = mw as f32 / 1000.0;
                        s.has |= GPU_HAS_POWER;
                    }
                }
                if let Some(f) = self.fn_plimit {
                    let mut mw = 0u32;
                    if f(d.dev, &mut mw) == 0 {
                        s.power_limit_w = mw as f32 / 1000.0;
                        s.has |= GPU_HAS_POWER_LIMIT;
                    }
                }
                if let Some(f) = self.fn_fan {
                    let mut fp = 0u32;
                    if f(d.dev, &mut fp) == 0 {
                        s.fan_pct = fp as i32;
                        s.has |= GPU_HAS_FAN;
                    }
                }
                if let Some(f) = self.fn_clock {
                    let mut c = 0u32;
                    if f(d.dev, 0, &mut c) == 0 {
                        s.clock_gfx_mhz = c;
                        s.has |= GPU_HAS_CLOCK_GFX;
                    }
                    let mut mc = 0u32;
                    if f(d.dev, 2, &mut mc) == 0 {
                        s.clock_mem_mhz = mc;
                        s.has |= GPU_HAS_CLOCK_MEM;
                    }
                }
                let mut pcie_ok = false;
                if let Some(f) = self.fn_pcie_gen {
                    let mut g = 0u32;
                    if f(d.dev, &mut g) == 0 && g > 0 {
                        s.pcie_gen = g;
                        pcie_ok = true;
                    }
                }
                if let Some(f) = self.fn_pcie_width {
                    let mut w = 0u32;
                    if f(d.dev, &mut w) == 0 && w > 0 {
                        s.pcie_width = w;
                        pcie_ok = true;
                    }
                }
                if pcie_ok {
                    s.has |= GPU_HAS_PCIE;
                }
                if want_procs {
                    let gfx = if let Some(f) = self.fn_gfx_procs {
                        query_nvml_vec(64, 4096, |buf, n| f(d.dev, n, buf.as_mut_ptr()))
                    } else {
                        Vec::new()
                    };
                    let compute = if let Some(f) = self.fn_compute_procs {
                        query_nvml_vec(64, 4096, |buf, n| f(d.dev, n, buf.as_mut_ptr()))
                    } else {
                        Vec::new()
                    };
                    let utils = if let Some(f) = self.fn_proc_util {
                        let ts = d.last_ts;
                        query_nvml_vec(64, 8192, |buf, n| f(d.dev, buf.as_mut_ptr(), n, ts))
                    } else {
                        Vec::new()
                    };
                    apply_nvml_proc_samples(idx, &mut s.procs, &gfx, &compute, &utils, &mut d.last_ts);
                }
            }
            out.push(s);
        }
        out
    }
}

impl Drop for NvmlReader {
    fn drop(&mut self) {
        unsafe {
            if let Some(sh) = self.fn_shutdown {
                sh();
            }
            libc::dlclose(self.handle);
        }
    }
}

// ---------------------------------------------------------------------------
// Universal Linux DRM Scanner (AMD amdgpu, Intel i915/xe, NVIDIA, Multi-GPU)
// ---------------------------------------------------------------------------

pub(crate) fn is_card_entry(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("card") else { return false };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn is_nvidia_driver(driver: &str) -> bool {
    matches!(driver, "nvidia" | "nvidia_rs" | "nvidia-drm")
}

fn drm_usable(vendor: u32, driver: &str) -> bool {
    const SKIP: &[&str] = &[
        "simpledrm",
        "efidrm",
        "vesadrm",
        "virtio_gpu",
        "virtio-gpu",
        "vmwgfx",
        "qxl",
        "bochs-drm",
        "bochs",
        "cirrus",
        "cirrus-qemu",
        "vboxvideo",
        "hyperv_drm",
        "udl",
        "ast",
        "mgag200",
    ];
    if SKIP.contains(&driver) {
        return false;
    }
    matches!(vendor, 0x10de | 0x1002 | 0x8086)
        || matches!(
            driver,
            "amdgpu" | "radeon" | "i915" | "xe" | "nvidia" | "nvidia_rs" | "nouveau" | "panfrost" | "msm" | "v3d" | "vc4"
        )
}

fn uevent_field<'a>(uevent: &'a str, key: &str) -> &'a str {
    for ln in uevent.lines() {
        if let Some(rest) = ln.strip_prefix(key) {
            if let Some(val) = rest.strip_prefix('=') {
                return val.trim();
            }
        }
    }
    ""
}

pub(crate) fn parse_hex_u32(s: &str) -> u32 {
    let t = s.trim();
    let hex = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    u32::from_str_radix(hex, 16).unwrap_or(0)
}

fn parse_f64_prefix(s: &str) -> Option<f64> {
    let t = s.trim();
    let tok = t.split_whitespace().next()?;
    tok.parse::<f64>().ok()
}

fn pcie_gen_from_gt(speed_gt: f64) -> u32 {
    if speed_gt >= 60.0 {
        6
    } else if speed_gt >= 30.0 {
        5
    } else if speed_gt >= 15.0 {
        4
    } else if speed_gt >= 7.5 {
        3
    } else if speed_gt >= 4.5 {
        2
    } else if speed_gt > 0.0 {
        1
    } else {
        0
    }
}

fn intel_legacy_product(device: u32) -> Option<&'static str> {
    match device {
        0x0102 => Some("HD Graphics 2000"),
        0x0106 | 0x0156 | 0x0402 | 0x0406 | 0x0a06 => Some("HD Graphics"),
        0x0112 | 0x0116 | 0x0122 | 0x0126 => Some("HD Graphics 3000"),
        0x0152 => Some("HD Graphics 2500"),
        0x0162 | 0x0166 => Some("HD Graphics 4000"),
        0x016a => Some("HD Graphics P4000"),
        0x0412 | 0x0416 => Some("HD Graphics 4600"),
        0x041e | 0x0a16 => Some("HD Graphics 4400"),
        0x0a1e => Some("HD Graphics 4200"),
        0x0a26 => Some("HD Graphics 5000"),
        0x0a2e => Some("Iris Graphics 5100"),
        0x0d22 | 0x0d26 => Some("Iris Pro Graphics 5200"),
        _ => None,
    }
}

fn lookup_pci_name(sysroot: &Path, vendor: u32, device: u32, rev: u32) -> Option<String> {
    if vendor == 0 || device == 0 {
        return None;
    }
    let dev_hex = format!("{device:04x}");
    let ven_hex = format!("{vendor:04x}");
    let rev_hex = format!("{:02x}", rev & 0xff);

    // 1. AMD libdrm amdgpu.ids
    if vendor == 0x1002 {
        let candidates = [
            sysroot.join("usr/share/libdrm/amdgpu.ids"),
            PathBuf::from("/usr/share/libdrm/amdgpu.ids"),
        ];
        for p in &candidates {
            if let Ok(raw) = fs::read_to_string(p) {
                let mut any_rev: Option<String> = None;
                for ln in raw.lines() {
                    let t = ln.trim();
                    if t.is_empty() || t.starts_with('#') {
                        continue;
                    }
                    let mut parts = t.splitn(3, ',');
                    let (Some(d), Some(r), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
                        continue;
                    };
                    if d.trim().eq_ignore_ascii_case(&dev_hex) {
                        let nm = name.trim().to_string();
                        if r.trim().eq_ignore_ascii_case(&rev_hex) {
                            return Some(nm);
                        }
                        if any_rev.is_none() {
                            any_rev = Some(nm);
                        }
                    }
                }
                if any_rev.is_some() {
                    return any_rev;
                }
            }
        }
    }

    // 2. Standard pci.ids (matching C++ drm.cpp bracket extraction + vendor prefix)
    let id_files = [
        sysroot.join("usr/share/hwdata/pci.ids"),
        sysroot.join("usr/share/misc/pci.ids"),
        PathBuf::from("/usr/share/hwdata/pci.ids"),
        PathBuf::from("/usr/share/misc/pci.ids"),
    ];
    for p in &id_files {
        let Ok(raw) = fs::read_to_string(p) else { continue };
        let mut in_vendor = false;
        for ln in raw.lines() {
            if ln.is_empty() || ln.starts_with('#') {
                continue;
            }
            if !ln.starts_with('\t') {
                if in_vendor {
                    break;
                }
                if ln.len() > 6 && ln[..4].eq_ignore_ascii_case(&ven_hex) {
                    in_vendor = true;
                }
                continue;
            }
            if !in_vendor || ln.len() <= 7 || ln.as_bytes().get(1) == Some(&b'\t') {
                continue;
            }
            if ln[1..5].eq_ignore_ascii_case(&dev_hex) {
                let mut name = ln[6..].trim().to_string();
                if let (Some(lb), Some(rb)) = (name.find('['), name.rfind(']')) {
                    if rb > lb + 1 {
                        name = name[lb + 1..rb].to_string();
                    }
                } else if vendor == 0x8086 {
                    if let Some(prod) = intel_legacy_product(device) {
                        name = prod.to_string();
                    } else if let Some(stripped) = name.strip_suffix(" Controller") {
                        name = stripped.to_string();
                    }
                } else if let Some(stripped) = name.strip_suffix(" Controller") {
                    name = stripped.to_string();
                }
                let pre = match vendor {
                    0x1002 => "AMD ",
                    0x8086 => "Intel ",
                    0x10de => "NVIDIA ",
                    _ => "",
                };
                if !pre.is_empty() && !name.starts_with(pre) {
                    name = format!("{pre}{name}");
                }
                return Some(name);
            }
        }
    }
    None
}

fn fallback_gpu_name(vendor: u32, driver: &str) -> String {
    match vendor {
        0x1002 => "AMD Radeon Graphics".into(),
        0x8086 => "Intel Graphics".into(),
        0x10de => {
            if is_nvidia_driver(driver) {
                "NVIDIA GPU".into()
            } else {
                format!("NVIDIA Graphics ({driver})")
            }
        }
        _ => format!("GPU ({driver})"),
    }
}

/// Classify a DRM fdinfo engine name into C++ `DrmReader::engineClass`:
/// 1=3D, 2=Video Encode, 3=Video Decode, 4=Compute, 5=Copy, 6=Video Processing
fn fdinfo_engine_class(name: &str) -> usize {
    let n = name.to_ascii_lowercase();
    if n.starts_with("enc") || n.contains("_enc") || n.starts_with("nvenc") {
        2
    } else if n == "video-enhance" || n.starts_with("vecs") || n.starts_with("vpe") {
        6
    } else if n.starts_with("dec")
        || n.starts_with("video")
        || n.starts_with("vcs")
        || n.starts_with("jpeg")
        || n.starts_with("vcn")
        || n.starts_with("uvd")
        || n.starts_with("nvdec")
        || n.starts_with("nvjpg")
    {
        3
    } else if n.starts_with("compute") || n.starts_with("ccs") {
        4
    } else if n.starts_with("sdma") || n.starts_with("dma") || n.starts_with("copy") || n.starts_with("bcs") || n.starts_with("ce") {
        5
    } else {
        1
    }
}

fn parse_fdinfo_mem_kb(v: &str) -> u64 {
    let mut it = v.split_whitespace();
    let n = it.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    match it.next().unwrap_or("") {
        "KiB" | "kB" => n,
        "MiB" => n.saturating_mul(1024),
        "GiB" => n.saturating_mul(1024 * 1024),
        _ => n / 1024,
    }
}

#[derive(Default)]
struct FdClientPrev {
    ns: HashMap<String, u64>,
    cyc: HashMap<String, u64>,
    tot: HashMap<String, u64>,
    ts: f64,
    gen: u64,
}

#[derive(Default)]
struct EnergyPrev {
    uj: f64,
    ts: f64,
}

pub struct DrmScanner {
    pub(crate) sysroot: PathBuf,
    pci_cache: HashMap<(u32, u32, u32), String>,
    energy_prev: HashMap<String, EnergyPrev>,
    pid_fds: HashMap<u32, Vec<u32>>,
    fd_scan_tick: u64,
    fd_gen: u64,
    fd_prev: HashMap<String, FdClientPrev>,
}

impl DrmScanner {
    pub fn new() -> Self {
        let root = std::env::var("NFUA_GPU_ROOT")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("NFUA_SYSROOT").ok().filter(|s| !s.is_empty()))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        Self::with_sysroot(root)
    }

    pub fn with_sysroot(sysroot: PathBuf) -> Self {
        Self {
            sysroot,
            pci_cache: HashMap::new(),
            energy_prev: HashMap::new(),
            pid_fds: HashMap::new(),
            fd_scan_tick: 0,
            fd_gen: 0,
            fd_prev: HashMap::new(),
        }
    }

    fn resolve_name(&mut self, vendor: u32, device: u32, rev: u32, driver: &str) -> String {
        let key = (vendor, device, rev & 0xff);
        if let Some(cached) = self.pci_cache.get(&key) {
            return cached.clone();
        }
        let nm = lookup_pci_name(&self.sysroot, vendor, device, rev)
            .unwrap_or_else(|| fallback_gpu_name(vendor, driver));
        self.pci_cache.insert(key, nm.clone());
        nm
    }

    /// Scan all usable DRM GPUs under `<sysroot>/sys/class/drm/card[0-9]*`,
    /// ordered `boot_vga == 1` FIRST then ascending card index (matching C++ `drm.cpp`).
    pub fn sample_drm_cards(&mut self, now_sec: f64, want_fdinfo: bool, mem_total_kb: u64) -> Vec<GpuSample> {
        self.scan_cards(now_sec, want_fdinfo, mem_total_kb, false)
    }

    /// Tray-tick scan. Only the primary display GPU (`boot_vga == 1`, `runtime_status` awake)
    /// gets its telemetry read. Every other card gets an empty placeholder built from cached PCI
    /// identity and `runtime_status` alone, so a laptop dGPU (Radeon / Optimus) is never woken
    /// and its autosuspend timer is never reset, even while it is momentarily awake.
    pub fn sample_drm_cards_tray(&mut self, now_sec: f64, mem_total_kb: u64) -> Vec<GpuSample> {
        self.scan_cards(now_sec, false, mem_total_kb, true)
    }

    fn scan_cards(&mut self, now_sec: f64, want_fdinfo: bool, mem_total_kb: u64, tray: bool) -> Vec<GpuSample> {
        let drm_dir = self.sysroot.join("sys/class/drm");
        let Ok(rd) = fs::read_dir(&drm_dir) else {
            return Vec::new();
        };

        let mut entries: Vec<(u32, String, PathBuf)> = Vec::new();
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if is_card_entry(&name) {
                let num = name[4..].parse::<u32>().unwrap_or(u32::MAX);
                entries.push((num, name, e.path()));
            }
        }
        entries.sort_by_key(|(num, _, _)| *num);

        struct RawCard {
            card_num: u32,
            boot_vga: bool,
            sample: GpuSample,
        }

        let mut cards: Vec<RawCard> = Vec::new();
        for (card_num, _cname, card_path) in entries {
            let dev = card_path.join("device");
            let vendor_s = fs::read_to_string(dev.join("vendor")).unwrap_or_default();
            let vendor = parse_hex_u32(&vendor_s);
            let uevent = fs::read_to_string(dev.join("uevent")).unwrap_or_default();
            let driver = fs::read_link(dev.join("driver"))
                .ok()
                .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| uevent_field(&uevent, "DRIVER").to_string());
            if !drm_usable(vendor, &driver) {
                continue;
            }
            let slot = normalize_pci_slot(uevent_field(&uevent, "PCI_SLOT_NAME"));
            let boot_vga = fs::read_to_string(dev.join("boot_vga"))
                .map(|s| s.trim() == "1")
                .unwrap_or(false);
            let device_id = parse_hex_u32(&fs::read_to_string(dev.join("device")).unwrap_or_default());
            let rev = parse_hex_u32(&fs::read_to_string(dev.join("revision")).unwrap_or_default());
            let power_status = fs::read_to_string(dev.join("power/runtime_status"))
                .unwrap_or_default()
                .trim()
                .to_string();
            let asleep = matches!(power_status.as_str(), "suspended" | "suspending" | "error");
            // Tray: anything but the awake primary display GPU stays a placeholder (name filled
            // in from the previous full sample by the caller).
            let tray_placeholder = tray && (asleep || !boot_vga);

            let product_name = if asleep || tray_placeholder {
                String::new()
            } else {
                fs::read_to_string(dev.join("product_name"))
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            };
            let name = if !product_name.is_empty() {
                product_name
            } else if tray_placeholder {
                String::new()
            } else {
                self.resolve_name(vendor, device_id, rev, &driver)
            };

            let video_unsplit = matches!(driver.as_str(), "i915" | "xe");
            let mut s = GpuSample {
                available: true,
                slot: slot.clone(),
                name,
                driver: driver.clone(),
                is_nvml: false,
                is_igpu: false,
                video_unsplit,
                asleep,
                boot_vga,
                fan_pct: -1,
                ..Default::default()
            };

            // PCIe link speed/width. Also read for NVIDIA cards: `merge_gpus` prefers it over NVML,
            // whose width query answers 0 under the `nvidia_rs` kernel driver. A sleeping card is
            // left alone.
            if !asleep && !tray_placeholder {
                if let (Some(spd), Some(wid)) = (
                    fs::read_to_string(dev.join("current_link_speed")).ok().and_then(|t| parse_f64_prefix(&t)),
                    fs::read_to_string(dev.join("current_link_width")).ok().and_then(|t| parse_f64_prefix(&t)),
                ) {
                    let gen = pcie_gen_from_gt(spd);
                    if gen > 0 && wid > 0.0 {
                        s.pcie_gen = gen;
                        s.pcie_width = wid.round() as u32;
                        s.has |= GPU_HAS_PCIE;
                    }
                }
            }

            if asleep || tray_placeholder || is_nvidia_driver(&driver) {
                cards.push(RawCard { card_num, boot_vga, sample: s });
                continue;
            }

            let is_amd = matches!(driver.as_str(), "amdgpu" | "radeon");
            if is_amd {
                if let Ok(b) = fs::read_to_string(dev.join("gpu_busy_percent")) {
                    if let Ok(v) = b.trim().parse::<f32>() {
                        s.util_3d = v.clamp(0.0, 100.0);
                        s.has |= GPU_HAS_ENGINES;
                    }
                }
                if let (Ok(u), Ok(t)) = (
                    fs::read_to_string(dev.join("mem_info_vram_used")),
                    fs::read_to_string(dev.join("mem_info_vram_total")),
                ) {
                    let used = u.trim().parse::<u64>().unwrap_or(0) / 1024;
                    let tot = t.trim().parse::<u64>().unwrap_or(0) / 1024;
                    if tot > 0 {
                        s.vram_used_kb = used;
                        s.vram_total_kb = tot;
                        s.has |= GPU_HAS_VRAM;
                    }
                }
                if let (Ok(u), Ok(t)) = (
                    fs::read_to_string(dev.join("mem_info_gtt_used")),
                    fs::read_to_string(dev.join("mem_info_gtt_total")),
                ) {
                    let used = u.trim().parse::<u64>().unwrap_or(0) / 1024;
                    let tot = t.trim().parse::<u64>().unwrap_or(0) / 1024;
                    if tot > 0 {
                        s.shared_used_kb = used;
                        s.shared_total_kb = tot;
                        s.has |= GPU_HAS_SHARED;
                    }
                }
                // Integrated AMD APU with small/zero dedicated VRAM -> expose shared memory clearly
                if s.vram_total_kb == 0 && s.shared_total_kb > 0 {
                    s.is_igpu = true;
                }
            } else if driver == "i915" {
                let act = fs::read_to_string(card_path.join("gt_act_freq_mhz"))
                    .ok()
                    .and_then(|t| t.trim().parse::<f32>().ok());
                let cur = fs::read_to_string(card_path.join("gt_cur_freq_mhz"))
                    .or_else(|_| fs::read_to_string(card_path.join("rps_cur_freq_mhz")))
                    .ok()
                    .and_then(|t| t.trim().parse::<f32>().ok());
                if let Some(a) = act {
                    s.clock_idle = a <= 0.0;
                    s.clock_gfx_mhz = a.max(0.0).round() as u32;
                    s.has |= GPU_HAS_CLOCK_GFX;
                } else if let Some(c) = cur {
                    s.clock_gfx_mhz = c.max(0.0).round() as u32;
                    s.has |= GPU_HAS_CLOCK_GFX;
                }
                // Check discrete local VRAM (Arc); if absent, it's an integrated GPU with shared RAM!
                let vram_tot = fs::read_to_string(dev.join("lmem_total_bytes"))
                    .ok()
                    .and_then(|t| t.trim().parse::<u64>().ok())
                    .unwrap_or(0)
                    / 1024;
                if vram_tot > 0 {
                    s.vram_total_kb = vram_tot;
                    s.has |= GPU_HAS_VRAM;
                } else {
                    s.is_igpu = true;
                    s.shared_total_kb = mem_total_kb / 2;
                    s.has |= GPU_HAS_SHARED;
                }
            } else if driver == "xe" {
                let fdir = dev.join("tile0/gt0/freq0");
                let act = fs::read_to_string(fdir.join("act_freq"))
                    .ok()
                    .and_then(|t| t.trim().parse::<f32>().ok());
                let cur = fs::read_to_string(fdir.join("cur_freq"))
                    .ok()
                    .and_then(|t| t.trim().parse::<f32>().ok());
                if let Some(a) = act {
                    s.clock_idle = a <= 0.0;
                    s.clock_gfx_mhz = a.max(0.0).round() as u32;
                    s.has |= GPU_HAS_CLOCK_GFX;
                } else if let Some(c) = cur {
                    s.clock_gfx_mhz = c.max(0.0).round() as u32;
                    s.has |= GPU_HAS_CLOCK_GFX;
                }
                if s.vram_total_kb == 0 {
                    s.is_igpu = true;
                    s.shared_total_kb = mem_total_kb / 2;
                    s.has |= GPU_HAS_SHARED;
                }
            }

            // hwmon telemetry (temp, power, power cap, fan, AMD sclk/mclk)
            if let Ok(hw_rd) = fs::read_dir(dev.join("hwmon")) {
                let mut hwmons: Vec<PathBuf> = hw_rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("hwmon"))
                    })
                    .collect();
                hwmons.sort();
                if let Some(hdir) = hwmons.first() {
                    if let Ok(t) = fs::read_to_string(hdir.join("temp1_input")) {
                        if let Ok(mc) = t.trim().parse::<i32>() {
                            s.temp_c = mc / 1000;
                            s.has |= GPU_HAS_TEMP;
                        }
                    }
                    let pw_uw = fs::read_to_string(hdir.join("power1_average"))
                        .or_else(|_| fs::read_to_string(hdir.join("power1_input")))
                        .ok()
                        .and_then(|t| t.trim().parse::<f64>().ok());
                    if let Some(uw) = pw_uw {
                        s.power_w = (uw / 1_000_000.0) as f32;
                        s.has |= GPU_HAS_POWER;
                    } else if let Ok(en) = fs::read_to_string(hdir.join("energy1_input")) {
                        if let Ok(uj) = en.trim().parse::<f64>() {
                            let key = if !slot.is_empty() { slot.clone() } else { format!("card{card_num}") };
                            if let Some(prev) = self.energy_prev.get(&key) {
                                let dt = now_sec - prev.ts;
                                if dt > 0.05 && uj >= prev.uj {
                                    s.power_w = ((uj - prev.uj) / 1_000_000.0 / dt) as f32;
                                    s.has |= GPU_HAS_POWER;
                                }
                            }
                            self.energy_prev.insert(key, EnergyPrev { uj, ts: now_sec });
                        }
                    }
                    let cap_uw = fs::read_to_string(hdir.join("power1_cap"))
                        .or_else(|_| fs::read_to_string(hdir.join("power1_max")))
                        .ok()
                        .and_then(|t| t.trim().parse::<f64>().ok());
                    if let Some(uw) = cap_uw {
                        if uw > 0.0 {
                            s.power_limit_w = (uw / 1_000_000.0) as f32;
                            s.has |= GPU_HAS_POWER_LIMIT;
                        }
                    }
                    if let Ok(pwm) = fs::read_to_string(hdir.join("pwm1")) {
                        if let Ok(v) = pwm.trim().parse::<f32>() {
                            s.fan_pct = ((v / 255.0) * 100.0).clamp(0.0, 100.0).round() as i32;
                            s.has |= GPU_HAS_FAN;
                        }
                    } else if let Ok(rpm) = fs::read_to_string(hdir.join("fan1_input")) {
                        if let Ok(v) = rpm.trim().parse::<f32>() {
                            let max_rpm = fs::read_to_string(hdir.join("fan1_max"))
                                .ok()
                                .and_then(|t| t.trim().parse::<f32>().ok())
                                .filter(|&m| m > 0.0)
                                .unwrap_or(3000.0);
                            s.fan_pct = ((v / max_rpm) * 100.0).clamp(0.0, 100.0).round() as i32;
                            s.has |= GPU_HAS_FAN;
                        }
                    }
                    if is_amd {
                        if let Ok(f1) = fs::read_to_string(hdir.join("freq1_input")) {
                            if let Ok(hz) = f1.trim().parse::<f64>() {
                                s.clock_gfx_mhz = (hz / 1_000_000.0).round() as u32;
                                s.has |= GPU_HAS_CLOCK_GFX;
                            }
                        }
                        if let Ok(f2) = fs::read_to_string(hdir.join("freq2_input")) {
                            if let Ok(hz) = f2.trim().parse::<f64>() {
                                s.clock_mem_mhz = (hz / 1_000_000.0).round() as u32;
                                s.has |= GPU_HAS_CLOCK_MEM;
                            }
                        }
                    }
                }
            }

            cards.push(RawCard { card_num, boot_vga, sample: s });
        }

        // Exact C++ ordering: boot_vga == 1 FIRST, then card number ascending!
        cards.sort_by(|a, b| b.boot_vga.cmp(&a.boot_vga).then_with(|| a.card_num.cmp(&b.card_num)));
        let mut out: Vec<GpuSample> = cards.into_iter().map(|c| c.sample).collect();

        // Optional fdinfo engine & shared memory enrichment for non-NVIDIA cards
        if want_fdinfo && out.iter().any(|g| !g.asleep && !is_nvidia_driver(&g.driver)) {
            self.enrich_fdinfo(&mut out, now_sec);
        }

        out
    }

    fn enrich_fdinfo(&mut self, cards: &mut [GpuSample], now_sec: f64) {
        self.fd_gen = self.fd_gen.wrapping_add(1);
        let proc_root = self.sysroot.join("proc");

        // Refresh pid -> /dev/dri/* fd cache every 8 ticks (or first tick) so per-tick cost is ~0.1 ms
        if self.fd_scan_tick == 0 || self.fd_gen % 8 == 1 {
            self.fd_scan_tick = self.fd_gen;
            let mut next_fds: HashMap<u32, Vec<u32>> = HashMap::new();
            if let Ok(rd) = fs::read_dir(&proc_root) {
                for ent in rd.flatten() {
                    let Some(s) = ent.file_name().to_str().map(str::to_string) else { continue };
                    let Ok(pid) = s.parse::<u32>() else { continue };
                    let fd_dir = ent.path().join("fd");
                    let Ok(frd) = fs::read_dir(&fd_dir) else { continue };
                    let mut dri_fds = Vec::new();
                    for fe in frd.flatten() {
                        let Some(fs_name) = fe.file_name().to_str().map(str::to_string) else { continue };
                        let Ok(fd_num) = fs_name.parse::<u32>() else { continue };
                        if let Ok(target) = fs::read_link(fe.path()) {
                            if target.to_string_lossy().starts_with("/dev/dri/") {
                                dri_fds.push(fd_num);
                            }
                        }
                    }
                    if !dri_fds.is_empty() {
                        next_fds.insert(pid, dri_fds);
                    }
                }
            }
            self.pid_fds = next_fds;
        }

        let mut card_clients: HashSet<String> = HashSet::new();
        let mut card_engines: Vec<[f32; 7]> = vec![[0.0; 7]; cards.len()];
        let mut card_engines_seen: Vec<bool> = vec![false; cards.len()];
        let mut card_shared_kb: Vec<Option<u64>> = vec![None; cards.len()];

        let non_nv: Vec<usize> = cards
            .iter()
            .enumerate()
            .filter(|(_, c)| !is_nvidia_driver(&c.driver) && !c.asleep)
            .map(|(i, _)| i)
            .collect();
        let only_non_nv = if non_nv.len() == 1 { Some(non_nv[0]) } else { None };

        let pids: Vec<u32> = self.pid_fds.keys().copied().collect();
        for pid in pids {
            let Some(fds) = self.pid_fds.get(&pid).cloned() else { continue };
            let mut seen_proc_clients: HashSet<String> = HashSet::new();
            for fd in fds {
                let p = proc_root.join(pid.to_string()).join("fdinfo").join(fd.to_string());
                let Ok(text) = fs::read_to_string(&p) else { continue };

                let mut pdev = String::new();
                let mut client = String::new();
                let mut ns: HashMap<String, u64> = HashMap::new();
                let mut cap: HashMap<String, u64> = HashMap::new();
                let mut cyc: HashMap<String, u64> = HashMap::new();
                let mut tot: HashMap<String, u64> = HashMap::new();
                let mut vram_res = 0u64;
                let mut vram_mem = 0u64;
                let mut has_vram_res = false;
                let mut sh_res = 0u64;
                let mut sh_tot = 0u64;
                let mut has_sh_res = false;
                let mut has_sh = false;

                for ln in text.lines() {
                    let Some(rest) = ln.strip_prefix("drm-") else { continue };
                    let Some((k, v)) = rest.split_once(':') else { continue };
                    let val = v.trim();
                    if k == "pdev" {
                        pdev = normalize_pci_slot(val);
                    } else if k == "client-id" {
                        client = val.to_string();
                    } else if let Some(eng) = k.strip_prefix("engine-capacity-") {
                        if let Ok(n) = val.parse::<u64>() {
                            cap.insert(eng.to_string(), n.max(1));
                        }
                    } else if let Some(eng) = k.strip_prefix("engine-") {
                        let n = val.split_whitespace().next().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
                        ns.insert(eng.to_string(), n);
                    } else if let Some(eng) = k.strip_prefix("total-cycles-") {
                        let n = val.split_whitespace().next().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
                        tot.insert(eng.to_string(), n);
                    } else if let Some(eng) = k.strip_prefix("cycles-") {
                        let n = val.split_whitespace().next().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
                        cyc.insert(eng.to_string(), n);
                    } else if k.starts_with("resident-vram") || k.starts_with("resident-local") {
                        vram_res = vram_res.saturating_add(parse_fdinfo_mem_kb(val));
                        has_vram_res = true;
                    } else if k.starts_with("memory-vram") || k.starts_with("memory-local") {
                        vram_mem = vram_mem.saturating_add(parse_fdinfo_mem_kb(val));
                    } else if k.starts_with("resident-system") || k == "resident-gtt" {
                        sh_res = sh_res.saturating_add(parse_fdinfo_mem_kb(val));
                        has_sh_res = true;
                        has_sh = true;
                    } else if k.starts_with("total-system") || k == "total-gtt" || k == "memory-gtt" {
                        sh_tot = sh_tot.saturating_add(parse_fdinfo_mem_kb(val));
                        has_sh = true;
                    }
                }

                if client.is_empty() {
                    continue;
                }
                let ckey = format!("{pdev}/{client}");
                if !seen_proc_clients.insert(ckey.clone()) {
                    continue;
                }
                let ci = cards
                    .iter()
                    .position(|c| !pdev.is_empty() && c.slot == pdev)
                    .or(only_non_nv);
                let Some(ci) = ci else { continue };
                if is_nvidia_driver(&cards[ci].driver) || cards[ci].asleep {
                    continue;
                }

                if !ns.is_empty() || !cyc.is_empty() {
                    card_engines_seen[ci] = true;
                }
                let vram_kb = if has_vram_res { vram_res } else { vram_mem };
                let shared_kb = if has_sh_res { sh_res } else { sh_tot };

                let pkey = format!("{pid}/{ckey}");
                let prev = self.fd_prev.entry(pkey).or_default();
                let dt = now_sec - prev.ts;
                let mut busy = [0.0f32; 7];
                if prev.ts > 0.0 && dt > 0.01 {
                    for (name, &val) in &ns {
                        if let Some(&old) = prev.ns.get(name) {
                            if val >= old {
                                let c = cap.get(name).copied().unwrap_or(1).max(1) as f64;
                                let pct = ((val - old) as f64 / (dt * 1e9) * 100.0 / c) as f32;
                                let cls = fdinfo_engine_class(name);
                                busy[cls] = (busy[cls] + pct).min(100.0);
                            }
                        }
                    }
                    for (name, &val) in &cyc {
                        if let (Some(&old), Some(&old_t), Some(&now_t)) =
                            (prev.cyc.get(name), prev.tot.get(name), tot.get(name))
                        {
                            if val >= old && now_t > old_t {
                                let pct = ((val - old) as f64 / (now_t - old_t) as f64 * 100.0) as f32;
                                let cls = fdinfo_engine_class(name);
                                busy[cls] = (busy[cls] + pct).min(100.0);
                            }
                        }
                    }
                }
                prev.ns = ns;
                prev.cyc = cyc;
                prev.tot = tot;
                prev.ts = now_sec;
                prev.gen = self.fd_gen;

                let first_for_card = card_clients.insert(ckey);
                if first_for_card && has_sh {
                    let cur = card_shared_kb[ci].unwrap_or(0);
                    card_shared_kb[ci] = Some(cur.saturating_add(shared_kb));
                }
                let mut best_cls = 1usize;
                let mut best_pct = 0.0f32;
                for cls in 1..7 {
                    if first_for_card {
                        card_engines[ci][cls] = (card_engines[ci][cls] + busy[cls]).min(100.0);
                    }
                    if busy[cls] > best_pct {
                        best_pct = busy[cls];
                        best_cls = cls;
                    }
                }
                let eng_label = match best_cls {
                    2 => if cards[ci].video_unsplit { "Video Enhance" } else { "Video Encode" },
                    3 => if cards[ci].video_unsplit { "Video" } else { "Video Decode" },
                    4 => "Compute",
                    5 => "Copy",
                    6 => "Video Enhance",
                    _ => "3D",
                };
                let entry = cards[ci].procs.entry(pid).or_default();
                entry.vram_kb = entry.vram_kb.saturating_add(vram_kb);
                entry.shared_kb = entry.shared_kb.saturating_add(shared_kb);
                if (best_pct.round() as u32) >= entry.sm_pct {
                    entry.sm_pct = best_pct.round() as u32;
                    entry.engine = format!("GPU {ci} - {eng_label}");
                }
            }
        }

        let cur_gen = self.fd_gen;
        self.fd_prev.retain(|_, v| v.gen == cur_gen);

        for (ci, c) in cards.iter_mut().enumerate() {
            if is_nvidia_driver(&c.driver) || c.asleep {
                continue;
            }
            if card_engines_seen[ci] {
                if (c.has & GPU_HAS_ENGINES) == 0 {
                    c.util_3d = (card_engines[ci][1] + card_engines[ci][4]).min(100.0);
                    c.has |= GPU_HAS_ENGINES;
                }
                c.util_copy = card_engines[ci][5];
                if c.video_unsplit {
                    c.util_dec = card_engines[ci][3];
                    c.util_enc = card_engines[ci][6];
                } else {
                    c.util_enc = card_engines[ci][2];
                    c.util_dec = (card_engines[ci][3] + card_engines[ci][6]).min(100.0);
                }
            }
            if let Some(sh_kb) = card_shared_kb[ci] {
                if c.shared_used_kb == 0 {
                    c.shared_used_kb = sh_kb;
                    c.has |= GPU_HAS_SHARED;
                }
            }
        }
    }
}

/// Merge DRM cards with NVML devices by PCI slot, assigning `GPU 0`, `GPU 1`, ... cleanly!
pub fn merge_gpus(drm_cards: Vec<GpuSample>, nvml_devs: Vec<GpuSample>) -> Vec<GpuSample> {
    let mut used = vec![false; nvml_devs.len()];
    let nv_drm_count = drm_cards.iter().filter(|c| is_nvidia_driver(&c.driver)).count();
    let mut out = Vec::with_capacity(drm_cards.len().max(nvml_devs.len()));

    for c in drm_cards {
        if !is_nvidia_driver(&c.driver) {
            out.push(c);
            continue;
        }
        if c.asleep {
            out.push(c);
            continue;
        }
        let mut matched = nvml_devs
            .iter()
            .enumerate()
            .position(|(i, n)| !used[i] && !c.slot.is_empty() && n.slot == c.slot);
        if matched.is_none() && nv_drm_count == 1 && nvml_devs.len() == 1 && !used[0] {
            matched = Some(0);
        }
        if let Some(k) = matched {
            used[k] = true;
            let mut g = nvml_devs[k].clone();
            if g.slot.is_empty() {
                g.slot = c.slot;
            }
            g.boot_vga = c.boot_vga;
            if (c.has & GPU_HAS_PCIE) != 0 {
                g.pcie_gen = c.pcie_gen;
                g.pcie_width = c.pcie_width;
                g.has |= GPU_HAS_PCIE;
            }
            out.push(g);
        } else {
            out.push(c);
        }
    }

    // Any NVML devices without a matching DRM card (e.g. nvidia-drm modeset=0)
    for (i, n) in nvml_devs.into_iter().enumerate() {
        if !used[i] {
            out.push(n);
        }
    }

    for (i, g) in out.iter_mut().enumerate() {
        g.index = i;
        g.id = if i == 0 { "gpu".into() } else { format!("gpu:{i}") };
        for p in g.procs.values_mut() {
            if !p.engine.is_empty() {
                let suf = strip_gpu_prefix(&p.engine).to_string();
                p.engine = format!("GPU {i} - {suf}");
            }
        }
    }
    out
}

#[cfg(test)]
mod nvml_tests {
    #[test]
    fn test_drm_scan_reads_pcie_link_of_nvidia_rs_card() {
        let root = std::env::temp_dir().join(format!("nfua-tm-pcie-{}", std::process::id()));
        let dev = root.join("sys/class/drm/card0/device");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(dev.join("vendor"), "0x10de\n").unwrap();
        std::fs::write(dev.join("uevent"), "DRIVER=nvidia_rs\nPCI_SLOT_NAME=0000:2b:00.0\n").unwrap();
        std::fs::write(dev.join("boot_vga"), "1\n").unwrap();
        std::fs::write(dev.join("current_link_speed"), "16.0 GT/s PCIe\n").unwrap();
        std::fs::write(dev.join("current_link_width"), "16\n").unwrap();
        let cards = super::DrmScanner::with_sysroot(root.clone()).sample_drm_cards(1.0, false, 1 << 20);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(cards.len(), 1);
        assert_eq!((cards[0].pcie_gen, cards[0].pcie_width), (4, 16));
        assert_ne!(cards[0].has & super::GPU_HAS_PCIE, 0);
    }

    use super::*;

    #[test]
    fn test_query_nvml_vec_retries_on_insufficient_size() {
        let mut calls = 0usize;
        let out: Vec<u32> = query_nvml_vec(2, 256, |buf, n| {
            calls += 1;
            if buf.len() < 10 {
                *n = 10;
                return NVML_ERROR_INSUFFICIENT_SIZE;
            }
            for (i, slot) in buf.iter_mut().take(10).enumerate() {
                *slot = (i as u32) + 100;
            }
            *n = 10;
            NVML_SUCCESS
        });
        assert_eq!(calls, 2);
        assert_eq!(out.len(), 10);
        assert_eq!(out[0], 100);
        assert_eq!(out[9], 109);
    }

    #[test]
    fn test_nvml_compute_procs_and_nvenc_engine_overwrite_and_merge_reprefix() {
        let mut procs = HashMap::new();
        let gfx = vec![NvmlProcInfo {
            pid: 100,
            used_gpu_memory: 512 * 1024 * 1024,
            ..Default::default()
        }];
        let compute = vec![NvmlProcInfo {
            pid: 200,
            used_gpu_memory: 2048 * 1024 * 1024,
            ..Default::default()
        }];
        let utils = vec![
            NvmlProcUtil {
                pid: 100,
                time_stamp: 1000,
                sm_util: 3,
                enc_util: 42,
                dec_util: 0,
                mem_util: 10,
            },
            // Subsequent idle sample in same batch must NOT clobber active Video Encode
            NvmlProcUtil {
                pid: 100,
                time_stamp: 2000,
                sm_util: 0,
                enc_util: 0,
                dec_util: 0,
                mem_util: 0,
            },
            NvmlProcUtil {
                pid: 200,
                time_stamp: 2000,
                sm_util: 77,
                enc_util: 0,
                dec_util: 0,
                mem_util: 40,
            },
            NvmlProcUtil {
                pid: 300,
                time_stamp: 2500,
                sm_util: 1,
                enc_util: 0,
                dec_util: 25,
                mem_util: 5,
            },
        ];
        let mut last_ts = 0;
        apply_nvml_proc_samples(0, &mut procs, &gfx, &compute, &utils, &mut last_ts);
        assert_eq!(last_ts, 2500);
        assert_eq!(procs[&100].sm_pct, 42);
        assert_eq!(procs[&100].engine, "GPU 0 - Video Encode");
        assert_eq!(procs[&200].sm_pct, 77);
        assert_eq!(procs[&200].vram_kb, 2048 * 1024);
        assert_eq!(procs[&200].engine, "GPU 0 - Compute");
        assert_eq!(procs[&300].sm_pct, 25);
        assert_eq!(procs[&300].engine, "GPU 0 - Video Decode");

        // Hybrid laptop: Intel iGPU = GPU 0, NVIDIA dGPU = GPU 1 -> merge_gpus re-prefixes dGPU procs!
        let igpu = GpuSample {
            available: true,
            driver: "i915".into(),
            slot: "0000:00:02.0".into(),
            is_igpu: true,
            ..Default::default()
        };
        let nv_drm = GpuSample {
            available: true,
            driver: "nvidia".into(),
            slot: "0000:01:00.0".into(),
            ..Default::default()
        };
        let nv_nvml = GpuSample {
            available: true,
            driver: "595.0".into(),
            slot: "0000:01:00.0".into(),
            is_nvml: true,
            procs,
            ..Default::default()
        };
        let merged = merge_gpus(vec![igpu, nv_drm], vec![nv_nvml]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[1].index, 1);
        assert_eq!(merged[1].procs[&100].engine, "GPU 1 - Video Encode");

        // Rust GPU kernel driver (`nvidia_rs`) must merge with NVML by PCI slot into 1 GPU.
        let nv_rs_drm = GpuSample {
            available: true,
            driver: "nvidia_rs".into(),
            slot: "0000:2b:00.0".into(),
            boot_vga: true,
            ..Default::default()
        };
        let nv_rs_nvml = GpuSample {
            available: true,
            driver: "620.73.04".into(),
            slot: "0000:2b:00.0".into(),
            name: "NVIDIA GeForce RTX 4070 Ti".into(),
            is_nvml: true,
            ..Default::default()
        };
        let merged_rs = merge_gpus(vec![nv_rs_drm], vec![nv_rs_nvml]);
        assert_eq!(merged_rs.len(), 1);
        assert_eq!(merged_rs[0].index, 0);
        assert!(merged_rs[0].is_nvml);
        assert!(merged_rs[0].boot_vga);

        // The sysfs link wins over NVML, which reports width 0 under `nvidia_rs`.
        let link_drm = GpuSample {
            driver: "nvidia_rs".into(),
            slot: "0000:2b:00.0".into(),
            pcie_gen: 4,
            pcie_width: 16,
            has: GPU_HAS_PCIE,
            ..Default::default()
        };
        let link_nvml = GpuSample {
            slot: "0000:2b:00.0".into(),
            is_nvml: true,
            pcie_gen: 4,
            has: GPU_HAS_PCIE,
            ..Default::default()
        };
        let linked = merge_gpus(vec![link_drm], vec![link_nvml]);
        assert_eq!((linked[0].pcie_gen, linked[0].pcie_width), (4, 16));
        assert_eq!(merged[1].procs[&200].engine, "GPU 1 - Compute");
        assert_eq!(merged[1].procs[&300].engine, "GPU 1 - Video Decode");
    }
}
