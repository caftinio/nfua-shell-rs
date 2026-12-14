//! The System tab: OS build, timer resolution, DWM, CPU, GPU, cores, power plan, monitor.

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use crate::ffi::*;
use crate::names;

#[derive(Debug, Clone, Default)]
pub struct SysInfo {
    pub os: String,
    /// `10.0.26100`.
    pub kernel: String,
    /// `26100.2605`.
    pub build: String,
    /// `(current, finest, coarsest)` in 100 ns units.
    pub timer: Option<(u32, u32, u32)>,
    pub dwm: bool,
    pub cpu: String,
    pub gpu: String,
    pub cores: u32,
    pub power_plan: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

impl SysInfo {
    /// `3840×2160 · 144 Hz`.
    pub fn monitor(&self, hz_word: &str) -> String {
        if self.width == 0 {
            return String::new();
        }
        if self.refresh_hz > 1 {
            format!("{}×{} · {} {hz_word}", self.width, self.height, self.refresh_hz)
        } else {
            format!("{}×{}", self.width, self.height)
        }
    }

    /// `0.50 ms` of the current timer resolution.
    pub fn timer_ms(&self) -> Option<f64> {
        self.timer.map(|t| f64::from(t.0) / 10_000.0)
    }
}

/// The pointer acceleration Windows applies right now: Enhance Pointer Precision and the
/// pointer speed (two `SystemParametersInfoW` reads, no registry, no subprocess).
pub fn mouse_accel() -> nfua_probe_core::accel::MouseAccelState {
    let mut params = [0i32; 3];
    let mut speed: u32 = 0;
    // SAFETY: SPI_GETMOUSE fills three i32, SPI_GETMOUSESPEED one u32.
    let (ok_mouse, ok_speed) = unsafe {
        (
            SystemParametersInfoW(SPI_GETMOUSE, 0, params.as_mut_ptr().cast(), 0) != 0,
            SystemParametersInfoW(SPI_GETMOUSESPEED, 0, (&mut speed as *mut u32).cast(), 0) != 0,
        )
    };
    if !ok_mouse || !ok_speed {
        return nfua_probe_core::accel::MouseAccelState::unknown();
    }
    nfua_probe_core::accel::MouseAccelState::from_windows(params[2] != 0, speed)
}

/// A `REG_SZ` under `HKEY_LOCAL_MACHINE`.
pub fn reg_sz(sub: &str, value: &str) -> Option<String> {
    let (sub, value) = (wide(sub), wide(value));
    let mut len: u32 = 0;
    // SAFETY: size query, then a read into a buffer of that size.
    unsafe {
        if RegGetValueW(HKEY_LOCAL_MACHINE, sub.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, null_mut(), null_mut(), &mut len) != 0 || len == 0 {
            return None;
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2) + 1];
        let mut len2 = (buf.len() * 2) as u32;
        if RegGetValueW(HKEY_LOCAL_MACHINE, sub.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, null_mut(), buf.as_mut_ptr().cast(), &mut len2) != 0 {
            return None;
        }
        Some(from_wide(&buf).trim().to_string()).filter(|s| !s.is_empty())
    }
}

fn reg_dword(sub: &str, value: &str) -> Option<u32> {
    let (sub, value) = (wide(sub), wide(value));
    let mut v: u32 = 0;
    let mut len: u32 = 4;
    // SAFETY: a 4-byte read.
    let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, sub.as_ptr(), value.as_ptr(), 0x10, null_mut(), (&mut v as *mut u32).cast(), &mut len) };
    (r == 0).then_some(v)
}

/// The first hardware adapter's name, falling back to a software adapter / `"Basic Display Adapter"`.
pub fn gpu_name() -> Option<String> {
    // SAFETY: COM calls on interfaces this function owns and releases.
    unsafe {
        let mut f: *mut c_void = null_mut();
        if CreateDXGIFactory1(&IID_IDXGIFACTORY1, &mut f) < 0 || f.is_null() {
            return Some("Basic Display Adapter".into());
        }
        let enum1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT = std::mem::transmute(vfn(f, slot::ENUM_ADAPTERS1));
        let mut found = None;
        let mut soft_fallback = None;
        for i in 0..16 {
            let mut a: *mut c_void = null_mut();
            if enum1(f, i, &mut a) < 0 || a.is_null() {
                break;
            }
            let desc1: unsafe extern "system" fn(*mut c_void, *mut DXGI_ADAPTER_DESC1) -> HRESULT = std::mem::transmute(vfn(a, slot::GET_DESC1));
            let mut d: DXGI_ADAPTER_DESC1 = std::mem::zeroed();
            let ok = desc1(a, &mut d) >= 0;
            release(a);
            if ok {
                let name = from_wide(&d.Description).trim().to_string();
                if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE == 0 && d.VendorId != 0x1414 && !name.is_empty() {
                    found = Some(name);
                    break;
                } else if soft_fallback.is_none() && !name.is_empty() {
                    soft_fallback = Some(name);
                }
            }
        }
        release(f);
        Some(names::ascii_or_fallback(found.or(soft_fallback).as_deref().unwrap_or(""), "Basic Display Adapter"))
    }
}

fn power_plan() -> Option<String> {
    // SAFETY: the scheme GUID is freed with LocalFree; the name buffer is sized by a first call.
    unsafe {
        let mut g: *mut GUID = null_mut();
        if PowerGetActiveScheme(0, &mut g) != 0 || g.is_null() {
            return None;
        }
        let mut len: u32 = 0;
        let mut name = None;
        if PowerReadFriendlyName(0, g, null(), null(), null_mut(), &mut len) == 0 && len > 0 {
            let mut buf = vec![0u16; (len as usize).div_ceil(2) + 1];
            let mut l2 = (buf.len() * 2) as u32;
            if PowerReadFriendlyName(0, g, null(), null(), buf.as_mut_ptr().cast(), &mut l2) == 0 {
                name = Some(from_wide(&buf));
            }
        }
        LocalFree(g.cast());
        name.filter(|n| !n.is_empty())
    }
}

/// `(width, height, Hz)` of the monitor `hwnd` sits on (falling back to the primary display).
pub fn display_mode(hwnd: HWND) -> (u32, u32, u32) {
    let mut dm = DEVMODEW::new();
    // SAFETY: `MONITORINFOEXW` starts with `MONITORINFO` and has `cbSize` set; `DEVMODEW` has
    // the SDK's size, alignment, and `dmSize` set.
    unsafe {
        if !hwnd.is_null() {
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if !mon.is_null() {
                let mut mi = MONITORINFOEXW::default();
                if GetMonitorInfoW(mon, (&mut mi as *mut MONITORINFOEXW).cast()) != 0
                    && mi.szDevice[0] != 0
                    && EnumDisplaySettingsW(mi.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, (&mut dm as *mut DEVMODEW).cast()) != 0
                {
                    return (dm.u32_at(172), dm.u32_at(176), dm.u32_at(184));
                }
            }
        }
        if EnumDisplaySettingsW(null(), ENUM_CURRENT_SETTINGS, (&mut dm as *mut DEVMODEW).cast()) == 0 {
            return (0, 0, 0);
        }
    }
    // dmPelsWidth, dmPelsHeight, dmDisplayFrequency.
    (dm.u32_at(172), dm.u32_at(176), dm.u32_at(184))
}

pub fn dwm_composited() -> bool {
    let mut on: BOOL = 0;
    // SAFETY: out-pointer.
    unsafe { DwmIsCompositionEnabled(&mut on) >= 0 && on != 0 }
}

pub fn timer_resolution() -> Option<(u32, u32, u32)> {
    let (mut max, mut min, mut cur) = (0u32, 0u32, 0u32);
    // SAFETY: three out-pointers.
    let st = unsafe { NtQueryTimerResolution(&mut max, &mut min, &mut cur) };
    (st >= 0 && cur > 0).then_some((cur, min, max))
}

pub fn collect(hwnd: HWND) -> SysInfo {
    let mut v: RTL_OSVERSIONINFOW = unsafe { std::mem::zeroed() };
    v.dwOSVersionInfoSize = std::mem::size_of::<RTL_OSVERSIONINFOW>() as u32;
    // SAFETY: a sized out-structure.
    unsafe { RtlGetVersion(&mut v) };
    let nt = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";
    let product = reg_sz(nt, "ProductName").unwrap_or_default();
    let display = reg_sz(nt, "DisplayVersion").or_else(|| reg_sz(nt, "ReleaseId")).unwrap_or_default();
    let ubr = reg_dword(nt, "UBR");
    let mut si: SYSTEM_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: out-structure.
    unsafe { GetSystemInfo(&mut si) };
    // SAFETY: ALL_PROCESSOR_GROUPS.
    let cores = unsafe { GetActiveProcessorCount(0xffff) }.max(si.dwNumberOfProcessors);
    let (width, height, refresh_hz) = display_mode(hwnd);
    SysInfo {
        os: names::os_label(&product, &display, v.dwBuildNumber),
        kernel: format!("{}.{}.{}", v.dwMajorVersion, v.dwMinorVersion, v.dwBuildNumber),
        build: match ubr {
            Some(u) => format!("{}.{u}", v.dwBuildNumber),
            None => v.dwBuildNumber.to_string(),
        },
        timer: timer_resolution(),
        dwm: dwm_composited(),
        cpu: reg_sz("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "ProcessorNameString").unwrap_or_default(),
        gpu: gpu_name().unwrap_or_else(|| "Basic Display Adapter".into()),
        cores,
        power_plan: power_plan().unwrap_or_default(),
        width,
        height,
        refresh_hz,
    }
}

/// `SPI_GETWHEELSCROLLLINES`: lines (or a page) one wheel notch scrolls.
pub fn wheel_distance() -> nfua_probe_core::wheel::WheelDistance {
    const SPI_GETWHEELSCROLLLINES: u32 = 0x0068;
    let mut lines: u32 = nfua_probe_core::wheel::DEFAULT_LINES;
    // SAFETY: a u32 out-parameter, as the action documents.
    let ok = unsafe { SystemParametersInfoW(SPI_GETWHEELSCROLLLINES, 0, (&mut lines as *mut u32).cast(), 0) } != 0;
    if ok {
        nfua_probe_core::wheel::WheelDistance::from_windows(lines)
    } else {
        nfua_probe_core::wheel::WheelDistance::default()
    }
}
