//! Raw input: the mice, their names, and reading one wakeup's packets.

use std::ffi::c_void;
use std::ptr::null_mut;

use crate::ffi::*;
use crate::names;
use crate::raw::{self, Packet};

#[derive(Debug, Clone)]
pub struct Mouse {
    pub handle: usize,
    pub name: String,
}

/// Every raw-input mouse with a readable name.
pub fn list_mice() -> Vec<Mouse> {
    let size = std::mem::size_of::<RAWINPUTDEVICELIST>() as u32;
    let mut n: u32 = 0;
    // SAFETY: count query, then a list of that many entries.
    unsafe {
        if GetRawInputDeviceList(null_mut(), &mut n, size) == u32::MAX || n == 0 {
            return Vec::new();
        }
        let mut list = vec![RAWINPUTDEVICELIST { hDevice: null_mut(), dwType: 0 }; n as usize + 4];
        let mut cap = list.len() as u32;
        let got = GetRawInputDeviceList(list.as_mut_ptr(), &mut cap, size);
        if got == u32::MAX {
            return Vec::new();
        }
        list.truncate(got as usize);
        list.iter().filter(|d| d.dwType == RIM_TYPEMOUSE).map(|d| Mouse { handle: d.hDevice as usize, name: device_name(d.hDevice) }).collect()
    }
}

fn device_path(h: HANDLE) -> Option<String> {
    let mut chars: u32 = 0;
    // SAFETY: size query in characters, then a read into a buffer of that size.
    unsafe {
        GetRawInputDeviceInfoW(h, RIDI_DEVICENAME, null_mut(), &mut chars);
        if chars == 0 {
            return None;
        }
        let mut buf = vec![0u16; chars as usize + 1];
        let mut cap = buf.len() as u32;
        if GetRawInputDeviceInfoW(h, RIDI_DEVICENAME, buf.as_mut_ptr().cast(), &mut cap) == u32::MAX {
            return None;
        }
        Some(from_wide(&buf))
    }
}

fn hid_strings(path: &str) -> Option<String> {
    let p = wide(path);
    // SAFETY: a zero-access open (allowed for mice) and two bounded string reads.
    unsafe {
        let h = CreateFileW(p.as_ptr(), GENERIC_NONE, FILE_SHARE_READ_WRITE, null_mut(), OPEN_EXISTING, 0, null_mut());
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            return None;
        }
        let mut prod = [0u16; 128];
        let mut manu = [0u16; 128];
        let p_ok = HidD_GetProductString(h, prod.as_mut_ptr().cast::<c_void>(), 254) != 0;
        let m_ok = HidD_GetManufacturerString(h, manu.as_mut_ptr().cast::<c_void>(), 254) != 0;
        CloseHandle(h);
        let manu = if m_ok { from_wide(&manu) } else { String::new() };
        let prod = if p_ok { from_wide(&prod) } else { String::new() };
        let name = names::join_names(&manu, &prod);
        Some(name).filter(|n| !n.is_empty())
    }
}

fn device_name(h: HANDLE) -> String {
    let Some(path) = device_path(h) else { return "Mouse".into() };
    if path.to_ascii_uppercase().contains("RDP_MOU") {
        return "Remote desktop mouse".into();
    }
    if let Some(n) = hid_strings(&path) {
        return n;
    }
    if let Some(key) = names::enum_key(&path) {
        let sub = format!("SYSTEM\\CurrentControlSet\\Enum\\{key}");
        if let Some(n) = crate::sysinfo::reg_sz(&sub, "FriendlyName").or_else(|| crate::sysinfo::reg_sz(&sub, "DeviceDesc")) {
            let cleaned = names::clean_desc(&n);
            if !cleaned.is_empty() {
                return cleaned;
            }
        }
    }
    "Mouse".into()
}

/// Raw input for mice to `hwnd` (the input thread's message-only window), also while the probe
/// is in the background, with device arrival / removal notices. `Err` carries `GetLastError`.
pub fn register(hwnd: HWND) -> Result<(), u32> {
    let dev = RAWINPUTDEVICE { usUsagePage: 1, usUsage: 2, dwFlags: RIDEV_INPUTSINK | RIDEV_DEVNOTIFY, hwndTarget: hwnd };
    // SAFETY: one valid device entry.
    if unsafe { RegisterRawInputDevices(&dev, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) } != 0 {
        Ok(())
    } else {
        // SAFETY: no arguments.
        Err(unsafe { GetLastError() })
    }
}

/// Raw input for keyboards to the probe window, only while it is in the foreground (no
/// `RIDEV_INPUTSINK`): keys typed into other windows never reach the probe. `RIDEV_DEVNOTIFY`
/// reports an unplugged keyboard (`WM_INPUT_DEVICE_CHANGE`) so its numbers can start over.
pub fn register_keyboard(hwnd: HWND) -> Result<(), u32> {
    let dev = RAWINPUTDEVICE { usUsagePage: 1, usUsage: 6, dwFlags: RIDEV_DEVNOTIFY, hwndTarget: hwnd };
    // SAFETY: one valid device entry.
    if unsafe { RegisterRawInputDevices(&dev, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) } != 0 {
        Ok(())
    } else {
        // SAFETY: no arguments.
        Err(unsafe { GetLastError() })
    }
}

/// The key of one `WM_INPUT` on the probe window (keyboard records only).
pub fn read_key(lparam: LPARAM) -> Option<raw::Key> {
    let hdr = std::mem::size_of::<RAWINPUTHEADER>() as u32;
    let mut buf = [0u64; 8];
    let mut cap = (buf.len() * 8) as u32;
    // SAFETY: GetRawInputData writes at most `cap` bytes into `buf`; the bytes are decoded with
    // every length checked.
    let got = unsafe { GetRawInputData(lparam as HANDLE, RID_INPUT, buf.as_mut_ptr().cast(), &mut cap, hdr) };
    if got == u32::MAX || got as usize > buf.len() * 8 {
        return None;
    }
    // SAFETY: `got` bytes of `buf` were written.
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), got as usize) };
    raw::keyboard_record(bytes)
}

/// The largest buffer the reader grows to (bytes).
const MAX_BUF: usize = 1 << 20;

/// What one wakeup read.
#[derive(Debug, Default)]
pub struct Read {
    pub packets: Vec<Packet>,
    /// A read failed or returned records that do not fit: packets were lost to the probe.
    pub broken: bool,
}

/// The packet of this `WM_INPUT`, then every packet still queued (one wakeup's worth). `buf` is
/// the reader's 8-byte aligned buffer; it grows when Windows says it is too small.
pub fn read_wakeup(lparam: LPARAM, buf: &mut Vec<u64>) -> Read {
    let hdr = std::mem::size_of::<RAWINPUTHEADER>() as u32;
    let mut out = Read::default();
    if buf.len() < 512 {
        buf.resize(512, 0);
    }
    // SAFETY: GetRawInputData / GetRawInputBuffer write at most `cap` bytes into `buf`, whose
    // length in bytes is `cap`; the bytes are then decoded by `raw` with every length checked.
    unsafe {
        let mut size: u32 = 0;
        if GetRawInputData(lparam as HANDLE, RID_INPUT, null_mut(), &mut size, hdr) == u32::MAX {
            out.broken = true;
        } else if size > 0 {
            if (size as usize) > MAX_BUF {
                out.broken = true;
            } else {
                if buf.len() * 8 < size as usize {
                    buf.resize((size as usize).div_ceil(8), 0);
                }
                let mut cap = (buf.len() * 8) as u32;
                let got = GetRawInputData(lparam as HANDLE, RID_INPUT, buf.as_mut_ptr().cast(), &mut cap, hdr);
                if got == u32::MAX || got as usize > buf.len() * 8 {
                    out.broken = true;
                } else {
                    let bytes = std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), got as usize);
                    match raw::record(bytes) {
                        Ok((p, _)) => out.packets.extend(p),
                        Err(()) => out.broken = true,
                    }
                }
            }
        }
        loop {
            let mut cap = (buf.len() * 8) as u32;
            let n = GetRawInputBuffer(buf.as_mut_ptr().cast(), &mut cap, hdr);
            if n == u32::MAX {
                if GetLastError() == ERROR_INSUFFICIENT_BUFFER && buf.len() * 8 < MAX_BUF {
                    // A record larger than the buffer is waiting: grow and read it.
                    let want = (buf.len() * 16).max(cap as usize).min(MAX_BUF);
                    buf.resize(want.div_ceil(8), 0);
                    continue;
                }
                out.broken = true;
                break;
            }
            if n == 0 {
                break;
            }
            let bytes = std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len() * 8);
            match raw::buffered(bytes, n) {
                Ok(p) => out.packets.extend(p),
                Err(p) => {
                    out.packets.extend(p);
                    out.broken = true;
                    break;
                }
            }
        }
    }
    out
}

/// `QueryPerformanceCounter` in ns.
pub fn qpc_ns() -> u64 {
    static FREQ: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let f = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: out-pointer.
        unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1)
    });
    let mut c = 0i64;
    // SAFETY: out-pointer.
    unsafe { QueryPerformanceCounter(&mut c) };
    qpc_to_ns(c, f)
}

pub fn qpc_to_ns(ticks: i64, freq: i64) -> u64 {
    (i128::from(ticks.max(0)) * 1_000_000_000 / i128::from(freq.max(1))) as u64
}

pub fn qpc_freq() -> i64 {
    let mut f = 0i64;
    // SAFETY: out-pointer.
    unsafe { QueryPerformanceFrequency(&mut f) };
    f.max(1)
}
