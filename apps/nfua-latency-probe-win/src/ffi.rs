//! Hand-written Win32 / DXGI / WinHTTP declarations: only what the probe calls, linked against
//! the system DLLs (`user32`, `gdi32`, `kernel32`, `advapi32`, `shell32`, `ole32`, `dwmapi`,
//! `dxgi`, `d3d11`, `winhttp`, `powrprof`, `hid`, `ntdll`).

#![allow(non_snake_case, non_camel_case_types, clippy::upper_case_acronyms, dead_code)]

use std::ffi::c_void;

pub type HWND = *mut c_void;
pub type HDC = *mut c_void;
pub type HANDLE = *mut c_void;
pub type HINSTANCE = *mut c_void;
pub type HGDIOBJ = *mut c_void;
pub type HFONT = *mut c_void;
pub type HBITMAP = *mut c_void;
pub type HKEY = isize;
pub type HRESULT = i32;
pub type BOOL = i32;
pub type WPARAM = usize;
pub type LPARAM = isize;
pub type LRESULT = isize;
pub type WNDPROC = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct RECT {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct POINT {
    pub x: i32,
    pub y: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct SIZE {
    pub cx: i32,
    pub cy: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct GUID {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl GUID {
    pub const fn new(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Self {
        Self { data1: d1, data2: d2, data3: d3, data4: d4 }
    }
}

#[repr(C)]
pub struct WNDCLASSEXW {
    pub cbSize: u32,
    pub style: u32,
    pub lpfnWndProc: Option<WNDPROC>,
    pub cbClsExtra: i32,
    pub cbWndExtra: i32,
    pub hInstance: HINSTANCE,
    pub hIcon: HANDLE,
    pub hCursor: HANDLE,
    pub hbrBackground: HANDLE,
    pub lpszMenuName: *const u16,
    pub lpszClassName: *const u16,
    pub hIconSm: HANDLE,
}

#[repr(C)]
pub struct MSG {
    pub hwnd: HWND,
    pub message: u32,
    pub wParam: WPARAM,
    pub lParam: LPARAM,
    pub time: u32,
    pub pt: POINT,
    pub lPrivate: u32,
}

#[repr(C)]
pub struct PAINTSTRUCT {
    pub hdc: HDC,
    pub fErase: BOOL,
    pub rcPaint: RECT,
    pub fRestore: BOOL,
    pub fIncUpdate: BOOL,
    pub rgbReserved: [u8; 32],
}

#[repr(C)]
pub struct MINMAXINFO {
    pub ptReserved: POINT,
    pub ptMaxSize: POINT,
    pub ptMaxPosition: POINT,
    pub ptMinTrackSize: POINT,
    pub ptMaxTrackSize: POINT,
}

#[repr(C)]
pub struct BITMAPINFOHEADER {
    pub biSize: u32,
    pub biWidth: i32,
    pub biHeight: i32,
    pub biPlanes: u16,
    pub biBitCount: u16,
    pub biCompression: u32,
    pub biSizeImage: u32,
    pub biXPelsPerMeter: i32,
    pub biYPelsPerMeter: i32,
    pub biClrUsed: u32,
    pub biClrImportant: u32,
}

#[repr(C)]
pub struct BITMAPINFO {
    pub bmiHeader: BITMAPINFOHEADER,
    pub bmiColors: [u32; 1],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RAWINPUTDEVICE {
    pub usUsagePage: u16,
    pub usUsage: u16,
    pub dwFlags: u32,
    pub hwndTarget: HWND,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RAWINPUTDEVICELIST {
    pub hDevice: HANDLE,
    pub dwType: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RAWINPUTHEADER {
    pub dwType: u32,
    pub dwSize: u32,
    pub hDevice: HANDLE,
    pub wParam: WPARAM,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RAWMOUSE {
    pub usFlags: u16,
    /// Alignment of the `ulButtons` union.
    pub _pad: u16,
    pub usButtonFlags: u16,
    pub usButtonData: u16,
    pub ulRawButtons: u32,
    pub lLastX: i32,
    pub lLastY: i32,
    pub ulExtraInformation: u32,
}


#[repr(C)]
pub struct RTL_OSVERSIONINFOW {
    pub dwOSVersionInfoSize: u32,
    pub dwMajorVersion: u32,
    pub dwMinorVersion: u32,
    pub dwBuildNumber: u32,
    pub dwPlatformId: u32,
    pub szCSDVersion: [u16; 128],
}

#[repr(C)]
pub struct SYSTEM_INFO {
    pub wProcessorArchitecture: u16,
    pub wReserved: u16,
    pub dwPageSize: u32,
    pub lpMinimumApplicationAddress: *mut c_void,
    pub lpMaximumApplicationAddress: *mut c_void,
    pub dwActiveProcessorMask: usize,
    pub dwNumberOfProcessors: u32,
    pub dwProcessorType: u32,
    pub dwAllocationGranularity: u32,
    pub wProcessorLevel: u16,
    pub wProcessorRevision: u16,
}

pub const CS_HREDRAW: u32 = 2;
pub const CS_VREDRAW: u32 = 1;
pub const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
pub const WS_POPUP: u32 = 0x8000_0000;
pub const WS_VISIBLE: u32 = 0x1000_0000;
pub const WS_EX_TOPMOST: u32 = 8;
pub const CW_USEDEFAULT: i32 = i32::MIN;
pub const SW_SHOW: i32 = 5;
/// Parent of a message-only window.
pub const HWND_MESSAGE: HWND = -3isize as HWND;
pub const IMAGE_ICON: u32 = 1;
pub const LR_DEFAULTCOLOR: u32 = 0;
pub const LR_SHARED: u32 = 0x8000;
pub const ICON_SMALL: usize = 0;
pub const ICON_BIG: usize = 1;
pub const WM_SETICON: u32 = 0x0080;
/// `IDI_APPICON` of `res/nfua-probe.rc`.
pub const IDI_APPICON: usize = 1;
pub const SM_CXSCREEN: i32 = 0;
pub const SM_CYSCREEN: i32 = 1;
pub const SM_CXICON: i32 = 11;
pub const SM_CYICON: i32 = 12;
pub const SM_CXSMICON: i32 = 49;
pub const SM_CYSMICON: i32 = 50;
pub const LOGPIXELSX: i32 = 88;
pub const MB_OK: u32 = 0;
pub const MB_ICONERROR: u32 = 0x10;
pub const THREAD_PRIORITY_HIGHEST: i32 = 2;
pub const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
pub const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
/// `DWMWA_USE_IMMERSIVE_DARK_MODE` (Windows 10 20H1 and later) and its earlier number (1809 to
/// 1909).
pub const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
pub const DWMWA_USE_IMMERSIVE_DARK_MODE_OLD: u32 = 19;
pub const OBJ_FONT: u32 = 6;
pub const SW_SHOWNORMAL: i32 = 1;
pub const IDC_ARROW: usize = 32512;
pub const IDI_APPLICATION: usize = 32512;

pub const WM_CREATE: u32 = 0x0001;
pub const WM_DESTROY: u32 = 0x0002;
pub const WM_SIZE: u32 = 0x0005;
pub const WM_PAINT: u32 = 0x000F;
pub const WM_CLOSE: u32 = 0x0010;
pub const WM_NCCREATE: u32 = 0x0081;
pub const WM_QUIT: u32 = 0x0012;
pub const WM_ERASEBKGND: u32 = 0x0014;
pub const WM_SETTINGCHANGE: u32 = 0x001A;
pub const WM_ACTIVATEAPP: u32 = 0x001C;
pub const WM_GETMINMAXINFO: u32 = 0x0024;
pub const WM_INPUT_DEVICE_CHANGE: u32 = 0x00FE;
/// `wParam` of `WM_INPUT_DEVICE_CHANGE`: a device arrived / was removed.
pub const GIDC_ARRIVAL: usize = 1;
pub const GIDC_REMOVAL: usize = 2;
pub const WM_INPUT: u32 = 0x00FF;
pub const WM_KILLFOCUS: u32 = 0x0008;
pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_SYSKEYDOWN: u32 = 0x0104;
pub const WM_SYSKEYUP: u32 = 0x0105;
pub const WM_TIMER: u32 = 0x0113;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
pub const WM_CAPTURECHANGED: u32 = 0x0215;
pub const WM_DPICHANGED: u32 = 0x02E0;
pub const WM_APP: u32 = 0x8000;

pub const VK_ESCAPE: usize = 0x1B;
pub const VK_SPACE: usize = 0x20;
pub const VK_PRIOR: usize = 0x21;
pub const VK_NEXT: usize = 0x22;
pub const VK_END: usize = 0x23;
pub const VK_HOME: usize = 0x24;
pub const VK_UP: usize = 0x26;
pub const VK_DOWN: usize = 0x28;
pub const VK_F4: usize = 0x73;

pub const PM_REMOVE: u32 = 1;
pub const SWP_NOZORDER: u32 = 4;
pub const SWP_NOACTIVATE: u32 = 0x10;

pub const RIDEV_INPUTSINK: u32 = 0x100;
pub const RIDEV_DEVNOTIFY: u32 = 0x2000;
pub const RID_INPUT: u32 = 0x1000_0003;
pub const RIDI_DEVICENAME: u32 = 0x2000_0007;
pub const RIM_TYPEMOUSE: u32 = 0;
pub const MOUSE_MOVE_ABSOLUTE: u16 = 1;

pub const BI_RGB: u32 = 0;
pub const DIB_RGB_COLORS: u32 = 0;
pub const SRCCOPY: u32 = 0x00CC_0020;
pub const TRANSPARENT: i32 = 1;
pub const TA_BASELINE: u32 = 24;
pub const ETO_CLIPPED: u32 = 4;
pub const FW_NORMAL: i32 = 400;
pub const FW_BOLD: i32 = 700;
pub const DEFAULT_CHARSET: u32 = 1;
pub const OUT_TT_PRECIS: u32 = 4;
pub const CLIP_DEFAULT_PRECIS: u32 = 0;
pub const NONANTIALIASED_QUALITY: u32 = 3;

pub const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;

pub const HKEY_LOCAL_MACHINE: HKEY = 0x8000_0002u32 as i32 as isize;
pub const RRF_RT_REG_SZ: u32 = 0x2;

pub const GMEM_MOVEABLE: u32 = 2;
pub const CF_UNICODETEXT: u32 = 13;

pub const GENERIC_NONE: u32 = 0;
pub const FILE_SHARE_READ_WRITE: u32 = 3;
pub const OPEN_EXISTING: u32 = 3;
pub const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;

pub const ENUM_CURRENT_SETTINGS: u32 = 0xFFFF_FFFF;
/// `SystemParametersInfoW`: threshold 1, threshold 2 and acceleration (Enhance Pointer
/// Precision) as three `i32`.
pub const SPI_GETMOUSE: u32 = 0x0003;
/// Pointer speed 1 … 20 as one `u32`.
pub const SPI_GETMOUSESPEED: u32 = 0x0070;
pub const MONITOR_DEFAULTTOPRIMARY: u32 = 1;
pub const MONITOR_DEFAULTTONEAREST: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MONITORINFO {
    pub cbSize: u32,
    pub rcMonitor: RECT,
    pub rcWork: RECT,
    pub dwFlags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MONITORINFOEXW {
    pub cbSize: u32,
    pub rcMonitor: RECT,
    pub rcWork: RECT,
    pub dwFlags: u32,
    pub szDevice: [u16; 32],
}

impl Default for MONITORINFOEXW {
    fn default() -> Self {
        Self {
            cbSize: std::mem::size_of::<Self>() as u32,
            rcMonitor: RECT::default(),
            rcWork: RECT::default(),
            dwFlags: 0,
            szDevice: [0; 32],
        }
    }
}

#[link(name = "user32")]
extern "system" {
    pub fn SetProcessDPIAware() -> BOOL;
    pub fn AdjustWindowRectEx(r: *mut RECT, style: u32, menu: BOOL, ex: u32) -> BOOL;
    pub fn LoadImageW(inst: HINSTANCE, name: usize, ty: u32, cx: i32, cy: i32, flags: u32) -> HANDLE;
    pub fn SendMessageW(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT;
    pub fn MessageBoxW(hwnd: HWND, text: *const u16, caption: *const u16, flags: u32) -> i32;
    pub fn RegisterClassExW(wc: *const WNDCLASSEXW) -> u16;
    pub fn CreateWindowExW(
        ex: u32,
        class: *const u16,
        name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: HWND,
        menu: HANDLE,
        inst: HINSTANCE,
        param: *mut c_void,
    ) -> HWND;
    pub fn DestroyWindow(hwnd: HWND) -> BOOL;
    pub fn ShowWindow(hwnd: HWND, cmd: i32) -> BOOL;
    pub fn UpdateWindow(hwnd: HWND) -> BOOL;
    pub fn DefWindowProcW(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT;
    pub fn GetMessageW(msg: *mut MSG, hwnd: HWND, min: u32, max: u32) -> BOOL;
    pub fn PeekMessageW(msg: *mut MSG, hwnd: HWND, min: u32, max: u32, remove: u32) -> BOOL;
    pub fn TranslateMessage(msg: *const MSG) -> BOOL;
    pub fn DispatchMessageW(msg: *const MSG) -> LRESULT;
    pub fn PostQuitMessage(code: i32);
    pub fn PostMessageW(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> BOOL;
    pub fn SendNotifyMessageW(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> BOOL;
    pub fn EnableWindow(hwnd: HWND, enable: BOOL) -> BOOL;
    pub fn IsWindow(hwnd: HWND) -> BOOL;
    pub fn LoadCursorW(inst: HINSTANCE, name: usize) -> HANDLE;
    pub fn LoadIconW(inst: HINSTANCE, name: usize) -> HANDLE;
    pub fn BeginPaint(hwnd: HWND, ps: *mut PAINTSTRUCT) -> HDC;
    pub fn EndPaint(hwnd: HWND, ps: *const PAINTSTRUCT) -> BOOL;
    pub fn InvalidateRect(hwnd: HWND, r: *const RECT, erase: BOOL) -> BOOL;
    pub fn GetClientRect(hwnd: HWND, r: *mut RECT) -> BOOL;
    pub fn IsIconic(hwnd: HWND) -> BOOL;
    pub fn SetWindowPos(hwnd: HWND, after: HWND, x: i32, y: i32, w: i32, h: i32, flags: u32) -> BOOL;
    pub fn SetTimer(hwnd: HWND, id: usize, ms: u32, f: *const c_void) -> usize;
    pub fn KillTimer(hwnd: HWND, id: usize) -> BOOL;
    pub fn SetCapture(hwnd: HWND) -> HWND;
    pub fn ReleaseCapture() -> BOOL;
    pub fn SetWindowTextW(hwnd: HWND, text: *const u16) -> BOOL;
    pub fn GetSystemMetrics(i: i32) -> i32;
    pub fn GetDC(hwnd: HWND) -> HDC;
    pub fn ReleaseDC(hwnd: HWND, dc: HDC) -> i32;
    pub fn RegisterRawInputDevices(devs: *const RAWINPUTDEVICE, n: u32, size: u32) -> BOOL;
    pub fn GetRawInputData(h: HANDLE, cmd: u32, data: *mut c_void, size: *mut u32, header: u32) -> u32;
    pub fn GetRawInputBuffer(data: *mut c_void, size: *mut u32, header: u32) -> u32;
    pub fn GetRawInputDeviceList(list: *mut RAWINPUTDEVICELIST, n: *mut u32, size: u32) -> u32;
    pub fn GetRawInputDeviceInfoW(h: HANDLE, cmd: u32, data: *mut c_void, size: *mut u32) -> u32;
    pub fn OpenClipboard(hwnd: HWND) -> BOOL;
    pub fn EmptyClipboard() -> BOOL;
    pub fn SetClipboardData(fmt: u32, h: HANDLE) -> HANDLE;
    pub fn CloseClipboard() -> BOOL;
    pub fn EnumDisplaySettingsW(device: *const u16, mode: u32, dm: *mut c_void) -> BOOL;
    pub fn MonitorFromWindow(hwnd: HWND, flags: u32) -> HANDLE;
    pub fn GetMonitorInfoW(monitor: HANDLE, info: *mut MONITORINFO) -> BOOL;
    pub fn ShowCursor(show: BOOL) -> i32;
    pub fn SetForegroundWindow(hwnd: HWND) -> BOOL;
    pub fn SystemParametersInfoW(action: u32, param: u32, pv: *mut c_void, ini: u32) -> BOOL;
}

#[link(name = "gdi32")]
extern "system" {
    pub fn CreateCompatibleDC(dc: HDC) -> HDC;
    pub fn DeleteDC(dc: HDC) -> BOOL;
    pub fn CreateDIBSection(dc: HDC, bmi: *const BITMAPINFO, usage: u32, bits: *mut *mut c_void, section: HANDLE, offset: u32) -> HBITMAP;
    pub fn SelectObject(dc: HDC, obj: HGDIOBJ) -> HGDIOBJ;
    pub fn DeleteObject(obj: HGDIOBJ) -> BOOL;
    pub fn BitBlt(dst: HDC, x: i32, y: i32, w: i32, h: i32, src: HDC, sx: i32, sy: i32, rop: u32) -> BOOL;
    pub fn GdiFlush() -> BOOL;
    pub fn CreateFontW(
        h: i32,
        w: i32,
        esc: i32,
        orient: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strike: u32,
        charset: u32,
        out_prec: u32,
        clip_prec: u32,
        quality: u32,
        pitch: u32,
        face: *const u16,
    ) -> HFONT;
    pub fn SetTextColor(dc: HDC, c: u32) -> u32;
    pub fn SetBkMode(dc: HDC, mode: i32) -> i32;
    pub fn SetTextAlign(dc: HDC, align: u32) -> u32;
    pub fn ExtTextOutW(dc: HDC, x: i32, y: i32, opts: u32, r: *const RECT, s: *const u16, n: u32, dx: *const i32) -> BOOL;
    pub fn GetTextExtentPoint32W(dc: HDC, s: *const u16, n: i32, size: *mut SIZE) -> BOOL;
    pub fn GetCurrentObject(dc: HDC, ty: u32) -> HGDIOBJ;
    pub fn GetDeviceCaps(dc: HDC, index: i32) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    pub fn GetModuleHandleW(name: *const u16) -> HINSTANCE;
    pub fn QueryPerformanceCounter(v: *mut i64) -> BOOL;
    pub fn QueryPerformanceFrequency(v: *mut i64) -> BOOL;
    pub fn GetUserDefaultUILanguage() -> u16;
    pub fn GetSystemInfo(si: *mut SYSTEM_INFO);
    pub fn GetActiveProcessorCount(group: u16) -> u32;
    pub fn GlobalAlloc(flags: u32, bytes: usize) -> HANDLE;
    pub fn GlobalLock(h: HANDLE) -> *mut c_void;
    pub fn GlobalUnlock(h: HANDLE) -> BOOL;
    pub fn GlobalFree(h: HANDLE) -> HANDLE;
    pub fn LocalFree(h: *mut c_void) -> *mut c_void;
    pub fn CreateFileW(name: *const u16, access: u32, share: u32, sa: *mut c_void, disp: u32, flags: u32, tmpl: HANDLE) -> HANDLE;
    pub fn CloseHandle(h: HANDLE) -> BOOL;
    pub fn Sleep(ms: u32);
    pub fn GetProcAddress(module: HINSTANCE, name: *const u8) -> *const c_void;
    pub fn GetCurrentThread() -> HANDLE;
    pub fn SetThreadPriority(thread: HANDLE, priority: i32) -> BOOL;
}

#[link(name = "advapi32")]
extern "system" {
    pub fn RegGetValueW(key: HKEY, sub: *const u16, value: *const u16, flags: u32, ty: *mut u32, data: *mut c_void, len: *mut u32) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    pub fn ShellExecuteW(hwnd: HWND, op: *const u16, file: *const u16, params: *const u16, dir: *const u16, show: i32) -> HINSTANCE;
    pub fn SHGetKnownFolderPath(id: *const GUID, flags: u32, token: HANDLE, path: *mut *mut u16) -> HRESULT;
}

pub const COINIT_APARTMENTTHREADED: u32 = 0x2;
pub const COINIT_DISABLE_OLE1DDE: u32 = 0x4;

#[link(name = "ole32")]
extern "system" {
    pub fn CoTaskMemFree(p: *mut c_void);
    pub fn CoInitializeEx(reserved: *mut c_void, flags: u32) -> HRESULT;
}

#[link(name = "dwmapi")]
extern "system" {
    pub fn DwmIsCompositionEnabled(on: *mut BOOL) -> HRESULT;
    pub fn DwmSetWindowAttribute(hwnd: HWND, attr: u32, value: *const c_void, size: u32) -> HRESULT;
}

#[link(name = "ntdll")]
extern "system" {
    pub fn RtlGetVersion(info: *mut RTL_OSVERSIONINFOW) -> i32;
    pub fn NtQueryTimerResolution(max: *mut u32, min: *mut u32, current: *mut u32) -> i32;
}

#[link(name = "powrprof")]
extern "system" {
    pub fn PowerGetActiveScheme(root: HKEY, guid: *mut *mut GUID) -> u32;
    pub fn PowerReadFriendlyName(root: HKEY, scheme: *const GUID, sub: *const GUID, setting: *const GUID, buf: *mut u8, len: *mut u32) -> u32;
}

#[link(name = "hid")]
extern "system" {
    pub fn HidD_GetProductString(h: HANDLE, buf: *mut c_void, len: u32) -> u8;
    pub fn HidD_GetManufacturerString(h: HANDLE, buf: *mut c_void, len: u32) -> u8;
}

pub const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
pub const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
pub const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
pub const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
pub const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
pub const WINHTTP_OPTION_SECURE_PROTOCOLS: u32 = 84;
pub const WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2: u32 = 0x800;
pub const WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3: u32 = 0x2000;
pub const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
pub const WINHTTP_OPTION_REDIRECT_POLICY_NEVER: u32 = 0;
pub const WINHTTP_OPTION_DISABLE_FEATURE: u32 = 63;
pub const WINHTTP_DISABLE_REDIRECTS: u32 = 0x2;

#[link(name = "winhttp")]
extern "system" {
    pub fn WinHttpOpen(agent: *const u16, access: u32, proxy: *const u16, bypass: *const u16, flags: u32) -> HANDLE;
    pub fn WinHttpSetTimeouts(h: HANDLE, resolve: i32, connect: i32, send: i32, receive: i32) -> BOOL;
    pub fn WinHttpSetOption(h: HANDLE, option: u32, buf: *const c_void, len: u32) -> BOOL;
    pub fn WinHttpConnect(h: HANDLE, host: *const u16, port: u16, reserved: u32) -> HANDLE;
    pub fn WinHttpOpenRequest(
        h: HANDLE,
        verb: *const u16,
        object: *const u16,
        version: *const u16,
        referrer: *const u16,
        accept: *const *const u16,
        flags: u32,
    ) -> HANDLE;
    pub fn WinHttpSendRequest(h: HANDLE, headers: *const u16, headers_len: u32, optional: *const c_void, optional_len: u32, total: u32, ctx: usize) -> BOOL;
    pub fn WinHttpReceiveResponse(h: HANDLE, reserved: *mut c_void) -> BOOL;
    pub fn WinHttpQueryHeaders(h: HANDLE, level: u32, name: *const u16, buf: *mut c_void, len: *mut u32, index: *mut u32) -> BOOL;
    pub fn WinHttpReadData(h: HANDLE, buf: *mut c_void, len: u32, read: *mut u32) -> BOOL;
    pub fn WinHttpCloseHandle(h: HANDLE) -> BOOL;
}

#[link(name = "kernel32")]
extern "system" {
    pub fn GetLastError() -> u32;
}

// ---------------------------------------------------------------------------
// DXGI / D3D11 (COM by vtable slot)
// ---------------------------------------------------------------------------

pub const DXGI_FORMAT_B8G8R8A8_UNORM: u32 = 87;
pub const DXGI_FORMAT_R8G8B8A8_UNORM: u32 = 28;
pub const DXGI_USAGE_RENDER_TARGET_OUTPUT: u32 = 0x20;
pub const DXGI_SWAP_EFFECT_DISCARD: u32 = 0;
pub const DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL: u32 = 3;
pub const DXGI_SWAP_EFFECT_FLIP_DISCARD: u32 = 4;
pub const DXGI_MWA_NO_ALT_ENTER: u32 = 0x2;
pub const DXGI_ADAPTER_FLAG_SOFTWARE: u32 = 2;
pub const DXGI_ERROR_WAS_STILL_DRAWING: HRESULT = 0x887A_000Au32 as i32;
pub const DXGI_ERROR_FRAME_STATISTICS_DISJOINT: HRESULT = 0x887A_000Bu32 as i32;
/// `Present` succeeded but the window is not visible (occluded, minimized, another desktop).
pub const DXGI_STATUS_OCCLUDED: HRESULT = 0x087A_0001;
pub const WM_DISPLAYCHANGE: u32 = 0x007E;
/// `wParam` of `WM_SIZE`: the window was minimized.
pub const SIZE_MINIMIZED: usize = 1;
pub const DXGI_ERROR_NOT_FOUND: HRESULT = 0x887A_0002u32 as i32;
pub const D3D_DRIVER_TYPE_HARDWARE: u32 = 1;
pub const D3D11_CREATE_DEVICE_BGRA_SUPPORT: u32 = 0x20;
pub const D3D11_SDK_VERSION: u32 = 7;
pub const D3D11_USAGE_DEFAULT: u32 = 0;
pub const D3D11_FEATURE_D3D11_OPTIONS: u32 = 5;

pub const IID_IDXGIFACTORY1: GUID = GUID::new(0x770a_ae78, 0xf26f, 0x4dba, [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87]);
pub const IID_IDXGIFACTORY2: GUID = GUID::new(0x50c8_3a1c, 0xe072, 0x4c48, [0x87, 0xb0, 0x36, 0x30, 0xfa, 0x36, 0xa6, 0xd0]);
pub const IID_IDXGIDEVICE: GUID = GUID::new(0x54ec_77fa, 0x1377, 0x44e6, [0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c]);
pub const IID_IDXGISWAPCHAINMEDIA: GUID = GUID::new(0xdd95_b90b, 0xf05f, 0x4f6a, [0xbd, 0x65, 0x25, 0xbf, 0xb2, 0x64, 0xbd, 0x84]);
pub const IID_ID3D11TEXTURE2D: GUID = GUID::new(0x6f15_aaf2, 0xd208, 0x4e89, [0x9a, 0xb4, 0x48, 0x95, 0x35, 0xd3, 0x4f, 0x9c]);
/// `d3d11_1.h:467`.
pub const IID_ID3D11DEVICECONTEXT1: GUID = GUID::new(0xbb2c_6faa, 0xb5fb, 0x4082, [0x8e, 0x6b, 0x38, 0x8b, 0x8c, 0xfa, 0x90, 0xe1]);
pub const FOLDERID_PICTURES: GUID = GUID::new(0x33e2_8130, 0x4e1e, 0x4676, [0x83, 0x5a, 0x98, 0x39, 0x5c, 0x3b, 0xc3, 0xbb]);
pub const FOLDERID_DESKTOP: GUID = GUID::new(0xb4bf_cc3a, 0xdb2c, 0x424c, [0xb0, 0x29, 0x7f, 0xe9, 0x9a, 0x87, 0xc6, 0x41]);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct D3D11_BOX {
    pub left: u32,
    pub top: u32,
    pub front: u32,
    pub right: u32,
    pub bottom: u32,
    pub back: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct D3D11_SUBRESOURCE_DATA {
    pub pSysMem: *const c_void,
    pub SysMemPitch: u32,
    pub SysMemSlicePitch: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct D3D11_TEXTURE2D_DESC {
    pub Width: u32,
    pub Height: u32,
    pub MipLevels: u32,
    pub ArraySize: u32,
    pub Format: u32,
    pub SampleDesc: DXGI_SAMPLE_DESC,
    pub Usage: u32,
    pub BindFlags: u32,
    pub CPUAccessFlags: u32,
    pub MiscFlags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct D3D11_FEATURE_DATA_D3D11_OPTIONS {
    pub OutputMergerLogicOp: BOOL,
    pub UAVOnlyRenderingForcedSampleCount: BOOL,
    pub DiscardAPIsSeenByDriver: BOOL,
    pub FlagsForUpdateAndCopySeenByDriver: BOOL,
    pub ClearView: BOOL,
    pub CopyWithOverlap: BOOL,
    pub ConstantBufferPartialUpdate: BOOL,
    pub ConstantBufferOffsetting: BOOL,
    pub MapNoOverwriteOnDynamicConstantBuffer: BOOL,
    pub MapNoOverwriteOnDynamicBufferSRV: BOOL,
    pub MultisampleRTVWithForcedSampleCountOne: BOOL,
    pub SAD4ShaderInstructions: BOOL,
    pub ExtendedDoublesShaderInstructions: BOOL,
    pub ExtendedResourceSharing: BOOL,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DXGI_SAMPLE_DESC {
    pub Count: u32,
    pub Quality: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DXGI_SWAP_CHAIN_DESC1 {
    pub Width: u32,
    pub Height: u32,
    pub Format: u32,
    pub Stereo: BOOL,
    pub SampleDesc: DXGI_SAMPLE_DESC,
    pub BufferUsage: u32,
    pub BufferCount: u32,
    pub Scaling: u32,
    pub SwapEffect: u32,
    pub AlphaMode: u32,
    pub Flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct DXGI_FRAME_STATISTICS {
    pub PresentCount: u32,
    pub PresentRefreshCount: u32,
    pub SyncRefreshCount: u32,
    pub SyncQPCTime: i64,
    pub SyncGPUTime: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct DXGI_FRAME_STATISTICS_MEDIA {
    pub PresentCount: u32,
    pub PresentRefreshCount: u32,
    pub SyncRefreshCount: u32,
    pub SyncQPCTime: i64,
    pub SyncGPUTime: i64,
    pub CompositionMode: u32,
    pub ApprovedPresentDuration: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct DXGI_RATIONAL {
    pub Numerator: u32,
    pub Denominator: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct DXGI_MODE_DESC {
    pub Width: u32,
    pub Height: u32,
    pub RefreshRate: DXGI_RATIONAL,
    pub Format: u32,
    pub ScanlineOrdering: u32,
    pub Scaling: u32,
}

#[repr(C)]
pub struct DXGI_ADAPTER_DESC1 {
    pub Description: [u16; 128],
    pub VendorId: u32,
    pub DeviceId: u32,
    pub SubSysId: u32,
    pub Revision: u32,
    pub DedicatedVideoMemory: usize,
    pub DedicatedSystemMemory: usize,
    pub SharedSystemMemory: usize,
    pub AdapterLuid: [u32; 2],
    pub Flags: u32,
}

#[link(name = "dxgi")]
extern "system" {
    pub fn CreateDXGIFactory1(riid: *const GUID, out: *mut *mut c_void) -> HRESULT;
}

#[link(name = "d3d11")]
extern "system" {
    pub fn D3D11CreateDevice(
        adapter: *mut c_void,
        driver: u32,
        software: HANDLE,
        flags: u32,
        levels: *const u32,
        n_levels: u32,
        sdk: u32,
        device: *mut *mut c_void,
        level: *mut u32,
        context: *mut *mut c_void,
    ) -> HRESULT;
}

/// Vtable slots used (verified against MinGW SDK headers; IUnknown = 0..2).
pub mod slot {
    pub const QUERY_INTERFACE: usize = 0;
    pub const RELEASE: usize = 2;
    /// IDXGIObject::GetParent (`dxgi1_2.h:1512`).
    pub const GET_PARENT: usize = 6;
    /// IDXGIFactory::MakeWindowAssociation (`dxgi1_2.h:1523`).
    pub const MAKE_WINDOW_ASSOCIATION: usize = 8;
    /// IDXGIFactory1::EnumAdapters1 (`dxgi1_2.h:1544`).
    pub const ENUM_ADAPTERS1: usize = 12;
    /// IDXGIFactory2::CreateSwapChainForHwnd (`dxgi1_2.h:1556`).
    pub const CREATE_SWAP_CHAIN_FOR_HWND: usize = 15;
    /// IDXGIAdapter::EnumOutputs (`dxgi.h:2229`).
    pub const ENUM_OUTPUTS: usize = 7;
    /// IDXGIAdapter1::GetDesc1 (`dxgi.h:2244`).
    pub const GET_DESC1: usize = 10;
    /// IDXGIDevice::GetAdapter (`dxgi.h:2051`).
    pub const GET_ADAPTER: usize = 7;
    /// IDXGISwapChain::Present / GetBuffer / GetContainingOutput / GetFrameStatistics / GetLastPresentCount (`dxgi.h:1648..1693`).
    pub const PRESENT: usize = 8;
    pub const GET_BUFFER: usize = 9;
    pub const GET_CONTAINING_OUTPUT: usize = 15;
    pub const GET_FRAME_STATISTICS: usize = 16;
    /// IDXGIOutput::GetDisplayModeList (`dxgi.h:1246`).
    pub const GET_DISPLAY_MODE_LIST: usize = 8;
    pub const GET_LAST_PRESENT_COUNT: usize = 17;
    /// IDXGISwapChainMedia::GetFrameStatisticsMedia (`dxgi1_3.h:1603`).
    pub const GET_FRAME_STATISTICS_MEDIA: usize = 3;
    /// ID3D11Device::CreateTexture2D (`d3d11.h:10603`).
    pub const CREATE_TEXTURE2D: usize = 5;
    /// ID3D11Device::CreateRenderTargetView (`d3d11.h:10627`).
    pub const CREATE_RENDER_TARGET_VIEW: usize = 9;
    /// ID3D11Device::CheckFeatureSupport (`d3d11.h:10778`).
    pub const CHECK_FEATURE_SUPPORT: usize = 33;
    /// ID3D11DeviceContext::CopySubresourceRegion (`d3d11_1.h:864`).
    pub const COPY_SUBRESOURCE_REGION: usize = 46;
    /// ID3D11DeviceContext::ClearRenderTargetView (`d3d11_1.h:895`).
    pub const CLEAR_RENDER_TARGET_VIEW: usize = 50;
    /// ID3D11DeviceContext1::ClearView (`d3d11_1.h:1393`).
    pub const CLEAR_VIEW: usize = 132;
}

// SDK sizes of the structures passed by pointer (64-bit).
const _: () = {
    assert!(std::mem::size_of::<RAWINPUTHEADER>() == crate::raw::HEADER);
    assert!(std::mem::size_of::<RAWMOUSE>() == crate::raw::MOUSE);
    assert!(std::mem::offset_of!(RAWMOUSE, lLastX) == 12);
    assert!(std::mem::offset_of!(RAWMOUSE, lLastY) == 16);
    assert!(std::mem::offset_of!(RAWINPUTHEADER, hDevice) == 8);
    assert!(std::mem::size_of::<RAWINPUTDEVICE>() == 16);
    assert!(std::mem::size_of::<RAWINPUTDEVICELIST>() == 16);
    assert!(std::mem::size_of::<WNDCLASSEXW>() == 80);
    assert!(std::mem::size_of::<MSG>() == 48);
    assert!(std::mem::size_of::<MINMAXINFO>() == 40);
    assert!(std::mem::size_of::<DXGI_FRAME_STATISTICS>() == 32);
    assert!(std::mem::size_of::<DXGI_FRAME_STATISTICS_MEDIA>() == 40);
    assert!(std::mem::size_of::<DXGI_MODE_DESC>() == 28);
    assert!(std::mem::size_of::<D3D11_BOX>() == 24);
    assert!(std::mem::size_of::<D3D11_SUBRESOURCE_DATA>() == 16);
    assert!(std::mem::size_of::<D3D11_TEXTURE2D_DESC>() == 44);
    assert!(std::mem::size_of::<D3D11_FEATURE_DATA_D3D11_OPTIONS>() == 56);
    assert!(std::mem::offset_of!(D3D11_FEATURE_DATA_D3D11_OPTIONS, ClearView) == 16);
    assert!(std::mem::size_of::<RECT>() == std::mem::size_of::<crate::scene::PixelRect>());
    assert!(std::mem::offset_of!(RECT, left) == std::mem::offset_of!(crate::scene::PixelRect, left));
    assert!(std::mem::offset_of!(RECT, top) == std::mem::offset_of!(crate::scene::PixelRect, top));
    assert!(std::mem::offset_of!(RECT, right) == std::mem::offset_of!(crate::scene::PixelRect, right));
    assert!(std::mem::offset_of!(RECT, bottom) == std::mem::offset_of!(crate::scene::PixelRect, bottom));
    assert!(std::mem::size_of::<DEVMODEW>() == 220);
    assert!(std::mem::align_of::<DEVMODEW>() == 4);
    assert!(std::mem::size_of::<MONITORINFOEXW>() == 104);
    assert!(std::mem::offset_of!(MONITORINFOEXW, szDevice) == 40);
};

/// `DEVMODEW` as bytes (the display fields are read at their SDK offsets), aligned like the SDK
/// structure.
#[repr(C, align(4))]
pub struct DEVMODEW(pub [u8; 220]);

impl DEVMODEW {
    pub fn new() -> Self {
        let mut d = Self([0; 220]);
        d.0[68..70].copy_from_slice(&220u16.to_le_bytes());
        d
    }

    pub fn u32_at(&self, o: usize) -> u32 {
        u32::from_le_bytes([self.0[o], self.0[o + 1], self.0[o + 2], self.0[o + 3]])
    }
}

/// `user32` functions newer than the oldest supported Windows, looked up when first needed so
/// the `.exe` still starts where they are missing.
pub mod dpi {
    use super::*;
    use std::sync::OnceLock;

    struct Fns {
        set_context: Option<unsafe extern "system" fn(isize) -> BOOL>,
        for_window: Option<unsafe extern "system" fn(HWND) -> u32>,
        adjust: Option<unsafe extern "system" fn(*mut RECT, u32, BOOL, u32, u32) -> BOOL>,
        metrics: Option<unsafe extern "system" fn(i32, u32) -> i32>,
    }

    fn fns() -> &'static Fns {
        static F: OnceLock<Fns> = OnceLock::new();
        F.get_or_init(|| {
            let name = wide("user32.dll");
            // SAFETY: user32 is loaded in every GUI process; each pointer is checked for null
            // and has the documented signature of the export it was looked up by.
            unsafe {
                let m = GetModuleHandleW(name.as_ptr());
                let get = |n: &[u8]| if m.is_null() { std::ptr::null() } else { GetProcAddress(m, n.as_ptr()) };
                let p = get(b"SetProcessDpiAwarenessContext\0");
                let w = get(b"GetDpiForWindow\0");
                let a = get(b"AdjustWindowRectExForDpi\0");
                let s = get(b"GetSystemMetricsForDpi\0");
                Fns {
                    set_context: (!p.is_null()).then(|| std::mem::transmute::<*const c_void, unsafe extern "system" fn(isize) -> BOOL>(p)),
                    for_window: (!w.is_null()).then(|| std::mem::transmute::<*const c_void, unsafe extern "system" fn(HWND) -> u32>(w)),
                    adjust: (!a.is_null()).then(|| std::mem::transmute::<*const c_void, unsafe extern "system" fn(*mut RECT, u32, BOOL, u32, u32) -> BOOL>(a)),
                    metrics: (!s.is_null()).then(|| std::mem::transmute::<*const c_void, unsafe extern "system" fn(i32, u32) -> i32>(s)),
                }
            }
        })
    }

    /// Per-monitor v2 where Windows has it; the manifest covers the rest, and on the oldest
    /// builds the whole process is at least system-DPI aware.
    pub fn make_process_aware() {
        // SAFETY: plain calls without pointers.
        unsafe {
            let done = fns().set_context.is_some_and(|f| f(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) != 0);
            if !done {
                SetProcessDPIAware();
            }
        }
    }

    /// DPI of `hwnd`, else of the screen.
    pub fn for_window(hwnd: HWND) -> u32 {
        // SAFETY: a window handle (or null) and a screen DC released at once.
        unsafe {
            if let Some(f) = fns().for_window {
                let d = f(hwnd);
                if d > 0 {
                    return d;
                }
            }
            let dc = GetDC(std::ptr::null_mut());
            if dc.is_null() {
                return 96;
            }
            let d = GetDeviceCaps(dc, LOGPIXELSX);
            ReleaseDC(std::ptr::null_mut(), dc);
            if d > 0 {
                d as u32
            } else {
                96
            }
        }
    }

    /// The window rectangle of client rectangle `r` at `dpi`.
    pub fn adjust_rect(r: &mut RECT, style: u32, ex: u32, dpi: u32) -> bool {
        // SAFETY: a valid rectangle.
        unsafe {
            match fns().adjust {
                Some(f) => f(r, style, 0, ex, dpi) != 0,
                None => AdjustWindowRectEx(r, style, 0, ex) != 0,
            }
        }
    }

    /// `GetSystemMetrics` at `dpi`.
    pub fn metric(index: i32, dpi: u32) -> i32 {
        // SAFETY: plain calls without pointers.
        unsafe {
            match fns().metrics {
                Some(f) => f(index, dpi),
                None => GetSystemMetrics(index),
            }
        }
    }
}

/// The function pointer in `slot` of a COM object's vtable.
///
/// # Safety
/// `obj` must be a live COM interface pointer whose vtable has at least `slot + 1` entries.
pub unsafe fn vfn(obj: *mut c_void, slot: usize) -> *const c_void {
    let vt = *(obj as *const *const *const c_void);
    *vt.add(slot)
}

/// `IUnknown::Release`, ignoring null.
///
/// # Safety
/// `obj` is null or a live COM interface pointer this code owns a reference to.
pub unsafe fn release(obj: *mut c_void) {
    if !obj.is_null() {
        let f: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(vfn(obj, slot::RELEASE));
        f(obj);
    }
}

/// `IUnknown::QueryInterface`.
///
/// # Safety
/// `obj` must be a live COM interface pointer.
pub unsafe fn query(obj: *mut c_void, iid: &GUID) -> Option<*mut c_void> {
    let f: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT = std::mem::transmute(vfn(obj, slot::QUERY_INTERFACE));
    let mut out = std::ptr::null_mut();
    (f(obj, iid, &mut out) >= 0 && !out.is_null()).then_some(out)
}

/// UTF-16, NUL-terminated.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// UTF-16 up to the first NUL.
pub fn from_wide(s: &[u16]) -> String {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..end])
}
