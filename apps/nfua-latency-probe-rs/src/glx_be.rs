//! Backend B (NVIDIA): fullscreen GLX with swap interval 1, a real hardware flip.
//!
//! NVIDIA's XPresent reports carry `ust = 0` and plain X pixmaps never flip there, so the proof
//! draws with OpenGL instead: rectangles as `glScissor` + `glClear` (no shaders, pixel-exact),
//! `glXSwapBuffers` then `glFinish()`, which returns once the flip is latched. A ticker thread on
//! its own connection records `glXWaitVideoSyncSGI` counts and times while the proof runs; the
//! VBlank a frame landed on is the last tick at or before `glFinish` returned (or
//! `round((t_done − t_ref)/T)` without ticks). A step larger than one is a missed VBlank.
//!
//! `libX11` / `libGL` are opened at run time through `glx_dl` the first time this backend starts
//! and kept for the life of the process. Every display, window, context and the ticker thread is
//! owned by a guard, so an error anywhere in a run releases them in reverse order.

use std::ffi::CStr;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use libc::{c_char, c_float, c_int, c_uint};
use nfua_common_rs::display_hz::MeasuredPeriod;
use nfua_common_rs::glx_dl::consts::*;
use nfua_common_rs::glx_dl::{listed, Library, Ptr, Xid};
use nfua_common_rs::glx_functions;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::input_thread::mono_ns;
use crate::proof::{self, BackendKind, EndReason, ProofConfig, ProofOutcome, TightTimerSlack, Warning};
use crate::scene::{self, SceneOpts};
use crate::vblank::{self, Completion, Mode, VblankStats};

const GLX_VENDOR: c_int = 1;
/// This path is taken for NVIDIA servers, where `gsync status` reports VRR.
const BACKEND_IS_NVIDIA: bool = true;
const GLX_GREEN_SIZE: c_int = 9;
const GLX_BLUE_SIZE: c_int = 10;

type ErrorHandler = unsafe extern "C" fn(Ptr, Ptr) -> c_int;

glx_functions!(X11 {
    init_threads = c"XInitThreads" () -> c_int;
    open = c"XOpenDisplay" (*const c_char) -> Ptr;
    close = c"XCloseDisplay" (Ptr) -> c_int;
    sync = c"XSync" (Ptr, c_int) -> c_int;
    free = c"XFree" (Ptr) -> c_int;
    set_error_handler = c"XSetErrorHandler" (ErrorHandler) -> Ptr;
});

glx_functions!(Gl {
    query_version = c"glXQueryVersion" (Ptr, *mut c_int, *mut c_int) -> c_int;
    extensions = c"glXQueryExtensionsString" (Ptr, c_int) -> *const c_char;
    server_string = c"glXQueryServerString" (Ptr, c_int, c_int) -> *const c_char;
    proc_address = c"glXGetProcAddressARB" (*const c_char) -> Ptr;
    choose = c"glXChooseFBConfig" (Ptr, c_int, *const c_int, *mut c_int) -> *mut Ptr;
    config_attribute = c"glXGetFBConfigAttrib" (Ptr, Ptr, c_int, *mut c_int) -> c_int;
    create_context = c"glXCreateNewContext" (Ptr, Ptr, c_int, Ptr, c_int) -> Ptr;
    destroy_context = c"glXDestroyContext" (Ptr, Ptr);
    make_current = c"glXMakeContextCurrent" (Ptr, Xid, Xid, Ptr) -> c_int;
    create_window = c"glXCreateWindow" (Ptr, Ptr, Xid, *const c_int) -> Xid;
    destroy_window = c"glXDestroyWindow" (Ptr, Xid);
    swap_buffers = c"glXSwapBuffers" (Ptr, Xid);
    get_string = c"glGetString" (c_uint) -> *const c_char;
    enable = c"glEnable" (c_uint);
    disable = c"glDisable" (c_uint);
    viewport = c"glViewport" (c_int, c_int, c_int, c_int);
    scissor = c"glScissor" (c_int, c_int, c_int, c_int);
    clear_color = c"glClearColor" (c_float, c_float, c_float, c_float);
    clear = c"glClear" (c_uint);
    finish = c"glFinish" ();
});

type SwapIntervalExt = unsafe extern "C" fn(Ptr, Xid, c_int);
type SwapIntervalInt = unsafe extern "C" fn(c_int) -> c_int;
type GetVideoSync = unsafe extern "C" fn(*mut c_uint) -> c_int;
type WaitVideoSync = unsafe extern "C" fn(c_int, c_int, *mut c_uint) -> c_int;

static ERRORS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn count_error(_d: Ptr, _e: Ptr) -> c_int {
    ERRORS.fetch_add(1, Ordering::Relaxed);
    0
}

struct Libs {
    x: X11,
    gl: Gl,
}

/// Set the NVIDIA driver knobs libGL reads when it loads: no forced vsync override from the
/// environment, and at most one frame queued.
///
/// # Safety
/// Changes the process environment, which glibc does not lock against concurrent `getenv`. Call
/// it only while the process is still single-threaded: at the start of `main`, before any thread
/// is spawned and before libGL is loaded.
pub unsafe fn set_driver_env() {
    std::env::remove_var("__GL_SYNC_TO_VBLANK");
    std::env::set_var("__GL_MaxFramesAllowed", "1");
}

/// `libX11` and `libGL`, loaded once per process. `XInitThreads` and the counting X error handler
/// are installed exactly once, before any other Xlib call of this process.
fn load() -> Option<&'static Libs> {
    static LIBS: OnceLock<Option<Libs>> = OnceLock::new();
    LIBS.get_or_init(|| {
        let (xl, gl) = (Library::x11()?, Library::gl()?);
        // SAFETY: the symbols come from the libraries that define them.
        let libs = unsafe { Libs { x: X11::load(xl.finder())?, gl: Gl::load(gl.finder())? } };
        // SAFETY: XInitThreads before any other Xlib call on these displays (ticker thread); the
        // handler is a plain counter with the Xlib signature.
        unsafe {
            (libs.x.init_threads)();
            (libs.x.set_error_handler)(count_error);
        }
        Some(libs)
    })
    .as_ref()
}

/// An Xlib display, closed on drop.
struct Display {
    l: &'static Libs,
    dpy: Ptr,
}

impl Display {
    fn open(l: &'static Libs) -> Option<Self> {
        // SAFETY: XOpenDisplay with the default display name.
        let dpy = unsafe { (l.x.open)(null()) };
        (!dpy.is_null()).then_some(Self { l, dpy })
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: our display; everything created on it was released by the guards dropped first.
        unsafe { (self.l.x.close)(self.dpy) };
    }
}

/// A GLX context (current on this thread once [`Self::make_current`] succeeded) and an optional
/// GLX window. Drop releases the context, destroys both and syncs.
struct GlContext<'d> {
    d: &'d Display,
    ctx: Ptr,
    glxwin: Xid,
    current: bool,
}

impl<'d> GlContext<'d> {
    fn new(d: &'d Display, fb: Ptr, glxwin: Xid) -> Self {
        // SAFETY: `fb` is a config of this display.
        let ctx = unsafe { (d.l.gl.create_context)(d.dpy, fb, GLX_RGBA_TYPE, null_mut(), 1) };
        Self { d, ctx, glxwin, current: false }
    }

    /// Make the context current on `draw` (or on the GLX window when `draw` is `None`).
    fn make_current(&mut self, draw: Option<Xid>) -> bool {
        if self.ctx.is_null() {
            return false;
        }
        let draw = draw.unwrap_or(self.glxwin);
        // SAFETY: a live context and drawable of this display.
        self.current = draw != 0 && unsafe { (self.d.l.gl.make_current)(self.d.dpy, draw, draw, self.ctx) } != 0;
        self.current
    }
}

impl Drop for GlContext<'_> {
    fn drop(&mut self) {
        let (l, dpy) = (self.d.l, self.d.dpy);
        // SAFETY: releasing what this guard created, on its own display.
        unsafe {
            if self.current {
                (l.gl.make_current)(dpy, 0, 0, null_mut());
            }
            if !self.ctx.is_null() {
                (l.gl.destroy_context)(dpy, self.ctx);
            }
            if self.glxwin != 0 {
                (l.gl.destroy_window)(dpy, self.glxwin);
            }
            (l.x.sync)(dpy, 0);
        }
    }
}

/// The VBlank ticker thread; stopped and joined on drop (it returns within one VBlank).
struct TickerThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for TickerThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn cstring(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        // SAFETY: GL / GLX return NUL-terminated static strings.
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

/// GLX server vendor (`NVIDIA Corporation`, `SGI`, …), `None` without GLX.
pub fn server_vendor() -> Option<String> {
    let l = load()?;
    let d = Display::open(l)?;
    let (mut a, mut b) = (0, 0);
    // SAFETY: plain GLX queries on a display we own.
    unsafe { ((l.gl.query_version)(d.dpy, &mut a, &mut b) != 0).then(|| cstring((l.gl.server_string)(d.dpy, 0, GLX_VENDOR))) }
}

/// Pick a double-buffered RGB window config; prefer the root visual. Returns `(config, visual)`.
///
/// # Safety
/// `dpy` is an open display.
unsafe fn choose_config(l: &Libs, dpy: Ptr, screen: c_int, root_visual: u32) -> Option<(Ptr, u32)> {
    let attrs = [
        GLX_X_RENDERABLE, 1, GLX_DRAWABLE_TYPE, GLX_WINDOW_BIT, GLX_RENDER_TYPE, GLX_RGBA_BIT, GLX_DOUBLEBUFFER, 1,
        GLX_RED_SIZE, 8, GLX_GREEN_SIZE, 8, GLX_BLUE_SIZE, 8, 0,
    ];
    let mut n = 0;
    // SAFETY: see the function contract; the list is freed once.
    unsafe {
        let list = (l.gl.choose)(dpy, screen, attrs.as_ptr(), &mut n);
        if list.is_null() || n <= 0 {
            return None;
        }
        let all = std::slice::from_raw_parts(list, n as usize).to_vec();
        (l.x.free)(list.cast());
        let visual = |c: Ptr| {
            let mut v = 0;
            (l.gl.config_attribute)(dpy, c, GLX_VISUAL_ID, &mut v);
            v as u32
        };
        let pick = all.iter().copied().find(|&c| visual(c) == root_visual).or_else(|| all.first().copied())?;
        Some((pick, visual(pick)))
    }
}

/// Unwraps a 32-bit `GLX_SGI_video_sync` counter monotonically into 64-bit MSC across `u32::MAX → 0`.
#[derive(Debug, Default, Clone, Copy)]
struct MscUnwrap {
    last_raw: Option<u32>,
    acc: u64,
}

impl MscUnwrap {
    fn unwrap(&mut self, raw: u32) -> u64 {
        match self.last_raw {
            None => {
                self.last_raw = Some(raw);
                self.acc = u64::from(raw);
                self.acc
            }
            Some(prev) => {
                let delta = raw.wrapping_sub(prev);
                if delta < 0x8000_0000 {
                    self.acc = self.acc.saturating_add(u64::from(delta));
                    self.last_raw = Some(raw);
                }
                self.acc
            }
        }
    }
}

/// One `(raw_u32, unwrapped_msc, t_ns)` per VBlank while the proof runs.
#[derive(Default)]
struct Ticks {
    ring: Mutex<std::collections::VecDeque<(u32, u64, u64)>>,
}

impl Ticks {
    fn push(&self, raw: u32, count: u64, t: u64) {
        let mut r = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        if r.len() >= 512 {
            r.pop_front();
        }
        r.push_back((raw, count, t));
    }

    /// Timestamp of a tick matching `raw` within `max_diff` ns of `t`.
    fn ust_for_raw(&self, raw: u32, t: u64, max_diff: u64) -> Option<u64> {
        let r = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        r.iter().rev().find(|&&(rw, _, ts)| rw == raw && ts.abs_diff(t) <= max_diff).map(|&(_, _, ts)| ts)
    }

    /// Nearest VBlank tick within `±max_diff` of `t` (avoids the dual-thread race where the
    /// ticker wakes microseconds after `glFinish` returned).
    fn nearest(&self, t: u64, max_diff: u64) -> Option<(u64, u64)> {
        let r = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        r.iter()
            .rev()
            .filter(|&&(_, _, ts)| ts.abs_diff(t) <= max_diff)
            .min_by_key(|&&(_, _, ts)| ts.abs_diff(t))
            .map(|&(_, msc, ts)| (msc, ts))
    }
}

/// The ticker: its own display and context on the same X window, screen and visual.
fn ticker(win: u32, screen: c_int, visual: u32, stop: Arc<AtomicBool>, ticks: Arc<Ticks>) {
    let Some(l) = load() else { return };
    let Some(d) = Display::open(l) else { return };
    // SAFETY: `d` is open.
    let Some((cfg, _)) = (unsafe { choose_config(l, d.dpy, screen, visual) }) else { return };
    let mut gc = GlContext::new(&d, cfg, 0);
    if !gc.make_current(Some(Xid::from(win))) {
        return;
    }
    // SAFETY: the context is current on this thread; the addresses are GLX's own entry points
    // with the documented signatures.
    unsafe {
        let address = |n: &CStr| std::ptr::NonNull::new((l.gl.proc_address)(n.as_ptr()));
        let wait = address(c"glXWaitVideoSyncSGI").map(|p| std::mem::transmute::<std::ptr::NonNull<libc::c_void>, WaitVideoSync>(p));
        let get = address(c"glXGetVideoSyncSGI").map(|p| std::mem::transmute::<std::ptr::NonNull<libc::c_void>, GetVideoSync>(p));
        if let (Some(wait), Some(get)) = (wait, get) {
            let mut c: c_uint = 0;
            let mut unwrap = MscUnwrap::default();
            if get(&mut c) == 0 {
                let _ = unwrap.unwrap(c);
                while !stop.load(Ordering::Relaxed) {
                    if wait(1, 0, &mut c) != 0 {
                        break;
                    }
                    let msc = unwrap.unwrap(c);
                    ticks.push(c, msc, mono_ns());
                }
            }
        }
    }
}

/// Run the GLX proof.
pub fn run(
    conn: &RustConnection,
    screen: usize,
    cfg: &ProofConfig,
    mut progress: impl FnMut(&VblankStats),
) -> Result<ProofOutcome, String> {
    let crtcs = proof::crtc_list(conn, screen);
    let crtc = proof::pick_crtc(&crtcs, cfg.monitor).ok_or("no active monitor")?;
    let display_stack = Some(crate::display_stack::detect(conn, screen));
    let mut warnings = proof::preflight_warnings(conn, screen, BACKEND_IS_NVIDIA);
    let l = load().ok_or("OpenGL (libGL.so.1) is not available")?;
    let root_visual = conn.setup().roots[screen].root_visual;
    let depth_of = |vid: u32| {
        conn.setup().roots[screen]
            .allowed_depths
            .iter()
            .find(|d| d.visuals.iter().any(|v| v.visual_id == vid))
            .map(|d| d.depth)
    };
    // Guards are declared in acquisition order and dropped in reverse: timer slack, ticker,
    // GL context + GLX window, the proof window (cursor shown again), then the display.
    let d = Display::open(l).ok_or("cannot open the GLX display connection")?;
    let dpy = d.dpy;
    let (mut a, mut b) = (0, 0);
    // SAFETY: GLX queries on our open display.
    if unsafe { (l.gl.query_version)(dpy, &mut a, &mut b) } == 0 || (a, b) < (1, 3) {
        return Err("GLX 1.3 is not available".into());
    }
    // SAFETY: as above.
    let exts = cstring(unsafe { (l.gl.extensions)(dpy, screen as c_int) });
    // SAFETY: as above.
    let (fb, visual) = unsafe { choose_config(l, dpy, screen as c_int, root_visual) }.ok_or("no double-buffered GLX window configuration")?;
    let depth = depth_of(visual).ok_or("the GLX visual is not on this screen")?;
    let mut pw = proof::create_proof_window(conn, screen, &crtc, Some((visual, depth)))?;
    let win = pw.win;
    conn.map_window(win).map_err(|e| e.to_string())?;
    if cfg.hide_cursor {
        pw.hide_cursor();
    }
    conn.sync().map_err(|e| e.to_string())?;
    let map_deadline = mono_ns() + 1_000_000_000;
    while let Some(ev) = proof::wait_event(conn, Some(map_deadline))? {
        if matches!(ev, Event::MapNotify(m) if m.window == win) || matches!(ev, Event::Expose(e) if e.window == win) {
            break;
        }
    }
    ERRORS.store(0, Ordering::Relaxed);
    // SAFETY: `fb` is a window config of `dpy` and `win` was created with its visual.
    let glxwin = unsafe { (l.gl.create_window)(dpy, fb, Xid::from(win), null()) };
    let mut gc = GlContext::new(&d, fb, glxwin);
    // SAFETY: plain XSync on our display.
    unsafe { (l.x.sync)(dpy, 0) };
    if glxwin == 0 || ERRORS.load(Ordering::Relaxed) != 0 || !gc.make_current(None) {
        return Err("cannot make a GLX context current on the proof window".into());
    }
    let mut interval_ok = false;
    // SAFETY: the context is current; the swap-interval entry points are looked up by name and
    // called with their documented signatures.
    unsafe {
        let address = |n: &CStr| std::ptr::NonNull::new((l.gl.proc_address)(n.as_ptr()));
        if listed(&exts, "GLX_EXT_swap_control") {
            if let Some(p) = address(c"glXSwapIntervalEXT") {
                std::mem::transmute::<std::ptr::NonNull<libc::c_void>, SwapIntervalExt>(p)(dpy, glxwin, 1);
                interval_ok = true;
            }
        }
        if !interval_ok {
            for (ext, name) in [("GLX_MESA_swap_control", c"glXSwapIntervalMESA"), ("GLX_SGI_swap_control", c"glXSwapIntervalSGI")] {
                if listed(&exts, ext) {
                    if let Some(p) = address(name) {
                        interval_ok = std::mem::transmute::<std::ptr::NonNull<libc::c_void>, SwapIntervalInt>(p)(1) == 0;
                        if interval_ok {
                            break;
                        }
                    }
                }
            }
        }
    }
    let has_sync = listed(&exts, "GLX_SGI_video_sync");
    // B01: Query glXGetVideoSyncSGI on the proof thread directly after glFinish() so we never
    // lose a race against the ticker thread waking microseconds later.
    let get_sync: Option<GetVideoSync> = if has_sync {
        // SAFETY: the context is current; GLX_SGI_video_sync is advertised.
        unsafe {
            std::ptr::NonNull::new((l.gl.proc_address)(c"glXGetVideoSyncSGI".as_ptr()))
                .map(|p| std::mem::transmute::<std::ptr::NonNull<libc::c_void>, GetVideoSync>(p))
        }
    } else {
        None
    };
    let ticks = Arc::new(Ticks::default());
    let stop = Arc::new(AtomicBool::new(false));
    let _ticker = TickerThread {
        handle: has_sync
            .then(|| {
                let (s, t) = (Arc::clone(&stop), Arc::clone(&ticks));
                let scr = screen as c_int;
                std::thread::Builder::new().name("probe-vsync".into()).spawn(move || ticker(win, scr, visual, s, t)).ok()
            })
            .flatten(),
        stop,
    };
    let mut proof_unwrap = MscUnwrap::default();
    let wm_delete = pw.wm_delete_window;
    let _slack = TightTimerSlack::on();

    let period = crtc.period_ns;
    let mut stats = VblankStats::new(period);
    let mut measured = MeasuredPeriod::default();
    let mut opts = SceneOpts::new(crtc.w as i32, crtc.h as i32, cfg.scale);
    opts.sweep = cfg.sweep;
    if let Some(s) = cfg.step {
        opts.step = s.max(1);
    }
    // SAFETY: GL state calls with our context current.
    unsafe {
        (l.gl.viewport)(0, 0, crtc.w as c_int, crtc.h as c_int);
        (l.gl.disable)(GL_DITHER);
        (l.gl.enable)(GL_SCISSOR_TEST);
    }
    let t0 = mono_ns();
    let end_at = cfg.seconds.map(|s| t0 + (s.max(0.0) * 1e9) as u64);
    let mut ended = EndReason::Done;
    let mut frame = 0u64;
    let mut last: Option<u64> = None;
    let mut t_ref: Option<u64> = None;
    // The hardware ticker has delivered a real VBlank count.
    let mut hw_vblank = false;
    // Swaps in a row that returned at once (the driver ignores the swap interval).
    let mut fast_swaps = 0u32;
    let mut prev_done: Option<u64> = None;
    let mut last_progress = 0;
    let no_vblank = !interval_ok;
    if no_vblank {
        warnings.push(Warning::NoVblank);
        ended = EndReason::NoVblank;
        stats.zero_msc = true;
    }
    loop {
        if no_vblank {
            break;
        }
        if end_at.is_some_and(|e| mono_ns() >= e) {
            break;
        }
        let mut stop_now = false;
        while let Some(ev) = conn.poll_for_event().map_err(|e| e.to_string())? {
            match &ev {
                Event::KeyPress(k) if k.event == win && proof::is_escape(conn, &ev) => {
                    ended = EndReason::Escape;
                    stop_now = true;
                }
                Event::DestroyNotify(d) if d.window == win => {
                    ended = EndReason::Closed;
                    stop_now = true;
                }
                _ if proof::is_wm_delete(&ev, win, wm_delete) => {
                    ended = EndReason::Closed;
                    stop_now = true;
                }
                _ => {
                    // A resize, an unmap or an obscured window: incomplete.
                    if let Some(why) = proof::display_change(&ev, win, crtc.w, crtc.h) {
                        ended = why;
                        stop_now = true;
                    }
                }
            }
        }
        if stop_now {
            break;
        }
        let tau = last.map_or(1, |m| m + 1);
        opts.pointer = conn
            .query_pointer(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .filter(|p| p.same_screen)
            .map(|p| (i32::from(p.win_x), i32::from(p.win_y)));
        frame += 1;
        let h = crtc.h as c_int;
        let submit;
        // SAFETY: GL drawing with our context current on the GLX window.
        unsafe {
            for (r, c) in scene::scene(tau, &opts, &proof::stats_line(frame, &stats)) {
                (l.gl.scissor)(r.x, h - r.y - r.h, r.w, r.h);
                (l.gl.clear_color)(f32::from(c.0) / 255.0, f32::from(c.1) / 255.0, f32::from(c.2) / 255.0, 1.0);
                (l.gl.clear)(GL_COLOR_BUFFER_BIT);
            }
            submit = mono_ns();
            (l.gl.swap_buffers)(dpy, glxwin);
            (l.gl.finish)();
        }
        let done = mono_ns();
        // Vsync forced off: the swap does not wait for anything. Pace at the refresh instead of
        // spinning a core at 100 %.
        fast_swaps = if done.saturating_sub(submit) < 200_000 { fast_swaps.saturating_add(1) } else { 0 };
        if fast_swaps >= 8 {
            if let Some(p) = prev_done {
                let wait = period.saturating_sub(done.saturating_sub(p));
                if wait > 0 {
                    std::thread::sleep(std::time::Duration::from_nanos(wait));
                }
            }
        }
        prev_done = Some(mono_ns());
        let half_t = if period > 0 { period / 2 } else { 8_000_000 };
        let direct_sync = get_sync.and_then(|get| {
            let mut raw: c_uint = 0;
            // SAFETY: context is current on this thread.
            (unsafe { get(&mut raw) } == 0).then(|| {
                let msc = proof_unwrap.unwrap(raw);
                let ust = ticks.ust_for_raw(raw, done, half_t).unwrap_or(done);
                (msc, ust)
            })
        });
        match direct_sync.or_else(|| ticks.nearest(done, half_t)) {
            Some((msc, ust)) => {
                if !hw_vblank {
                    hw_vblank = true;
                    // The real counter starts now: frames paced on the estimate are not measured
                    // against it (their counter had another origin).
                    if stats.estimated > 0 {
                        stats = VblankStats::new(period);
                        measured = MeasuredPeriod::default();
                        last = None;
                    }
                }
                if ust > 0 {
                    measured.note(ust, msc);
                }
                let target = if last.is_none() { msc } else { tau };
                stats.on_complete(Completion { target_msc: target, msc, ust_ns: ust, submit_ns: submit, mode: Mode::Swap });
                last = Some(msc);
            }
            None => {
                // No hardware counter yet: the scene still advances on an estimate, which is
                // never measured or certified.
                let r = *t_ref.get_or_insert(done);
                stats.on_estimated();
                last = Some(1 + vblank::msc_estimate(done, r, period));
            }
        }
        let now = mono_ns();
        if now.saturating_sub(last_progress) >= 250_000_000 {
            last_progress = now;
            progress(&stats);
        }
    }
    let wall = mono_ns().saturating_sub(t0);
    // Paced on an estimate only: say why there is no proof.
    if !hw_vblank && stats.estimated > 0 && !warnings.contains(&Warning::NoVblank) {
        warnings.push(Warning::NoVblank);
    }
    drop(_slack);
    drop(_ticker);
    drop(gc);
    drop(pw);
    drop(d);
    progress(&stats);
    stats.finish_period(measured.period_ns());
    Ok(ProofOutcome {
        backend: BackendKind::Glx,
        stats,
        randr_period_ns: (period > 0).then_some(period),
        measured_period_ns: measured.period_ns(),
        crtc,
        ended,
        warnings,
        wall_ns: wall,
        display_stack,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libraries_and_handler_are_loaded_once() {
        // Either both calls see the same cached tables or the system has no libGL at all.
        match (load(), load()) {
            (Some(a), Some(b)) => assert!(std::ptr::eq(a, b)),
            (None, None) => {}
            _ => panic!("load() must be stable"),
        }
    }

    #[test]
    fn the_ticker_guard_stops_and_joins() {
        let stop = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        drop(TickerThread { stop: Arc::clone(&stop), handle: Some(handle) });
        assert!(stop.load(Ordering::Relaxed));
    }

    #[test]
    fn msc_unwrap_handles_32bit_wrap_and_ticks_nearest_avoids_race() {
        // B01: 32-bit MSC wrap u32::MAX -> 0 -> 1 must stay monotonic and never trip zero_msc.
        let mut u = MscUnwrap::default();
        assert_eq!(u.unwrap(u32::MAX - 1), u64::from(u32::MAX) - 1);
        assert_eq!(u.unwrap(u32::MAX), u64::from(u32::MAX));
        assert_eq!(u.unwrap(0), u64::from(u32::MAX) + 1);
        assert_eq!(u.unwrap(1), u64::from(u32::MAX) + 2);
        // Backwards 1-step jitter does not jump by 2^32.
        assert_eq!(u.unwrap(0), u64::from(u32::MAX) + 2);

        // Stuck-at-0 counter stays 0 so zero_msc still triggers.
        let mut z = MscUnwrap::default();
        assert_eq!(z.unwrap(0), 0);
        assert_eq!(z.unwrap(0), 0);

        // Dual-thread race: ticker stamps VBlank N 5 µs AFTER glFinish's `done`.
        let period = 6_944_444u64;
        let ticks = Ticks::default();
        ticks.push(99, 99, 1_000_000_000);
        ticks.push(100, 100, 1_000_000_000 + period + 5_000);
        let done = 1_000_000_000 + period;
        assert_eq!(ticks.nearest(done, period / 2), Some((100, done + 5_000)));
        assert_eq!(ticks.ust_for_raw(100, done, period / 2), Some(done + 5_000));
    }
}
