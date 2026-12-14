//! The frame proof: a borderless fullscreen window with a Direct3D 11 flip-model swap chain
//! (`FLIP_DISCARD` -> `FLIP_SEQUENTIAL` -> `DISCARD`) that renders a live camera-filmable proof
//! scene every refresh (`Present(1, 0)`) and reads `GetFrameStatisticsMedia` (falling back to
//! `IDXGISwapChain::GetFrameStatistics` whenever media stats fail or return zeros).
//!
//! It runs until [`crate::frames::MIN_PROOF_NS`] of real samples are in (at most
//! [`MAX_RUN_NS`]); Esc ends it early and uncertified. Closing the probe while it runs ends it
//! too: the `WM_QUIT` it sees is posted again for the main loop.
//!
//! The display changing under the proof ends it as incomplete at once ([`Abort`]): a resize
//! (`WM_SIZE` to another size, `WM_DISPLAYCHANGE`), a minimize, and a positive
//! `DXGI_STATUS_OCCLUDED` from `Present` (nothing reaches the screen, so the statistics would
//! describe frames nobody saw). Running out of time before 10 s of samples is incomplete too.
//! A new proof always starts with a new window, swap chain, buffers and timing.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use crate::devices::{qpc_freq, qpc_to_ns};
use crate::ffi::*;
use crate::frames::{FrameStats, Sample, StatsAction, StatsBackend, StatsSelector, MIN_PROOF_NS, NO_STATS_TIMEOUT_NS};
use crate::scene::{self, Color, ProofHud, SceneBatch};

/// Longest a proof may take to collect its samples (after the warm-up).
pub const MAX_RUN_NS: u64 = 16_000_000_000;

/// Side length (px) of the solid-color fallback VRAM tiles used when `ClearView` is unavailable.
const TILE_PX: u32 = 256;

/// Why a proof ended before its 10 s of samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Abort {
    Escape,
    Closed,
    Timeout,
    Resized,
    Minimized,
    Occluded,
}

impl Abort {
    /// The English reason (the window translates it).
    pub fn reason(self) -> &'static str {
        match self {
            Abort::Escape => "stopped with Esc",
            Abort::Closed => "the probe was closed",
            Abort::Timeout => "timed out before 10 s of samples",
            Abort::Resized => "the display changed size",
            Abort::Minimized => "the proof window was minimized",
            Abort::Occluded => "the proof window was hidden (occluded)",
        }
    }
}

/// A finished proof.
pub struct Proof {
    pub stats: FrameStats,
    /// Esc, a close, a display change, or the time limit before 10 s of samples.
    pub stopped_early: bool,
    /// What cut it short.
    pub abort: Option<Abort>,
    /// Refresh rates of the output's modes at the proof's resolution (exact fractions).
    pub mode_hz: Vec<f64>,
}

thread_local! {
    static STOP: Cell<Option<Abort>> = const { Cell::new(None) };
    /// The client size the swap chain was made for (0 × 0 before it exists).
    static SIZE: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
}

/// The first reason wins.
fn stop(why: Abort) {
    STOP.with(|s| {
        if s.get().is_none() {
            s.set(Some(why));
        }
    });
}

unsafe extern "system" fn proof_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_KEYDOWN if w == VK_ESCAPE => {
            stop(Abort::Escape);
            0
        }
        WM_CLOSE => {
            stop(Abort::Closed);
            0
        }
        WM_ACTIVATEAPP if w == 0 => {
            // Alt+Tab, Win key, UAC, or another app took focus: end the proof immediately so
            // WS_EX_TOPMOST never traps the user or measures demoted composed frames.
            stop(Abort::Occluded);
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_SIZE => {
            let size = ((l & 0xffff) as i32, ((l >> 16) & 0xffff) as i32);
            let want = SIZE.with(Cell::get);
            if w == SIZE_MINIMIZED {
                stop(Abort::Minimized);
            } else if want != (0, 0) && size != want {
                stop(Abort::Resized);
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_DISPLAYCHANGE => {
            if SIZE.with(Cell::get) != (0, 0) {
                stop(Abort::Resized);
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

/// COM pointers released on drop.
struct Com(*mut c_void);

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: a reference this code owns (or null).
        unsafe { release(self.0) };
    }
}

struct Win(HWND);

impl Drop for Win {
    fn drop(&mut self) {
        // SAFETY: our own window.
        unsafe { DestroyWindow(self.0) };
    }
}

/// Restores cursor visibility and resets `SIZE` on every exit path.
struct RunGuard;

impl RunGuard {
    unsafe fn hide_cursor() -> Self {
        ShowCursor(0);
        Self
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        // SAFETY: paired with `ShowCursor(0)` in `hide_cursor`.
        unsafe { ShowCursor(1) };
        SIZE.with(|s| s.set((0, 0)));
    }
}

fn hr(what: &str, r: HRESULT) -> Result<(), String> {
    if r < 0 {
        Err(format!("{what} failed (0x{:08X})", r as u32))
    } else {
        Ok(())
    }
}

/// `(x, y, width, height)` of the monitor `parent` sits on, falling back to the primary monitor.
///
/// # Safety
/// `parent` is null or a valid window handle.
unsafe fn monitor_rect(parent: HWND) -> (i32, i32, i32, i32) {
    let mon = if !parent.is_null() { MonitorFromWindow(parent, MONITOR_DEFAULTTONEAREST) } else { null_mut() };
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..MONITORINFO::default() };
    if !mon.is_null() && GetMonitorInfoW(mon, &mut mi) != 0 && mi.rcMonitor.right > mi.rcMonitor.left && mi.rcMonitor.bottom > mi.rcMonitor.top {
        return (
            mi.rcMonitor.left,
            mi.rcMonitor.top,
            (mi.rcMonitor.right - mi.rcMonitor.left).max(64),
            (mi.rcMonitor.bottom - mi.rcMonitor.top).max(64),
        );
    }
    (0, 0, GetSystemMetrics(SM_CXSCREEN).max(64), GetSystemMetrics(SM_CYSCREEN).max(64))
}

/// Refresh rates of `sc`'s output at `w × h`, from its mode list.
///
/// # Safety
/// `sc` is a live `IDXGISwapChain1`.
unsafe fn mode_rates(sc: *mut c_void, w: u32, h: u32) -> Vec<f64> {
    let containing: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT = std::mem::transmute(vfn(sc, slot::GET_CONTAINING_OUTPUT));
    let mut out: *mut c_void = null_mut();
    if containing(sc, &mut out) < 0 || out.is_null() {
        return Vec::new();
    }
    let out = Com(out);
    let list: unsafe extern "system" fn(*mut c_void, u32, u32, *mut u32, *mut DXGI_MODE_DESC) -> HRESULT = std::mem::transmute(vfn(out.0, slot::GET_DISPLAY_MODE_LIST));
    let mut rates = Vec::new();
    for format in [DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM] {
        let mut n: u32 = 0;
        if list(out.0, format, 0, &mut n, null_mut()) < 0 || n == 0 || n > 4096 {
            continue;
        }
        let mut modes = vec![DXGI_MODE_DESC::default(); n as usize];
        if list(out.0, format, 0, &mut n, modes.as_mut_ptr()) < 0 {
            continue;
        }
        modes.truncate(n as usize);
        for m in modes.iter().filter(|m| m.Width == w && m.Height == h && m.RefreshRate.Denominator > 0) {
            let hz = f64::from(m.RefreshRate.Numerator) / f64::from(m.RefreshRate.Denominator);
            if hz.is_finite() && hz > 0.0 && !rates.iter().any(|&r: &f64| (r - hz).abs() < 1e-6) {
                rates.push(hz);
            }
        }
        if !rates.is_empty() {
            break;
        }
    }
    rates
}

type ClearRtvFn = unsafe extern "system" fn(*mut c_void, *mut c_void, *const [f32; 4]);
type ClearViewFn = unsafe extern "system" fn(*mut c_void, *mut c_void, *const [f32; 4], *const RECT, u32);
type CopyRegionFn = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, u32, *mut c_void, u32, *const D3D11_BOX);

/// Hardware rectangle drawer: D3D11.1 `ClearView` where the driver supports it, else VRAM-to-VRAM
/// `CopySubresourceRegion` from pre-filled 256×256 solid-color tiles (universal D3D11.0 fallback).
enum DrawBackend {
    ClearView {
        ctx1: Com,
        clear_view: ClearViewFn,
    },
    TileCopy {
        copy_region: CopyRegionFn,
        tiles: [Option<Com>; Color::COUNT],
    },
}

struct SceneRenderer {
    clear_rtv: ClearRtvFn,
    backend: DrawBackend,
}

impl SceneRenderer {
    /// # Safety
    /// `dev` and `ctx` are live `ID3D11Device` / `ID3D11DeviceContext` COM pointers.
    unsafe fn new(dev: *mut c_void, ctx: *mut c_void) -> Result<Self, String> {
        let clear_rtv: ClearRtvFn = std::mem::transmute(vfn(ctx, slot::CLEAR_RENDER_TARGET_VIEW));
        // Only use `ID3D11DeviceContext1::ClearView` when the driver explicitly advertises it in
        // `D3D11_FEATURE_DATA_D3D11_OPTIONS` (on WDDM 1.1 / Win7 KB2670838, `ClearView` silently
        // no-ops if unsupported even when `ID3D11DeviceContext1` exists).
        let check_feat: unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> HRESULT = std::mem::transmute(vfn(dev, slot::CHECK_FEATURE_SUPPORT));
        let mut opts = D3D11_FEATURE_DATA_D3D11_OPTIONS::default();
        let clear_view_ok = check_feat(
            dev,
            D3D11_FEATURE_D3D11_OPTIONS,
            (&mut opts as *mut D3D11_FEATURE_DATA_D3D11_OPTIONS).cast(),
            std::mem::size_of::<D3D11_FEATURE_DATA_D3D11_OPTIONS>() as u32,
        ) >= 0
            && opts.ClearView != 0;

        if clear_view_ok {
            if let Some(p) = query(ctx, &IID_ID3D11DEVICECONTEXT1) {
                let ctx1 = Com(p);
                let clear_view: ClearViewFn = std::mem::transmute(vfn(ctx1.0, slot::CLEAR_VIEW));
                return Ok(Self { clear_rtv, backend: DrawBackend::ClearView { ctx1, clear_view } });
            }
        }

        // Universal D3D11.0 fallback: pre-create one 256×256 solid-color VRAM tile per color.
        let create_tex: unsafe extern "system" fn(*mut c_void, *const D3D11_TEXTURE2D_DESC, *const D3D11_SUBRESOURCE_DATA, *mut *mut c_void) -> HRESULT =
            std::mem::transmute(vfn(dev, slot::CREATE_TEXTURE2D));
        let copy_region: CopyRegionFn = std::mem::transmute(vfn(ctx, slot::COPY_SUBRESOURCE_REGION));
        let desc = D3D11_TEXTURE2D_DESC {
            Width: TILE_PX,
            Height: TILE_PX,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tiles: [Option<Com>; Color::COUNT] = std::array::from_fn(|_| None);
        let mut pixels = vec![0u32; (TILE_PX * TILE_PX) as usize];
        for color in Color::ALL.into_iter().skip(1) {
            pixels.fill(color.bgra_u32());
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast(),
                SysMemPitch: TILE_PX * 4,
                SysMemSlicePitch: 0,
            };
            let mut tex: *mut c_void = null_mut();
            hr("CreateTexture2D", create_tex(dev, &desc, &init, &mut tex))?;
            tiles[color as usize] = Some(Com(tex));
        }
        Ok(Self { clear_rtv, backend: DrawBackend::TileCopy { copy_region, tiles } })
    }

    /// Render every non-black rectangle bucket in `batch` over a freshly cleared black backbuffer.
    ///
    /// # Safety
    /// `ctx`, `rtv`, and `backbuffer` are live COM pointers matching the device that created `self`.
    unsafe fn draw(&self, ctx: *mut c_void, rtv: *mut c_void, backbuffer: *mut c_void, batch: &SceneBatch) {
        let black = Color::Black.rgba_f32();
        (self.clear_rtv)(ctx, rtv, &black);
        match &self.backend {
            DrawBackend::ClearView { ctx1, clear_view } => {
                for color in Color::ALL.into_iter().skip(1) {
                    let rects = &batch.buckets[color as usize];
                    if rects.is_empty() {
                        continue;
                    }
                    let rgba = color.rgba_f32();
                    // `PixelRect` is layout-identical to `RECT` (`D3D11_RECT`, checked at compile time).
                    clear_view(ctx1.0, rtv, &rgba, rects.as_ptr().cast::<RECT>(), rects.len() as u32);
                }
            }
            DrawBackend::TileCopy { copy_region, tiles } => {
                for color in Color::ALL.into_iter().skip(1) {
                    let Some(tile) = &tiles[color as usize] else { continue };
                    for r in &batch.buckets[color as usize] {
                        let mut y = r.top;
                        while y < r.bottom {
                            let ch = ((r.bottom - y) as u32).min(TILE_PX);
                            let mut x = r.left;
                            while x < r.right {
                                let cw = ((r.right - x) as u32).min(TILE_PX);
                                let src = D3D11_BOX { left: 0, top: 0, front: 0, right: cw, bottom: ch, back: 1 };
                                copy_region(ctx, backbuffer, 0, x as u32, y as u32, 0, tile.0, 0, &src);
                                x += cw as i32;
                            }
                            y += ch as i32;
                        }
                    }
                }
            }
        }
    }
}

/// Register the proof window class once (with `LR_SHARED` icons so repeated runs leak zero
/// USER `HICON` handles).
fn proof_class(inst: HINSTANCE) -> *const u16 {
    static CLASS: OnceLock<Vec<u16>> = OnceLock::new();
    CLASS
        .get_or_init(|| {
            let class = wide("NfuaLatencyProbeProof");
            // SAFETY: valid `WNDCLASSEXW` registered once; `LR_SHARED` icons are system-owned.
            unsafe {
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    style: 0,
                    lpfnWndProc: Some(proof_proc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: inst,
                    hIcon: LoadImageW(inst, IDI_APPICON, IMAGE_ICON, GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON), LR_DEFAULTCOLOR | LR_SHARED),
                    hCursor: null_mut(),
                    hbrBackground: null_mut(),
                    lpszMenuName: null(),
                    lpszClassName: class.as_ptr(),
                    hIconSm: LoadImageW(inst, IDI_APPICON, IMAGE_ICON, GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON), LR_DEFAULTCOLOR | LR_SHARED),
                };
                RegisterClassExW(&wc);
            }
            class
        })
        .as_ptr()
}

/// Run the proof on `parent_hwnd`'s monitor (Esc stops it early); `period_ns` is the display mode's
/// nominal refresh period. Messages of every window keep being dispatched while it runs.
pub fn run(parent_hwnd: HWND, period_ns: u64) -> Result<Proof, String> {
    STOP.with(|s| s.set(None));
    SIZE.with(|s| s.set((0, 0)));
    // SAFETY: Win32 / COM calls with checked results; every object is owned by a guard.
    unsafe {
        let inst = GetModuleHandleW(null());
        let class = proof_class(inst);
        let (mx, my, w, h) = monitor_rect(parent_hwnd);
        let title = wide("NFUA Latency Probe");
        let win = Win(CreateWindowExW(WS_EX_TOPMOST, class, title.as_ptr(), WS_POPUP | WS_VISIBLE, mx, my, w, h, null_mut(), null_mut(), inst, null_mut()));
        if win.0.is_null() {
            return Err("cannot create the proof window".into());
        }
        crate::dress_window(win.0);
        SetForegroundWindow(win.0);
        let scale = f64::from(dpi::for_window(win.0).max(96)) / 96.0;

        let mut dev: *mut c_void = null_mut();
        let mut ctx: *mut c_void = null_mut();
        let mut level: u32 = 0;
        hr(
            "D3D11CreateDevice",
            D3D11CreateDevice(null_mut(), D3D_DRIVER_TYPE_HARDWARE, null_mut(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, null(), 0, D3D11_SDK_VERSION, &mut dev, &mut level, &mut ctx),
        )?;
        let (dev, ctx) = (Com(dev), Com(ctx));
        let dxgi_dev = Com(query(dev.0, &IID_IDXGIDEVICE).ok_or("no IDXGIDevice")?);
        let get_adapter: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT = std::mem::transmute(vfn(dxgi_dev.0, slot::GET_ADAPTER));
        let mut adapter: *mut c_void = null_mut();
        hr("GetAdapter", get_adapter(dxgi_dev.0, &mut adapter))?;
        let adapter = Com(adapter);
        let get_parent: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT = std::mem::transmute(vfn(adapter.0, slot::GET_PARENT));
        let mut factory: *mut c_void = null_mut();
        hr("IDXGIFactory2", get_parent(adapter.0, &IID_IDXGIFACTORY2, &mut factory))?;
        let factory = Com(factory);

        type CreateForHwnd = unsafe extern "system" fn(*mut c_void, *mut c_void, HWND, *const DXGI_SWAP_CHAIN_DESC1, *const c_void, *mut c_void, *mut *mut c_void) -> HRESULT;
        let create: CreateForHwnd = std::mem::transmute(vfn(factory.0, slot::CREATE_SWAP_CHAIN_FOR_HWND));
        // Flip-model with 3 buffers avoids DWM stalls waiting on buffer 0; fall back cleanly on
        // older Windows builds / drivers that reject FLIP_DISCARD or flip-model altogether.
        let mut sc: *mut c_void = null_mut();
        let mut last_hr: HRESULT = 0;
        for (buf_count, swap_effect) in [
            (3, DXGI_SWAP_EFFECT_FLIP_DISCARD),
            (3, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL),
            (2, DXGI_SWAP_EFFECT_DISCARD),
        ] {
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w as u32,
                Height: h as u32,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: 0,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: buf_count,
                Scaling: 0,
                SwapEffect: swap_effect,
                AlphaMode: 0,
                Flags: 0,
            };
            last_hr = create(factory.0, dev.0, win.0, &desc, null(), null_mut(), &mut sc);
            if last_hr >= 0 && !sc.is_null() {
                break;
            }
            sc = null_mut();
        }
        hr("CreateSwapChainForHwnd", last_hr)?;
        let sc = Com(sc);

        let make_assoc: unsafe extern "system" fn(*mut c_void, HWND, u32) -> HRESULT = std::mem::transmute(vfn(factory.0, slot::MAKE_WINDOW_ASSOCIATION));
        let _ = make_assoc(factory.0, win.0, DXGI_MWA_NO_ALT_ENTER);

        let get_buffer: unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> HRESULT = std::mem::transmute(vfn(sc.0, slot::GET_BUFFER));
        let mut tex: *mut c_void = null_mut();
        hr("GetBuffer", get_buffer(sc.0, 0, &IID_ID3D11TEXTURE2D, &mut tex))?;
        let tex = Com(tex);
        let create_rtv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> HRESULT = std::mem::transmute(vfn(dev.0, slot::CREATE_RENDER_TARGET_VIEW));
        let mut rtv: *mut c_void = null_mut();
        hr("CreateRenderTargetView", create_rtv(dev.0, tex.0, null(), &mut rtv))?;
        let rtv = Com(rtv);

        let renderer = SceneRenderer::new(dev.0, ctx.0)?;
        let present: unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT = std::mem::transmute(vfn(sc.0, slot::PRESENT));
        let stats_fn: unsafe extern "system" fn(*mut c_void, *mut DXGI_FRAME_STATISTICS) -> HRESULT = std::mem::transmute(vfn(sc.0, slot::GET_FRAME_STATISTICS));
        let media = query(sc.0, &IID_IDXGISWAPCHAINMEDIA).map(Com);
        let media_fn: Option<unsafe extern "system" fn(*mut c_void, *mut DXGI_FRAME_STATISTICS_MEDIA) -> HRESULT> =
            media.as_ref().map(|m| std::mem::transmute(vfn(m.0, slot::GET_FRAME_STATISTICS_MEDIA)));

        // From here on a resize is a display change under the proof.
        let mut rc = RECT::default();
        GetClientRect(win.0, &mut rc);
        SIZE.with(|s| s.set((rc.right - rc.left, rc.bottom - rc.top)));
        let _cursor = RunGuard::hide_cursor();
        let mode_hz = mode_rates(sc.0, w as u32, h as u32);
        let freq = qpc_freq();
        let mut st = FrameStats::new(period_ns);
        let mut selector = StatsSelector::new(media_fn.is_some());
        let mut batch = SceneBatch::new();
        let mut quit = false;

        let start = crate::devices::qpc_ns();
        // DWM needs a moment to promote the window to independent flip: the first half second is
        // not counted, though the live scene animates immediately from frame 0.
        let warmup = start + 500_000_000;
        let no_stats_deadline = warmup + NO_STATS_TIMEOUT_NS;
        let end = warmup + MAX_RUN_NS;
        let mut frame = 0u64;
        let mut msg: MSG = std::mem::zeroed();

        let query_sample = |backend: StatsBackend| -> (HRESULT, Sample) {
            match (backend, media_fn, media.as_ref()) {
                (StatsBackend::Media, Some(f), Some(m_obj)) => {
                    let mut m = DXGI_FRAME_STATISTICS_MEDIA::default();
                    let r = f(m_obj.0, &mut m);
                    (
                        r,
                        Sample {
                            present: m.PresentCount,
                            present_refresh: m.PresentRefreshCount,
                            sync: m.SyncRefreshCount,
                            qpc_ns: qpc_to_ns(m.SyncQPCTime, freq),
                            mode: Some(m.CompositionMode),
                        },
                    )
                }
                _ => {
                    let mut s = DXGI_FRAME_STATISTICS::default();
                    let r = stats_fn(sc.0, &mut s);
                    (
                        r,
                        Sample {
                            present: s.PresentCount,
                            present_refresh: s.PresentRefreshCount,
                            sync: s.SyncRefreshCount,
                            qpc_ns: qpc_to_ns(s.SyncQPCTime, freq),
                            mode: None,
                        },
                    )
                }
            }
        };

        loop {
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    // The probe was closed: stop, and leave the quit for the main loop.
                    quit = true;
                    PostQuitMessage(msg.wParam as i32);
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let now = crate::devices::qpc_ns();
            if IsIconic(win.0) != 0 {
                stop(Abort::Minimized);
            }
            if quit {
                stop(Abort::Closed);
            }
            if now >= end && st.covered_ns() < MIN_PROOF_NS {
                stop(Abort::Timeout);
            }
            if STOP.with(Cell::get).is_some() || st.covered_ns() >= MIN_PROOF_NS {
                break;
            }
            if !selector.any_stats && now >= no_stats_deadline {
                return Err(selector.diagnostic_error());
            }

            let live_period = st.measured_period_ns().unwrap_or(period_ns as f64).max(1.0);
            let hud = ProofHud {
                elapsed_ms: (st.covered_ns() / 1_000_000).min(MIN_PROOF_NS / 1_000_000),
                target_ms: MIN_PROOF_NS / 1_000_000,
                hz_tenths: ((1e10 / live_period).round() as u64).max(1),
                missed: st.missed,
                late: st.late,
                dropped: st.dropped,
            };
            let tau = frame.saturating_add(st.missed);
            scene::build(tau, w, h, scale, &hud, &mut batch);
            renderer.draw(ctx.0, rtv.0, tex.0, &batch);

            let r = present(sc.0, 1, 0);
            if r < 0 {
                return Err(format!("Present failed (0x{:08X})", r as u32));
            }
            if r == DXGI_STATUS_OCCLUDED {
                // Nothing of this frame reaches the screen: the proof ends here, incomplete.
                stop(Abort::Occluded);
                continue;
            }
            frame += 1;

            let in_warmup = now < warmup;
            let (hr_val, sample) = query_sample(selector.backend);
            let action = match selector.on_result(in_warmup, hr_val, sample) {
                StatsAction::FallbackAndRetry => {
                    let (std_hr, std_sample) = query_sample(StatsBackend::Standard);
                    selector.on_result(in_warmup, std_hr, std_sample)
                }
                other => other,
            };
            match action {
                StatsAction::Accept(s) => st.on_sample(s),
                StatsAction::Disjoint => {
                    if selector.any_stats {
                        st.disjoint();
                    }
                }
                StatsAction::FailNoStats => return Err(selector.diagnostic_error()),
                StatsAction::Ignore | StatsAction::FallbackAndRetry => {}
            }
        }
        drop(_cursor);
        let abort = STOP.with(Cell::get);
        let stopped_early = abort.is_some() || st.covered_ns() < MIN_PROOF_NS;
        if !selector.any_stats && matches!(abort, None | Some(Abort::Timeout)) {
            return Err(selector.diagnostic_error());
        }
        Ok(Proof { stats: st, stopped_early, abort, mode_hz })
    }
}
