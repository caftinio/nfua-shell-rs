//! The probe window: tabs **Mouse Polling | Keyboard / Rapid Trigger | Frames & Skips | System**,
//! hard-pixel Arial, 90° corners, the same obsidian theme and layout as the Linux probe.
//!
//! Keys reach the probe as raw input only while its window is in the foreground, and are measured
//! only on the Keyboard tab: timings and a key class, never a key.
//!
//! Layout is in logical pixels at 100 %; every edge is snapped as `x0 = round(lx·s)`,
//! `x1 = round((lx+lw)·s)` and borders are `round(b·s).max(1)` with `s = dpi / 96`.

use std::cell::RefCell;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use nfua_probe_core::accel::MouseAccelState;
use nfua_probe_core::bench::{BenchCmd, BenchTone, Benchmark, Effect};
use nfua_probe_core::card::{self, Canvas, Rgb};
use nfua_probe_core::frames::{skips_word, ScanoutPath};
use nfua_probe_core::keyboard::{KeyClass, KeyClock, KeyStats};
use nfua_probe_core::strings::{error_summary, fmt_dec};
use nfua_probe_core::wheel::WheelDistance;
use nfua_probe_core::privacy::Scrubber;
use nfua_probe_core::stats::{ProbeStats, WAKEUP_LABELS};
use nfua_probe_core::summary::{ClockSource, DisplayStackKind, FrameSummary, Platform, ProbeSummary, SystemRow, Tone};
use nfua_probe_core::validate::{self, Validated, ValidateError};

use crate::devices::{self, qpc_ns, Mouse};
use crate::ffi::*;
use crate::frames::FrameStats;
use crate::gdi::Surface;
use crate::input::{InputState, KeySource};
use crate::input_thread::{InputThread, WM_APP_INPUT};
use crate::scroll::{Press, Scroll};
use crate::strings;
use crate::sysinfo::{self, SysInfo};

pub const WIN_W: f32 = 960.0;
pub const WIN_H: f32 = 680.0;
pub const STRIP_H: f32 = 36.0;
pub const BAR_W: f32 = 8.0;
pub const MSG_H: f32 = 26.0;
pub const TWO_COL_W: f32 = 954.0;
pub const ONE_COL_W: f32 = 620.0;
pub const MIN_W: f32 = ONE_COL_W + BAR_W;
pub const MIN_H: f32 = 360.0;
pub const RIGHT_X: f32 = 624.0;
pub use crate::layout::{BUTTON_PAD, COL_W, STRIP_BOX_H, STRIP_PAD};
pub const RESET_W: f32 = 120.0;
pub const KEY_W: f32 = 150.0;
pub use crate::layout::HEADLINE_W;
pub const LOGO_W: f32 = 18.0;
const WHEEL_STEP: f32 = 48.0;

pub const BG: Rgb = (0x10, 0x12, 0x16);
pub const PANEL: Rgb = (0x1a, 0x1d, 0x23);
pub const LINE: Rgb = (0x34, 0x39, 0x42);
pub const TEXT: Rgb = (0xec, 0xee, 0xf1);
pub const MUTED: Rgb = (0x9a, 0xa1, 0xac);
pub const ACCENT: Rgb = (0x38, 0xbd, 0xf8);
pub const GOOD: Rgb = (0x3d, 0xd6, 0x8c);
pub const WARN: Rgb = (0xf5, 0xb7, 0x2e);
pub const BAD: Rgb = (0xff, 0x4d, 0x4d);
const BTN_ON: Rgb = (0x1f, 0x4e, 0x66);
const START: Rgb = (0x0e, 0x5a, 0x7a);

pub const WM_APP_VALIDATED: u32 = WM_APP + 1;
const TIMER_ID: usize = 1;
const KBD_TIMER_ID: usize = 2;

/// Current DPI, readable while the window state is borrowed (WM_GETMINMAXINFO).
pub static DPI: AtomicU32 = AtomicU32::new(96);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Input,
    Keyboard,
    Frames,
    System,
}

/// `(tab, label, short label)` in their order.
pub const TABS: [(Tab, &str, &str); 4] = [
    (Tab::Input, "Mouse Polling", "Mouse"),
    (Tab::Keyboard, "Keyboard / Rapid Trigger", "Keyboard"),
    (Tab::Frames, "Frames & Skips", "Frames"),
    (Tab::System, "System", "System"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Tab(Tab),
    Reset,
    Export,
    Validate,
    /// `20s Benchmark` / `Cancel` / `Run again`.
    Bench,
    /// Back to the live view from a lock.
    Live,
    Pointer(Option<usize>),
    StartProof,
}

type PRect = (i32, i32, i32, i32);

/// Work that must run with the window state released (it pumps or sends messages).
pub enum After {
    None,
    Proof,
    SetPos(RECT),
    Capture(bool),
}

pub struct ProofResult {
    pub stats: FrameStats,
    /// The mode's exact rate (from the output's mode list), else the integer one.
    pub refresh_hz: f64,
    /// 10.0 s of real samples and no Esc or display change: the proof is complete.
    pub certified: bool,
    /// Cut short (Esc, close, timeout, resize, minimize, occlusion).
    pub stopped_early: bool,
    pub abort: Option<crate::d3d::Abort>,
}

impl ProofResult {
    /// The badge, the JSON and the card all read this one state.
    pub fn context(&self) -> nfua_probe_core::frames::ProofContext {
        self.stats.context(self.stopped_early)
    }

    /// The frame proof a card may carry: a complete one, and one without unknown gaps unless it
    /// already proved skips.
    pub fn card_worthy(&self) -> bool {
        self.certified && (self.stats.dropped == 0 || self.stats.missed > 0)
    }
}

/// Pending validation answers paired with the run generation each was started on.
type Answer = Arc<Mutex<Vec<(u64, Result<Validated, ValidateError>)>>>;

pub struct App {
    pub hwnd: HWND,
    pub lang: &'static str,
    pub dpi: u32,
    pub tab: Tab,
    /// The Raw Input thread; `stats`, `bench`, `choose`, `locked` and `last_packet` below are
    /// copies of its state, taken on the window's timer.
    input: InputThread,
    pub stats: ProbeStats,
    /// Live / 3 · 2 · 1 / 20 s recording / locked.
    pub bench: Benchmark,
    /// A mouse the user picked, else the first one that moved (`locked`).
    pub choose: Option<usize>,
    pub locked: Option<usize>,
    pub mice: Vec<Mouse>,
    surf: Option<Surface>,
    pub scroll: Scroll,
    /// Remainder accumulator for high-resolution wheel / Precision Touchpad sub-notch deltas.
    wheel_rem: i32,
    hits: Vec<(PRect, Action)>,
    drag: Option<i32>,
    pub message: Option<(String, bool)>,
    timer_on: bool,
    kbd_timer_on: bool,
    kbd_dirty: bool,
    proof_running: bool,
    last_packet: u64,
    /// Why raw input cannot be read, if it cannot.
    input_error: Option<String>,
    pub proof: Option<ProofResult>,
    pub proof_err: Option<String>,
    pub sys: SysInfo,
    /// nfuaos.org (or the loopback base of `--test-api-base`).
    base: String,
    /// The permalink of the numbers on screen, with the run generation it belongs to.
    pub validated: Option<(u64, Validated)>,
    /// The run generation a request is under way for.
    validating: Option<u64>,
    answer: Answer,
    /// Enhance Pointer Precision and pointer speed, read on start, tab switches, repaint ticks
    /// and every `WM_SETTINGCHANGE`.
    pub accel: MouseAccelState,
    /// Keyboard polling, taps and chatter (Keyboard tab, foreground only).
    pub keys: KeyStats,
    /// The keyboard being measured (the first that typed).
    kbd: KeySource,
    /// Keyboard raw input could not be registered.
    keys_error: Option<u32>,
    /// One wheel notch: the system's lines (or page) per notch, re-read on `WM_SETTINGCHANGE`.
    wheel: WheelDistance,
}

thread_local! {
    pub static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn snap(lx: f32, ly: f32, lw: f32, lh: f32, s: f32) -> PRect {
    card::snap(lx, ly, lw, lh, s)
}

fn fmt_count(n: u64, lang: &str) -> String {
    card::fmt_count(n, lang)
}

struct P<'a> {
    surf: &'a mut Surface,
    s: f32,
    oy: i32,
    bottom: f32,
    w: f32,
    stacked: bool,
    hits: &'a mut Vec<(PRect, Action)>,
}

impl P<'_> {
    /// The headline / chart width at x 20, fitted to the content width.
    fn hw(&self) -> f32 {
        crate::layout::fit_w(HEADLINE_W, 20.0, self.w)
    }

    /// The right column's width where it starts at `x`, fitted to the content width.
    fn cw(&self, x: f32) -> f32 {
        crate::layout::fit_w(COL_W, x, self.w)
    }

    fn px(&self, size: f32) -> u32 {
        (size * self.s).round().max(1.0) as u32
    }

    fn place(&self, lx: f32, ly: f32, lw: f32, lh: f32) -> PRect {
        let r = snap(lx, ly, lw, lh, self.s);
        (r.0, r.1 - self.oy, r.2, r.3)
    }

    fn rect(&mut self, lx: f32, ly: f32, lw: f32, lh: f32, c: Rgb) -> PRect {
        self.bottom = self.bottom.max(ly + lh);
        let r = self.place(lx, ly, lw, lh);
        self.surf.fill(r.0, r.1, r.2, r.3, c);
        r
    }

    fn frame(&mut self, lx: f32, ly: f32, lw: f32, lh: f32, c: Rgb) {
        let r = self.place(lx, ly, lw, lh);
        let b = card::border(1.0, self.s);
        self.surf.fill(r.0, r.1, r.2, b, c);
        self.surf.fill(r.0, r.1 + r.3 - b, r.2, b, c);
        self.surf.fill(r.0, r.1, b, r.3, c);
        self.surf.fill(r.0 + r.2 - b, r.1, b, r.3, c);
    }

    fn measure(&mut self, t: &str, size: f32, bold: bool) -> f32 {
        let px = self.px(size);
        self.surf.measure(t, px, bold) as f32 / self.s
    }

    /// Text with its top at logical `ly` (Arial ascent 0.905 em), no wider than `max_w`.
    #[allow(clippy::too_many_arguments)]
    fn text_clip(&mut self, lx: f32, ly: f32, max_w: f32, t: &str, size: f32, bold: bool, c: Rgb) -> f32 {
        let px = self.px(size);
        self.bottom = self.bottom.max(ly + size * 1.15);
        let x = (lx * self.s).round() as i32;
        let base = (ly * self.s).round() as i32 + (px as f32 * 0.905).round() as i32 - self.oy;
        let clip = ((lx + max_w) * self.s).floor().min(i32::MAX as f32) as i32;
        self.surf.draw(x, base, clip, t, px, bold, c) as f32 / self.s
    }

    fn text(&mut self, lx: f32, ly: f32, t: &str, size: f32, bold: bool, c: Rgb) -> f32 {
        self.text_clip(lx, ly, 100_000.0, t, size, bold, c)
    }

    fn text_right(&mut self, rx: f32, ly: f32, t: &str, size: f32, bold: bool, c: Rgb) {
        let w = self.measure(t, size, bold);
        self.text_clip(rx - w, ly, w + 1.0, t, size, bold, c);
    }

    fn fit(&mut self, t: &str, max_w: f32, size: f32, bold: bool) -> String {
        let px = self.px(size);
        let s = self.s;
        let surf = &mut *self.surf;
        card::fit_middle(t, max_w, &mut |x| surf.measure(x, px, bold) as f32 / s)
    }

    fn button(&mut self, lx: f32, ly: f32, lw: f32, label: &str, on: bool, a: Action) {
        let r = self.rect(lx, ly, lw, 26.0, if on { BTN_ON } else { PANEL });
        self.frame(lx, ly, lw, 26.0, if on { ACCENT } else { LINE });
        let label = self.fit(label, lw - BUTTON_PAD, 12.0, false);
        let tw = self.measure(&label, 12.0, false);
        self.text_clip(lx + ((lw - tw) / 2.0).max(6.0), ly + 5.0, lw - 12.0, &label, 12.0, false, TEXT);
        self.hits.push((r, a));
    }

    fn badge(&mut self, lx: f32, ly: f32, label: &str, c: Rgb) -> f32 {
        let bw = self.measure(label, 11.0, true) + 16.0;
        self.rect(lx, ly, bw, 20.0, PANEL);
        self.frame(lx, ly, bw, 20.0, c);
        self.text(lx + 8.0, ly + 3.0, label, 11.0, true, c);
        bw
    }

    fn logo(&mut self, lx: f32, ly: f32, lw: f32) {
        let r = self.place(lx, ly, lw, lw);
        for (x, y, side, c) in card::logo_cells(r.0, r.1, r.2.min(r.3)) {
            self.surf.fill(x, y, side, side, c);
        }
    }

    /// Label and bold value inside a column of width `col_w`; the value right-aligns at
    /// `x + align_w` unless it would hit the label, and is always fitted/clipped inside `col_w`.
    #[allow(clippy::too_many_arguments)]
    fn kv_col(&mut self, x: f32, y: f32, align_w: f32, col_w: f32, k: &str, v: &str, vc: Rgb) {
        let max_k = (col_w - 80.0).clamp(40.0, 175.0).max(KEY_W.min((col_w - 60.0).max(40.0)));
        let kw = self.text_clip(x, y, max_k, k, 12.0, false, MUTED);
        let vw = self.measure(v, 12.0, true);
        let align = align_w.min(col_w);
        if x + align - vw >= x + kw + 10.0 {
            self.text_right(x + align, y, v, 12.0, true, vc);
        } else {
            let room = (col_w - kw - 10.0).max(20.0);
            let fitted = self.fit(v, room, 12.0, true);
            self.text_clip(x + kw + 10.0, y, room, &fitted, 12.0, true, vc);
        }
    }

    /// Single-column label and bold value within the headline width.
    fn kv(&mut self, x: f32, y: f32, k: &str, v: &str, vc: Rgb) {
        let col_w = self.hw();
        self.kv_col(x, y, 270.0, col_w, k, v, vc);
    }

    /// Two-column grid label and bold value strictly clipped to `col_w`.
    fn kv_grid(&mut self, x: f32, y: f32, col_w: f32, k: &str, v: &str, vc: Rgb) {
        self.kv_col(x, y, col_w, col_w, k, v, vc);
    }

    fn wrap(&mut self, x: f32, mut y: f32, w: f32, t: &str, size: f32, c: Rgb) -> f32 {
        let mut line = String::new();
        // Spaces only: a no-break space keeps `20 000` on one line.
        for word in t.split(' ').filter(|w| !w.is_empty()) {
            let next = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
            if !line.is_empty() && self.measure(&next, size, false) > w {
                self.text_clip(x, y, w, &line, size, false, c);
                y += size + 5.0;
                line = word.to_string();
            } else {
                line = next;
            }
        }
        if !line.is_empty() {
            self.text_clip(x, y, w, &line, size, false, c);
            y += size + 5.0;
        }
        y
    }
}

fn tone_rgb(t: Tone) -> Rgb {
    match t {
        Tone::Good => GOOD,
        Tone::Warn => WARN,
        Tone::Bad => BAD,
    }
}

/// Flat is the good case, unreadable is muted.
fn accel_rgb(a: &MouseAccelState) -> Rgb {
    a.tone().map_or(MUTED, tone_rgb)
}

impl App {
    pub fn new(hwnd: HWND, lang: &'static str, dpi: u32, base: String, input: InputThread) -> Self {
        let mut app = Self {
            hwnd,
            lang,
            dpi,
            tab: Tab::Input,
            input,
            stats: ProbeStats::new(),
            bench: Benchmark::new(),
            choose: None,
            locked: None,
            mice: devices::list_mice(),
            surf: None,
            scroll: Scroll::default(),
            wheel_rem: 0,
            hits: Vec::new(),
            drag: None,
            message: None,
            timer_on: false,
            kbd_timer_on: false,
            kbd_dirty: false,
            proof_running: false,
            last_packet: 0,
            input_error: None,
            proof: None,
            proof_err: None,
            sys: sysinfo::collect(hwnd),
            base,
            validated: None,
            validating: None,
            answer: Arc::new(Mutex::new(Vec::new())),
            accel: sysinfo::mouse_accel(),
            keys: KeyStats::new(KeyClock::RawInputQpc),
            kbd: KeySource::default(),
            wheel: sysinfo::wheel_distance(),
            keys_error: devices::register_keyboard(hwnd).err(),
        };
        // A registration failure may have been posted before this state existed: show it now.
        app.pull();
        app.sync_wants_mouse();
        app
    }

    pub fn s(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    /// Copy the input thread's state for painting; a permalink of other numbers is dropped.
    fn pull(&mut self) {
        let err = {
            let st = self.input.shared.lock();
            self.stats = st.stats.clone();
            self.bench = st.bench;
            self.choose = st.choose;
            self.locked = st.locked;
            self.last_packet = st.last_packet;
            st.error.clone()
        };
        if self.validated.as_ref().is_some_and(|(g, _)| !crate::input::answer_belongs(*g, &self.bench)) {
            self.validated = None;
        }
        if err != self.input_error {
            if let Some(e) = &err {
                self.message = Some((error_summary(self.lang, e), true));
            }
            self.input_error = err;
        }
    }

    /// Change the input state (a command), then copy it.
    fn with_input<R>(&mut self, f: impl FnOnce(&mut InputState) -> R) -> R {
        let r = f(&mut self.input.shared.lock());
        self.pull();
        r
    }

    /// Repaint 10 times a second while packets flow or a run counts.
    fn ensure_timer(&mut self) {
        if !self.timer_on {
            // SAFETY: our window.
            unsafe { SetTimer(self.hwnd, TIMER_ID, 100, null()) };
            self.timer_on = true;
            self.input.shared.ui_ticking.store(true, Ordering::Release);
        }
    }

    fn stop_timer(&mut self) {
        if self.timer_on {
            // SAFETY: our timer.
            unsafe { KillTimer(self.hwnd, TIMER_ID) };
            self.timer_on = false;
            self.input.shared.ui_ticking.store(false, Ordering::Release);
        }
    }

    fn stop_kbd_timer(&mut self) {
        self.kbd_dirty = false;
        if self.kbd_timer_on {
            // SAFETY: our timer.
            unsafe { KillTimer(self.hwnd, KBD_TIMER_ID) };
            self.kbd_timer_on = false;
        }
    }

    /// Tell the Raw Input thread whether the UI currently needs mouse wakeup notifications.
    fn sync_wants_mouse(&self) {
        let wants = self.tab == Tab::Input || self.bench.running();
        self.input.shared.ui_wants_mouse.store(wants, Ordering::Release);
    }

    fn is_validating(&self) -> bool {
        self.validating == Some(self.bench.run_gen())
    }

    fn t(&self, en: &'static str) -> &'static str {
        strings::tr(self.lang, en)
    }

    /// What the frames go through.
    pub fn stack(&self) -> DisplayStackKind {
        match &self.proof {
            Some(p) if p.certified && p.stats.direct() => DisplayStackKind::WindowsFlipDirect,
            _ if !self.sys.dwm => DisplayStackKind::WindowsFlipDirect,
            _ => DisplayStackKind::WindowsDwm,
        }
    }

    fn mouse_name(&self) -> String {
        let id = self.choose.or(self.locked);
        let raw = id.and_then(|h| self.mice.iter().find(|m| m.handle == h)).map(|m| m.name.as_str()).unwrap_or("");
        crate::names::ascii_or_fallback(raw, "Mouse")
    }

    /// The card / validation summary of the current run, scrubbed.
    pub fn summary(&self) -> ProbeSummary {
        let mut sum = ProbeSummary::new(Platform::Windows, ClockSource::Win32RawInputQpcUs);
        sum.os_name = self.sys.os.clone();
        sum.kernel = self.sys.kernel.clone();
        sum.display_stack = Some(self.stack());
        sum.cpu = self.sys.cpu.clone();
        sum.gpu = crate::names::ascii_or_fallback(&self.sys.gpu, "Basic Display Adapter");
        sum.monitor = self.sys.monitor(nfua_probe_core::strings::tr(self.lang, "Hz"));
        sum.mouse = self.mouse_name();
        sum.scheduler = self.sys.power_plan.clone();
        sum.timer_res_us = self.sys.timer.map(|t| f64::from(t.0) / 10.0);
        sum.input = self.stats.numbers(qpc_ns().max(self.stats.last_ns));
        // A finished 20 s run submits its elapsed time.
        sum.input.run_s = self.bench.run_elapsed_s();
        // Only a complete proof (10 s of real samples, no Esc or display change) that satisfies
        // every validator schema bound is attached to the payload.
        if let Some(p) = self.proof.as_ref().filter(|p| p.card_worthy()) {
            let st = &p.stats;
            let fs = FrameSummary {
                refresh_hz: p.refresh_hz,
                measured_hz: st.measured_period_ns().map_or(0.0, |v| 1e9 / v),
                frame_count: st.frames,
                dropped_frames: st.missed,
                p99_frametime_ms: st.frametime_us(0.99).map(|v| v / 1000.0),
                sync_mode: if st.direct() { "DXGI · INDEPENDENT FLIP".into() } else { "DXGI · FLIP_DISCARD".into() },
            };
            if crate::frames::frame_summary_valid(&fs) {
                sum.frames = Some(fs);
            }
        }
        let ms = nfua_probe_core::strings::tr(self.lang, "ms");
        sum.system_rows = vec![
            SystemRow { key: "Timer resolution", value: self.sys.timer_ms().map_or(String::new(), |v| format!("{} {ms}", fmt_dec(self.lang, v, 2))) },
            SystemRow { key: "Power plan", value: self.sys.power_plan.clone() },
            SystemRow { key: "Logical cores", value: self.sys.cores.to_string() },
        ];
        sum.mouse_accel = Some(self.accel.clone());
        sum.validated_id = self.validated.as_ref().filter(|(g, _)| crate::input::answer_belongs(*g, &self.bench)).map(|(_, v)| v.id.clone());
        Scrubber::from_env().scrub_summary(&mut sum);
        sum
    }

    fn invalidate(&self) {
        // SAFETY: our window.
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    // -----------------------------------------------------------------------------------------
    // Painting
    // -----------------------------------------------------------------------------------------

    pub fn paint(&mut self, dst: HDC) {
        let mut rc = RECT::default();
        // SAFETY: our window.
        unsafe { GetClientRect(self.hwnd, &mut rc) };
        let (vw, vh) = ((rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1));
        if self.surf.as_ref().is_none_or(|s| s.w != vw || s.h != vh) {
            self.surf = Surface::new(vw, vh);
        }
        let Some(mut surf) = self.surf.take() else { return };
        self.render(&mut surf, vw, vh);
        surf.blit(dst, vw, vh);
        self.surf = Some(surf);
    }

    fn render(&mut self, surf: &mut Surface, vw: i32, vh: i32) {
        let s = self.s();
        let view_lw = vw as f32 / s;
        let stacked = view_lw < TWO_COL_W;
        let top = (STRIP_H * s).round() as i32;
        let msg_lh = if self.message.is_some() { MSG_H } else { 0.0 };
        let msg_h_px = if self.message.is_some() { (MSG_H * s).round() as i32 } else { 0 };
        for pass in 0..2 {
            let mut hits = Vec::new();
            surf.clear(BG);
            // The real room after the scroll bar: a narrow window (a small high-DPI display) fits
            // its charts and columns into it ([`P::hw`], [`P::cw`]) instead of being cropped.
            let lay_w = crate::layout::content_w(view_lw, BAR_W, self.scroll.has_bar());
            let bottom = {
                let mut p = P { surf, s, oy: self.scroll.y, bottom: STRIP_H, w: lay_w, stacked, hits: &mut hits };
                match self.tab {
                    Tab::Input => self.input_tab(&mut p),
                    Tab::Keyboard => self.keyboard_tab(&mut p),
                    Tab::Frames => self.frames_tab(&mut p),
                    Tab::System => self.system_tab(&mut p),
                }
                p.bottom
            };
            let mut sc = Scroll {
                content_h: ((bottom + 16.0 + msg_lh) * s).round() as i32 - top,
                view_w: vw,
                view_h: vh,
                top,
                bar: card::border(BAR_W, s),
                ..self.scroll
            };
            let had_bar = self.scroll.has_bar();
            let moved = sc.clamp();
            self.scroll = sc;
            if pass == 0 && (moved || had_bar != sc.has_bar()) {
                continue;
            }
            // Hits only where the content shows (never under the strip or bottom message bar).
            let aw = sc.avail_w();
            let content_bottom = (vh - msg_h_px).max(top);
            self.hits = hits
                .into_iter()
                .filter_map(|(r, a)| {
                    let y0 = r.1.max(top);
                    let y1 = (r.1 + r.3).min(content_bottom);
                    let x1 = (r.0 + r.2).min(aw);
                    (y1 > y0 && x1 > r.0).then_some(((r.0, y0, x1 - r.0, y1 - y0), a))
                })
                .collect();
            break;
        }
        // Pinned: strip, message line, scroll bar.
        let mut strip_hits = Vec::new();
        {
            let mut p = P { surf, s, oy: 0, bottom: 0.0, w: view_lw, stacked, hits: &mut strip_hits };
            self.strip(&mut p, view_lw);
            let aw = self.scroll.avail_w() as f32 / s;
            let ah = vh as f32 / s;
            if let Some((msg, err)) = &self.message {
                p.rect(0.0, ah - MSG_H, aw, MSG_H, PANEL);
                p.text_clip(14.0, ah - MSG_H + 5.0, aw - 28.0, msg, 12.0, false, if *err { BAD } else { GOOD });
            }
            if let Some((track, thumb)) = self.scroll.bar_rects() {
                p.surf.fill(track.0, track.1, track.2, track.3, PANEL);
                p.surf.fill(thumb.0, thumb.1, thumb.2, thumb.3, MUTED);
            }
        }
        self.hits.extend(strip_hits);
    }

    fn strip(&self, p: &mut P<'_>, view_lw: f32) {
        p.rect(0.0, 0.0, view_lw, STRIP_H, PANEL);
        let (dy, dh) = card::divider(STRIP_H, p.s);
        p.surf.fill(0, dy, (view_lw * p.s).round() as i32, dh, LINE);
        // The full labels, or the short ones when the full row does not fit this view.
        let full: f32 = 12.0 + TABS.iter().map(|(_, en, _)| p.measure(self.t(en), 13.0, true) * 1.2 + 32.0).sum::<f32>();
        let short = full > view_lw - 8.0;
        let mut x = 12.0;
        for (tab, en, sh) in TABS {
            let label = self.t(if short { sh } else { en });
            let w = p.measure(label, 13.0, true) * 1.2 + 28.0;
            let on = self.tab == tab;
            let r = p.rect(x, 4.0, w, 32.0, if on { BG } else { PANEL });
            if on {
                p.rect(x, 4.0, w, 2.0, ACCENT);
            }
            p.text(x + 14.0, 12.0, label, 13.0, true, if on { TEXT } else { MUTED });
            p.hits.push((r, Action::Tab(tab)));
            x += w + 4.0;
        }
        let title = self.t("NFUA Latency Probe");
        let title_x = view_lw - 14.0 - p.measure(title, 12.0, false);
        let logo_x = title_x - 6.0 - LOGO_W;
        if logo_x >= x + 8.0 {
            p.logo(logo_x, 9.0, LOGO_W);
            p.text(title_x, 11.0, title, 12.0, false, MUTED);
        }
    }

    fn input_tab(&self, p: &mut P<'_>) {
        let lang = self.lang;
        let now = qpc_ns().max(self.stats.last_ns);
        let n = self.stats.numbers(now);
        // Moving: the live rate. Frozen: the rate the run sustained (what the card submits).
        let live = self.stats.rate.live_hz(now);
        let hz = if self.bench.frozen() || live <= 0.0 { n.polling_hz } else { live };
        let w = p.text(20.0, 52.0, &format!("{hz:.0} {}", self.t("Hz")), 28.0, true, TEXT);
        if let Some(tier) = n.polling_tier_hz {
            p.text(28.0 + w, 66.0, &self.t("{0} Hz tier").replace("{0}", &tier.to_string()), 13.0, false, MUTED);
        }
        // Clock, display stack and acceleration pills; the last one goes under the others when
        // the row is too narrow for it in this language.
        let source = self.t("Raw Input · QPC µs");
        let stack = self.stack();
        let label = match stack {
            DisplayStackKind::WindowsFlipDirect => self.t("Windows · Flip Direct"),
            _ => self.t("Windows · Composited"),
        };
        let accel = format!("{} · {}", self.t("Accel"), self.accel.text(lang));
        let mut pill_w = |l: &str| (p.measure(l, 11.0, true)).ceil() + 1.0 + 16.0;
        let (at, dy) = crate::layout::pill_row([pill_w(source), pill_w(label), pill_w(&accel)], p.hw());
        p.badge(at[0].0, at[0].1, source, GOOD);
        p.badge(at[1].0, at[1].1, label, tone_rgb(stack.tone()));
        p.badge(at[2].0, at[2].1, &accel, accel_rgb(&self.accel));
        let miss_c = if n.missing == 0 { GOOD } else { BAD };
        let tier = n.polling_tier_hz.map_or("—".into(), |t| format!("{t} {}", self.t("Hz")));
        let headline = format!(
            "{} {} {} {} ({tier}, {} {} {})",
            fmt_count(n.missing, lang),
            self.t("missing in"),
            fmt_count(n.packets + n.missing, lang),
            self.t("reports"),
            fmt_dec(lang, n.sustained_s, 1),
            self.t("s"),
            self.t("Sustained motion").to_lowercase()
        );
        p.text_clip(20.0, 124.0 + dy, p.hw(), &headline, 13.0, true, miss_c);
        let us = self.t("µs");
        let num = |v: Option<u64>| v.map_or("—".to_string(), |v| v.to_string());
        let rows: [(&str, String, Rgb); 8] = [
            (self.t("Packets"), fmt_count(n.packets, lang), TEXT),
            (self.t("Missing"), format!("{} ({} %)", fmt_count(n.missing, lang), fmt_dec(lang, n.miss_rate * 100.0, 4)), miss_c),
            (self.t("Overflow"), fmt_count(n.overflow, lang), if n.overflow == 0 { TEXT } else { WARN }),
            ("p50 / p99 / p99.9", format!("{} / {} / {} {us}", num(n.p50_us), num(n.p99_us), num(n.p999_us)), TEXT),
            (self.t("Jitter σ"), n.jitter_sigma_us.map_or("—".into(), |v| format!("{} {us}", fmt_dec(lang, v, 1))), TEXT),
            (self.t("Stability"), n.stability.map_or("—".into(), |v| format!("{} %", fmt_dec(lang, v * 100.0, 2))), TEXT),
            (self.t("Max interval"), self.stats.intervals.max().map_or("—".into(), |v| format!("{v} {us}")), TEXT),
            (self.t("Events per wakeup"), n.events_per_wakeup.map_or("—".into(), |v| fmt_dec(lang, v, 2)), TEXT),
        ];
        let col_w = ((p.hw() - 20.0) / 2.0).clamp(120.0, 280.0);
        let col_step = col_w + 20.0;
        for (i, (k, v, c)) in rows.iter().enumerate() {
            p.kv_grid(20.0 + (i % 2) as f32 * col_step, 150.0 + dy + (i / 2) as f32 * 20.0, col_w, k, v, *c);
        }
        // Report intervals over 0..4·T, one bucket range per physical column, log height.
        let (hx, hy, hw, hh) = (20.0, 256.0 + dy, p.hw(), 170.0);
        p.text(hx, hy - 18.0, self.t("Report intervals"), 12.0, true, TEXT);
        let r = p.rect(hx, hy, hw, hh, PANEL);
        p.frame(hx, hy, hw, hh, LINE);
        let target = n.target_us.max(1) as usize;
        let range = target * 4;
        let b = card::border(1.0, p.s);
        let (x0, y0, w, h) = (r.0 + b, r.1 + b, r.2 - 2 * b, r.3 - 2 * b);
        if w > 1 && h > 1 {
            let cols: Vec<u64> = (0..w as usize)
                .map(|c| {
                    let a = c * range / w as usize;
                    let z = ((c + 1) * range / w as usize).max(a + 1);
                    self.stats.intervals.count_range(a, z)
                })
                .collect();
            let max = cols.iter().copied().max().unwrap_or(0).max(1);
            let tx = x0 + (target as i64 * i64::from(w) / range as i64) as i32;
            p.surf.fill(tx, y0, b, h, LINE);
            for (c, &v) in cols.iter().enumerate() {
                if v == 0 {
                    continue;
                }
                let f = (v as f64).ln_1p() / (max as f64).ln_1p();
                let bh = ((f * f64::from(h - 2)).round() as i32).max(1);
                let us_at = c * range / w as usize;
                let colour = if us_at.abs_diff(target) <= target / 8 { GOOD } else if us_at > target * 3 / 2 { BAD } else { ACCENT };
                p.surf.fill(x0 + c as i32, y0 + h - bh, 1, bh, colour);
            }
        }
        p.text(hx + 4.0, hy + hh + 4.0, "0", 10.0, false, MUTED);
        p.text_right(hx + hw * 0.25 + 30.0, hy + hh + 4.0, &format!("T = {target} {us}"), 10.0, false, TEXT);
        p.text_right(hx + hw - 2.0, hy + hh + 4.0, &format!("{range} {us}"), 10.0, false, MUTED);
        // Events per wakeup in eight bins.
        let (ex, ey, ew, eh) = (20.0, 470.0 + dy, p.hw(), 70.0);
        p.text(ex, ey - 18.0, self.t("Events per wakeup"), 12.0, true, TEXT);
        p.rect(ex, ey, ew, eh, PANEL);
        let maxb = n.wakeup_bins.iter().copied().max().unwrap_or(0).max(1);
        let cw = ew / 8.0;
        for (i, &c) in n.wakeup_bins.iter().enumerate() {
            if c > 0 {
                let bh = (eh - 4.0) * (c as f32 / maxb as f32).sqrt();
                p.rect(ex + i as f32 * cw + 6.0, ey + eh - bh, cw - 12.0, bh, if i == 0 { GOOD } else { ACCENT });
            }
            let lw = p.measure(WAKEUP_LABELS[i], 10.0, false);
            p.text(ex + i as f32 * cw + (cw - lw) / 2.0, ey + eh + 4.0, WAKEUP_LABELS[i], 10.0, false, MUTED);
        }
        self.input_right(p, ey + eh);
    }

    fn input_right(&self, p: &mut P<'_>, charts_end: f32) {
        let (rx, top) = if p.stacked { (20.0, charts_end + 34.0) } else { (RIGHT_X, 52.0) };
        let cw = p.cw(rx);
        p.text(rx, top, self.t("Pointers"), 13.0, true, TEXT);
        let mut y = top + 22.0;
        p.button(rx, y, cw, self.t("Auto (first that moves)"), self.choose.is_none(), Action::Pointer(None));
        y += 30.0;
        for m in self.mice.iter().take(6) {
            let on = self.choose == Some(m.handle) || (self.choose.is_none() && self.locked == Some(m.handle));
            p.button(rx, y, cw, &m.name, on, Action::Pointer(Some(m.handle)));
            y += 30.0;
        }
        y = y.max(top + 278.0);
        let motion = self.stats.miss.motion_per_report();
        let sustained = self.stats.miss.sustained();
        p.text(rx, y, self.t("Sustained motion"), 12.0, true, TEXT);
        p.rect(rx, y + 20.0, cw, 12.0, PANEL);
        p.rect(rx, y + 20.0, cw * (motion / 8.0).clamp(0.0, 1.0) as f32, 12.0, if sustained { GOOD } else { WARN });
        p.rect(rx + cw * 0.25, y + 18.0, 1.0, 16.0, TEXT);
        let hint = if self.stats.packets == 0 {
            self.t("Move the mouse in fast circles.")
        } else if sustained {
            self.t("Sustained motion")
        } else {
            self.t("Keep circling faster")
        };
        p.text(rx, y + 38.0, hint, 11.0, false, MUTED);
        // The 20 s benchmark: its button(s) and status strip.
        let yb = y + 66.0;
        let primary = self.bench.primary_label(self.lang);
        let prominent = !self.bench.running();
        if let Some(live) = self.bench.live_label(self.lang) {
            let half_w = ((cw - 10.0) / 2.0).max(20.0);
            p.button(rx, yb, half_w, primary, prominent, Action::Bench);
            p.button(rx + cw - half_w, yb, half_w, live, false, Action::Live);
        } else {
            p.button(rx, yb, cw, primary, prominent, Action::Bench);
        }
        let now = qpc_ns();
        let view = self.bench.view(now, self.stats.packets, self.lang);
        let tone = match view.tone {
            BenchTone::Muted => LINE,
            BenchTone::Countdown => WARN,
            BenchTone::Recording => ACCENT,
            BenchTone::Locked => GOOD,
            BenchTone::Bad => BAD,
        };
        let sy = yb + 34.0;
        p.rect(rx, sy, cw, STRIP_BOX_H, PANEL);
        if let Some(f) = view.progress {
            p.rect(rx + 1.0, sy + STRIP_BOX_H - 4.0, (cw - 2.0) * f.clamp(0.0, 1.0) as f32, 3.0, tone);
        }
        p.frame(rx, sy, cw, STRIP_BOX_H, tone);
        let title_c = if view.tone == BenchTone::Muted { TEXT } else { tone };
        p.text_clip(rx + 8.0, sy + 5.0, cw - STRIP_PAD, &view.title, 11.0, true, title_c);
        let detail_c = if view.tone == BenchTone::Muted { MUTED } else { TEXT };
        p.text_clip(rx + 8.0, sy + 21.0, cw - STRIP_PAD, &view.detail, 11.0, false, detail_c);
        let yb = sy + STRIP_BOX_H + 8.0;
        let reset_w = (cw * (RESET_W / COL_W)).clamp(40.0, RESET_W);
        let export_w = (cw - reset_w - 10.0).max(40.0);
        p.button(rx, yb, reset_w, self.t("Reset"), false, Action::Reset);
        p.button(rx + reset_w + 10.0, yb, export_w, self.t("Export proof card"), false, Action::Export);
        let validating = self.is_validating();
        let vlabel = if validating { self.t("Validating…") } else { self.t("Validate online") };
        p.button(rx, yb + 34.0, cw, vlabel, validating || self.bench.complete(), Action::Validate);
        // Validation readiness, live: what the run still needs (5 s and 20 000 reports).
        let mut ny = yb + 68.0;
        if let Some((line, c)) = self.readiness() {
            ny = p.wrap(rx, ny, cw, &line, 11.0, c) + 4.0;
        }
        p.wrap(rx, ny, cw, self.t("Raw input is read on its own high-priority thread. All packets of one wakeup share its QueryPerformanceCounter receipt stamp: a batch is one interval, never lost reports."), 10.0, MUTED);
    }

    /// The line under `Validate online`: amber with what is missing, green when ready, nothing
    /// once validated or while a request runs.
    fn readiness(&self) -> Option<(String, Rgb)> {
        if self.validated.is_some() || self.is_validating() || self.bench.running() {
            return None;
        }
        let n = self.stats.numbers(qpc_ns().max(self.stats.last_ns));
        Some(match validate::readiness(&n, false, &self.base) {
            Ok(()) => (validate::ready_message(self.lang).to_string(), GOOD),
            Err(nr) => (nr.message(self.lang), WARN),
        })
    }

    fn keyboard_tab(&self, p: &mut P<'_>) {
        let k = &self.keys;
        let ms = self.t("ms");
        let lang = self.lang;
        let fmt_ms = |ns: u64, dec: usize| format!("{} {ms}", fmt_dec(lang, ns as f64 / 1e6, dec));
        // Raw input is stamped on receipt: queued dispatch can squeeze two reports together, so
        // the headline is how often keys reached the window, never a USB rate bound.
        let cadence = k.cadence_hz();
        let rate = match cadence {
            Some(c) => format!("≈ {c:.0} {}", self.t("Hz")),
            None => format!("— {}", self.t("Hz")),
        };
        let w = p.text(20.0, 52.0, &rate, 28.0, true, if cadence.is_some() { WARN } else { MUTED });
        let note = if k.min_delta_ns.is_some() { self.t("delivery cadence on receipt: no USB rate") } else { self.t("Roll two keys or mash to start.") };
        p.text_clip(28.0 + w, 66.0, (p.hw() - 8.0 - w).max(0.0), note, 13.0, false, MUTED);
        let bw = p.badge(20.0, 96.0, self.t("Raw Input · QPC µs"), WARN);
        p.badge(28.0 + bw, 96.0, self.t("Foreground only"), GOOD);
        let suspected = k.suspected_chatter();
        let extra = if suspected > 0 { format!(" · {} {}", fmt_count(suspected, self.lang), self.t("suspected")) } else { String::new() };
        let (chatter, cc) = match k.chatter_min_ns {
            Some(m) if k.chatter > 0 => (format!("{} ({} {}){extra}", fmt_count(k.chatter, self.lang), self.t("min"), fmt_ms(m, 2)), BAD),
            _ if suspected > 0 => (format!("0{extra}"), WARN),
            _ => ("0".to_string(), if k.events > 0 { GOOD } else { TEXT }),
        };
        let rows: [(&str, String, Rgb); 6] = [
            (self.t("Min receipt delta"), k.min_delta_ns.map_or("—".into(), |d| format!("{} {} · {}", (d + 500) / 1000, self.t("µs"), fmt_ms(d, 3))), ACCENT),
            (self.t("Fastest tap"), k.fastest_tap_ns().map_or("—".into(), |d| fmt_ms(d, 1)), ACCENT),
            (self.t("Mean tap"), k.mean_tap_ns().map_or("—".into(), |d| fmt_ms(d, 1)), TEXT),
            (self.t("Chatter < 5 ms"), chatter, cc),
            (self.t("Key events"), fmt_count(k.events, self.lang), TEXT),
            (self.t("Taps"), fmt_count(k.taps, self.lang), TEXT),
        ];
        let col_w = ((p.hw() - 20.0) / 2.0).clamp(120.0, 280.0);
        let col_step = col_w + 20.0;
        for (i, (key, v, c)) in rows.iter().enumerate() {
            p.kv_grid(20.0 + (i % 2) as f32 * col_step, 130.0 + (i / 2) as f32 * 20.0, col_w, key, v, *c);
        }
        let mut y = 206.0;
        if let Some(e) = self.keys_error {
            p.text_clip(20.0, y, p.hw(), &format!("{}: {e}", self.t("Keyboard raw input is not available")), 12.0, false, BAD);
            y += 22.0;
        }
        p.text(20.0, y, self.t("Recent keys"), 12.0, true, TEXT);
        y += 20.0;
        if k.log.is_empty() {
            p.text(20.0, y, self.t("No keys yet."), 11.0, false, MUTED);
            y += 16.0;
        }
        for e in k.log.iter().rev().take(10) {
            let c = if e.chatter {
                BAD
            } else if e.suspect {
                WARN
            } else {
                TEXT
            };
            p.text(20.0, y, &format!("{} {}", if e.down { "↓" } else { "↑" }, self.t(e.class.label())), 11.0, true, c);
            let delta = match e.delta_ns {
                Some(d) => format!("+{} {ms}", fmt_dec(lang, d as f64 / 1e6, 3)),
                None if e.same_report => self.t("same report").to_string(),
                None if e.ambiguous => self.t("same batch?").to_string(),
                None => "—".into(),
            };
            p.text_clip(110.0, y, 120.0, &delta, 11.0, false, MUTED);
            if let Some(t) = e.tap_ns {
                p.text_clip(240.0, y, 170.0, &format!("{} {}", self.t("tap"), fmt_ms(t, 1)), 11.0, false, c);
            }
            if e.chatter {
                p.text(420.0, y, self.t("CHATTER"), 11.0, true, BAD);
            } else if e.suspect {
                p.text(420.0, y, self.t("SUSPECTED"), 11.0, true, WARN);
            }
            y += 16.0;
        }
        let (rx, mut ry) = if p.stacked { (20.0, y + 24.0) } else { (RIGHT_X, 52.0) };
        p.text(rx, ry, self.t("How to test"), 12.0, true, TEXT);
        ry += 20.0;
        for tip in [
            self.t("Poll rate: roll two keys (or mash). The shortest gap between two reports is one poll period."),
            self.t("Rapid Trigger: tap one key as fast as you can. The fastest press → release is the switch's reset speed."),
            self.t("Chatter: a re-press or a tap under 5 ms on one key is switch bounce."),
        ] {
            ry = p.wrap(rx, ry, p.cw(rx), tip, 11.0, MUTED) + 4.0;
        }
        p.button(rx, ry + 8.0, RESET_W.min(p.cw(rx)), self.t("Reset"), false, Action::Reset);
        p.wrap(rx, ry + 44.0, p.cw(rx), self.t("Only timings and a key class (KEY, MOD, FN, NAV) are kept, and only while this tab has the focus. No key is ever recorded or exported."), 10.0, MUTED);
    }

    fn frames_tab(&self, p: &mut P<'_>) {
        let hz_word = self.t("Hz");
        p.text(20.0, 52.0, self.t("Monitor"), 13.0, true, TEXT);
        let mon = self.sys.monitor(hz_word);
        p.kv(20.0, 76.0, self.t("Monitor"), if mon.is_empty() { "—" } else { &mon }, TEXT);
        let gpu = p.fit(if self.sys.gpu.is_empty() { "—" } else { &self.sys.gpu }, 300.0, 12.0, true);
        p.kv(20.0, 96.0, self.t("Adapter"), &gpu, TEXT);
        let (ox, oy) = (20.0, 128.0);
        let r = p.rect(ox, oy, p.cw(ox), 40.0, START);
        p.frame(ox, oy, p.cw(ox), 40.0, ACCENT);
        let label = self.t("Start proof");
        let tw = p.measure(label, 15.0, true);
        p.text(ox + (p.cw(ox) - tw) / 2.0, oy + 10.0, label, 15.0, true, TEXT);
        p.hits.push((r, Action::StartProof));
        p.text(ox, oy + 48.0, self.t("Esc exits the proof."), 11.0, false, MUTED);
        let ry = p.wrap(ox, oy + 66.0, p.hw(), self.t("A borderless fullscreen flip-model swap chain presents every refresh for 10 s."), 11.0, MUTED) + 18.0;
        p.text(20.0, ry, self.t("Result"), 13.0, true, TEXT);
        if let Some(e) = &self.proof_err {
            p.wrap(20.0, ry + 24.0, p.hw(), &format!("{}: {}", self.t("The proof could not run"), error_summary(self.lang, e)), 12.0, BAD);
            return;
        }
        let Some(res) = &self.proof else {
            p.text(20.0, ry + 24.0, self.t("No proof yet."), 12.0, false, MUTED);
            return;
        };
        let st = &res.stats;
        // Confirmed skips are missed VBlanks; a disjoint statistics window is an unknown gap.
        let skips = st.missed;
        let (verdict, vc) = if skips > 0 {
            (format!("{skips} {}", skips_word(self.lang, skips).to_lowercase()), BAD)
        } else if !res.certified {
            let why = res.abort.map_or(self.t("needs 10 s without Esc"), |a| self.t(a.reason()));
            (format!("{}: {why}", self.t("Incomplete")), WARN)
        } else if st.zero_skip(res.stopped_early) {
            (self.t("ZERO SKIP").to_string(), GOOD)
        } else {
            (self.t("Unverified: the statistics lost track").to_string(), WARN)
        };
        p.text_clip(20.0, ry + 22.0, p.hw(), &verdict, 24.0, true, vc);
        let (ty, th, tw) = (ry + 62.0, 62.0, 120.0);
        for (i, (label, v, bad)) in [(self.t("MISS"), st.missed, BAD), (self.t("LATE"), st.late, BAD), (self.t("GAPS"), st.dropped, WARN)].into_iter().enumerate() {
            let tx = 20.0 + i as f32 * (tw + 8.0);
            let c = if v == 0 { GOOD } else { bad };
            p.rect(tx, ty, tw, th, PANEL);
            p.frame(tx, ty, tw, th, c);
            let num = v.to_string();
            let nw = p.measure(&num, 20.0, true);
            p.text(tx + (tw - nw) / 2.0, ty + 8.0, &num, 20.0, true, c);
            let lw = p.measure(label, 10.0, true);
            p.text(tx + (tw - lw) / 2.0, ty + 41.0, label, 10.0, true, MUTED);
        }
        let us = self.t("µs");
        let lang = self.lang;
        let measured = st.measured_period_ns().map_or("—".into(), |v| format!("{} {hz_word} ({} {})", fmt_dec(lang, 1e9 / v, 3), self.t("mode"), fmt_dec(lang, res.refresh_hz, 3)));
        let mode = if st.direct > 0 || st.composed > 0 {
            if st.direct() {
                self.t("Independent flip")
            } else {
                self.t("Composed by the desktop compositor")
            }
        } else {
            "—"
        };
        let rows = [
            (self.t("Measured"), measured),
            (self.t("Drift σ"), format!("{} {us}", fmt_dec(lang, st.drift_sigma_ns() / 1000.0, 1))),
            (self.t("p99 frame time"), st.frametime_us(0.99).map_or("—".into(), |v| format!("{} {}", fmt_dec(lang, v / 1000.0, 2), self.t("ms")))),
            (self.t("Presentation"), mode.to_string()),
            (self.t("Frames"), fmt_count(st.frames, self.lang)),
        ];
        let mut yy = ty + th + 16.0;
        for (k, v) in rows {
            p.kv(20.0, yy, k, &v, TEXT);
            yy += 20.0;
        }
        // The frame-skip detector over the same PresentRefreshCount deltas.
        let k = &st.skip;
        let path = if st.direct() { ScanoutPath::Direct } else { ScanoutPath::Composited };
        let ctx = res.context();
        let v = k.verdict(path, ctx);
        p.badge(20.0, yy + 8.0, &v.badge(self.lang), tone_rgb(v.tone()));
        yy += 38.0;
        let ms = self.t("ms");
        let lang = self.lang;
        let n = k.confirmed_skips().max(ctx.backend_skips);
        let mut skipped = format!("{} {}", fmt_count(n, lang), skips_word(lang, n).to_lowercase());
        if k.aggregate_skipped > 0 {
            // Samples spanning several presents: the loss is proven, the frame it hit is not.
            skipped = format!("{skipped} ({} {})", fmt_count(k.aggregate_skipped, lang), self.t("in aggregate"));
        }
        let rows = [
            (self.t("Skipped VBlanks"), skipped),
            (self.t("Longest stall"), if k.intervals > 0 { format!("{} {ms}", fmt_dec(lang, k.longest_ns as f64 / 1e6, 2)) } else { "—".into() }),
            (self.t("1 % worst interval"), k.worst_1pct_ns().map_or("—".into(), |d| format!("{} {ms}", fmt_dec(lang, d as f64 / 1e6, 2)))),
        ];
        for (key, v) in rows {
            p.kv(20.0, yy, key, &v, if key == self.t("Skipped VBlanks") && n > 0 { BAD } else { TEXT });
            yy += 20.0;
        }
    }

    fn system_tab(&self, p: &mut P<'_>) {
        let sys = &self.sys;
        let ms = self.t("ms");
        let timer = sys.timer.map_or("—".to_string(), |(cur, fin, coarse)| {
            let v = |x: u32| f64::from(x) / 10_000.0;
            let d = |x: u32| fmt_dec(self.lang, v(x), 2);
            format!("{} {ms} ({}) · {} {} · {} {}", d(cur), self.t("current"), d(fin), self.t("finest"), d(coarse), self.t("coarsest"))
        });
        let dash = |v: &str| if v.is_empty() { "—".to_string() } else { v.to_string() };
        let rows = [
            (self.t("OS"), dash(&sys.os)),
            (self.t("Build"), dash(&format!("{} · {}", sys.kernel, sys.build))),
            (self.t("Timer resolution"), timer),
            (self.t("Desktop composition"), if sys.dwm { self.t("on") } else { self.t("off") }.to_string()),
            (self.t("CPU"), dash(&sys.cpu)),
            (self.t("GPU"), dash(&sys.gpu)),
            (self.t("Logical cores"), sys.cores.to_string()),
            (self.t("Power plan"), dash(&sys.power_plan)),
            (self.t("Monitor"), dash(&sys.monitor(self.t("Hz")))),
        ];
        let mut key_w = p.measure(self.t("Display stack"), 12.0, false).max(p.measure(self.t("Mouse accel"), 12.0, false));
        for (k, _) in &rows {
            key_w = key_w.max(p.measure(k, 12.0, false));
        }
        let key_w = key_w.ceil() + 16.0;
        let vx = 20.0 + key_w;
        let room = p.w - 12.0 - vx;
        p.text(20.0, 52.0, self.t("System"), 13.0, true, TEXT);
        let mut y = 78.0;
        for (k, v) in rows {
            p.text(20.0, y, k, 12.0, false, MUTED);
            let v = p.fit(&v, room, 12.0, true);
            p.text_clip(vx, y, room, &v, 12.0, true, TEXT);
            y += 22.0;
        }
        p.text(20.0, y + 4.0, self.t("Display stack"), 12.0, false, MUTED);
        let stack = self.stack();
        let label = match stack {
            DisplayStackKind::WindowsFlipDirect => self.t("Windows · Flip Direct"),
            _ => self.t("Windows · Composited"),
        };
        p.badge(vx, y + 1.0, label, tone_rgb(stack.tone()));
        y += 26.0;
        p.text(20.0, y + 4.0, self.t("Mouse accel"), 12.0, false, MUTED);
        p.badge(vx, y + 1.0, &self.accel.text(self.lang), accel_rgb(&self.accel));
    }

    // -----------------------------------------------------------------------------------------
    // Events
    // -----------------------------------------------------------------------------------------

    fn hit(&self, x: i32, y: i32) -> Option<Action> {
        self.hits.iter().rev().find(|((rx, ry, rw, rh), _)| x >= *rx && y >= *ry && x < rx + rw && y < ry + rh).map(|(_, a)| *a)
    }

    /// The input thread measured packets (`what` 0) or the mice changed (1).
    fn on_input(&mut self, what: WPARAM) {
        self.input.shared.posted.store(false, Ordering::Release);
        if what == 1 {
            self.mice = devices::list_mice();
        }
        if what == 0 && self.tab != Tab::Input && !self.bench.running() {
            self.sync_wants_mouse();
            return;
        }
        let was_frozen = self.bench.frozen();
        self.pull();
        self.sync_wants_mouse();
        if self.bench.frozen() && !was_frozen {
            // The input thread locked the run on its 20 000th report.
            self.on_locked();
        }
        if what == 1 || self.tab == Tab::Input || self.bench.running() {
            self.invalidate();
        }
        if self.tab == Tab::Input || self.bench.running() {
            self.ensure_timer();
        }
    }

    fn on_timer(&mut self) {
        self.accel = sysinfo::mouse_accel();
        let was_frozen = self.bench.frozen();
        // The countdown and the 20 s / 30 s ends run on the clock, also with the mouse still.
        let e = if self.bench.running() { self.with_input(|s| s.tick(qpc_ns())) } else { self.pull(); Effect::None };
        self.bench_effect(e);
        self.sync_wants_mouse();
        if self.bench.frozen() && !was_frozen && e != Effect::Locked {
            // The input thread locked the run on a report.
            self.on_locked();
        }
        let idle = qpc_ns().saturating_sub(self.last_packet);
        if (idle < 1_000_000_000 && self.tab == Tab::Input) || self.bench.running() {
            self.invalidate();
        }
        if (idle >= 1_000_000_000 || self.tab != Tab::Input) && !self.bench.running() {
            self.stop_timer();
            if self.tab == Tab::Input {
                // A packet measured while the timer was being stopped still wakes the window.
                let before = self.last_packet;
                self.pull();
                if self.last_packet != before {
                    self.ensure_timer();
                    self.invalidate();
                }
            }
        }
    }

    fn act(&mut self, a: Action) -> After {
        self.invalidate();
        match a {
            Action::Tab(t) => {
                if t != self.tab {
                    // Nothing is measured across the time keys were not.
                    self.keys.discontinuity();
                    self.stop_kbd_timer();
                }
                self.tab = t;
                self.sync_wants_mouse();
                self.accel = sysinfo::mouse_accel();
                if t == Tab::Input {
                    // Pull once so mouse stats measured while off-tab show immediately.
                    self.pull();
                } else {
                    if !self.bench.running() {
                        self.stop_timer();
                    }
                    self.sys = sysinfo::collect(self.hwnd);
                }
                self.scroll.y = 0;
                self.wheel_rem = 0;
            }
            Action::Reset => {
                self.kbd.reset(&mut self.keys);
                self.stop_kbd_timer();
                self.with_input(InputState::restart);
                self.sync_wants_mouse();
                self.message = self.input_error.as_deref().map(|e| (error_summary(self.lang, e), true));
                self.validated = None;
            }
            Action::Bench => self.bench_cmd(self.bench.primary_cmd()),
            Action::Live => self.bench_cmd(BenchCmd::Live),
            Action::Pointer(h) => {
                // Another mouse: any run of the old one is cancelled with its numbers.
                self.with_input(|s| s.choose(h));
                self.sync_wants_mouse();
                self.validated = None;
                self.message = None;
                self.mice = devices::list_mice();
            }
            Action::Export => {
                let sum = self.summary();
                self.message = Some(match crate::export::save(&sum, self.s(), self.lang) {
                    Ok(path) => (format!("{}: {}", self.t("Saved"), Scrubber::from_env().scrub(&path.to_string_lossy())), false),
                    Err(e) => (format!("{}: {}", self.t("Could not save"), error_summary(self.lang, &e.to_string())), true),
                });
            }
            Action::Validate => self.start_validation(),
            Action::StartProof => {
                if self.proof_running {
                    return After::None;
                }
                self.proof_running = true;
                return After::Proof;
            }
        }
        After::None
    }

    fn start_validation(&mut self) {
        if self.is_validating() {
            return;
        }
        if self.bench.running() {
            self.message = Some((Benchmark::busy_message(self.lang).to_string(), true));
            return;
        }
        let base = self.base.clone();
        if let Err(nr) = validate::gate(&self.summary(), &base) {
            self.message = Some((nr.message(self.lang), true));
            return;
        }
        // Live: freeze first, so the submitted numbers are exactly what stays on screen.
        if self.bench.live() {
            self.with_input(|s| s.command(BenchCmd::Freeze, qpc_ns()));
            self.sync_wants_mouse();
        }
        let gen = self.bench.run_gen();
        let sum = self.summary();
        self.validating = Some(gen);
        self.message = Some((self.t("Validating…").to_string(), false));
        let hwnd = self.hwnd as usize;
        let answer = Arc::clone(&self.answer);
        std::thread::spawn(move || {
            let r = validate::run(&mut crate::winhttp::WinHttp, &base, &sum, "Anonymous", &Scrubber::from_env());
            answer.lock().unwrap_or_else(|e| e.into_inner()).push((gen, r));
            // A bare wakeup: the answer itself stays in Rust-owned memory.
            // SAFETY: posting to a window handle; a closed window only makes the call fail.
            unsafe { PostMessageW(hwnd as HWND, WM_APP_VALIDATED, 0, 0) };
        });
    }

    /// A benchmark command from a button or a key.
    fn bench_cmd(&mut self, cmd: BenchCmd) {
        let was_frozen = self.bench.frozen();
        let e = self.with_input(|s| s.command(cmd, qpc_ns()));
        self.bench_effect(e);
        self.sync_wants_mouse();
        if was_frozen && self.bench.live() {
            // Measuring again: the old permalink no longer describes the numbers.
            self.validated = None;
            self.message = None;
        }
        if self.bench.running() {
            self.ensure_timer();
        }
        self.invalidate();
    }

    fn bench_effect(&mut self, e: Effect) {
        match e {
            Effect::None => {}
            Effect::Reset => {
                // New numbers: the old permalink no longer describes them.
                self.validated = None;
                self.message = None;
            }
            Effect::Locked => self.on_locked(),
        }
    }

    /// The numbers just froze: say how the run ended.
    fn on_locked(&mut self) {
        if let nfua_probe_core::bench::BenchState::Incomplete { packets } = self.bench.state(qpc_ns()) {
            self.message = Some((Benchmark::incomplete_message(packets, self.lang), true));
        } else if self.bench.complete() {
            let v = self.bench.view(qpc_ns(), self.stats.packets, self.lang);
            self.message = Some((v.title, false));
        }
        self.invalidate();
    }

    fn on_validated(&mut self, gen: u64, r: Result<Validated, ValidateError>) {
        if self.validating == Some(gen) {
            self.validating = None;
        }
        self.pull();
        if !crate::input::answer_belongs(gen, &self.bench) {
            // Reset, Live, a new run or another mouse since: ignore stale replies while a newer
            // validation is active or already succeeded.
            if !self.is_validating() && self.validated.is_none() {
                self.message = Some((self.t("Validation answer dropped: the numbers changed").to_string(), true));
                self.invalidate();
            }
            return;
        }
        match r {
            Ok(v) => {
                let copied = copy_text(self.hwnd, &v.url);
                let mut opened = false;
                // Only the official permalink (or the loopback test server) reaches the shell.
                if validate::openable_permalink(&v.url) {
                    let (op, url) = (wide("open"), wide(&v.url));
                    // SAFETY: valid strings; opens the permalink in the default browser.
                    opened = unsafe { ShellExecuteW(self.hwnd, op.as_ptr(), url.as_ptr(), null(), null(), SW_SHOWNORMAL) } as usize > 32;
                }
                let mut tail = String::new();
                if copied {
                    tail = format!(" ({})", self.t("copied"));
                }
                if !opened {
                    tail = format!("{tail} · {}", self.t("browser not opened"));
                }
                self.message = Some((format!("{}: {}{tail}", self.t("Validated"), v.short_url()), false));
                self.validated = Some((gen, v));
            }
            Err(e) => self.message = Some((format!("{}: {}", self.t("Validation failed"), e.summary(self.lang)), true)),
        }
        self.invalidate();
    }

    pub fn handle(&mut self, msg: u32, w: WPARAM, l: LPARAM, after: &mut After) -> Option<LRESULT> {
        let s = self.s();
        match msg {
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
                // SAFETY: paired Begin/EndPaint on our window.
                unsafe {
                    let dc = BeginPaint(self.hwnd, &mut ps);
                    self.paint(dc);
                    EndPaint(self.hwnd, &ps);
                }
                Some(0)
            }
            WM_ERASEBKGND => Some(1),
            WM_SIZE => {
                self.invalidate();
                Some(0)
            }
            WM_DPICHANGED => {
                let old_dpi = self.dpi.max(96);
                let new_dpi = ((w & 0xffff) as u32).max(96);
                self.dpi = new_dpi;
                DPI.store(self.dpi, Ordering::Relaxed);
                self.scroll.y = ((i64::from(self.scroll.y) * i64::from(new_dpi) + i64::from(old_dpi) / 2) / i64::from(old_dpi)) as i32;
                self.wheel_rem = 0;
                // SAFETY: lParam of WM_DPICHANGED points to the suggested window rectangle; the
                // icons are reloaded for the new DPI.
                *after = After::SetPos(unsafe { *(l as *const RECT) });
                unsafe { crate::dress_window(self.hwnd) };
                let (mw, mh, mhz) = sysinfo::display_mode(self.hwnd);
                if mw > 0 {
                    self.sys.width = mw;
                    self.sys.height = mh;
                    self.sys.refresh_hz = mhz;
                }
                self.invalidate();
                Some(0)
            }
            WM_APP_INPUT => {
                self.on_input(w);
                Some(0)
            }
            // Mouse settings changed (Enhance Pointer Precision, pointer speed): no polling needed.
            WM_SETTINGCHANGE => {
                self.accel = sysinfo::mouse_accel();
                self.wheel = sysinfo::wheel_distance();
                self.invalidate();
                None
            }
            WM_TIMER if w == TIMER_ID => {
                self.on_timer();
                Some(0)
            }
            WM_TIMER if w == KBD_TIMER_ID => {
                if self.kbd_dirty {
                    self.kbd_dirty = false;
                    self.invalidate();
                } else {
                    self.stop_kbd_timer();
                }
                Some(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = ((l & 0xffff) as i16 as i32, ((l >> 16) & 0xffff) as i16 as i32);
                match self.scroll.press(x, y) {
                    Press::Miss => {
                        if let Some(a) = self.hit(x, y) {
                            *after = self.act(a);
                        }
                    }
                    Press::Paged => self.invalidate(),
                    Press::Thumb(g) => {
                        self.drag = Some(g);
                        *after = After::Capture(true);
                    }
                }
                Some(0)
            }
            WM_MOUSEMOVE => {
                if let Some(g) = self.drag {
                    let y = ((l >> 16) & 0xffff) as i16 as i32;
                    if self.scroll.drag(y, g) {
                        self.invalidate();
                    }
                }
                Some(0)
            }
            WM_LBUTTONUP => {
                if self.drag.take().is_some() {
                    *after = After::Capture(false);
                }
                Some(0)
            }
            WM_CAPTURECHANGED => {
                self.drag = None;
                Some(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((w >> 16) & 0xffff) as i16 as i32;
                let step = self.wheel.notch_px(s, self.scroll.page_h());
                let dy = crate::scroll::wheel_step(&mut self.wheel_rem, delta, step);
                if dy != 0 && self.scroll.scroll_by(dy) {
                    self.invalidate();
                }
                Some(0)
            }
            // Keys, stamped on receipt: only while the window is in the foreground (no input
            // sink) and only on the Keyboard tab. Repaints are coalesced on a 50 ms timer so full
            // GDI paints never stall the message loop between rapid-trigger transitions.
            WM_INPUT => {
                let t = qpc_ns();
                if self.tab == Tab::Keyboard {
                    if let Some(k) = devices::read_key(l) {
                        if self.kbd.on_key(&mut self.keys, k.device, t, k.code, KeyClass::of_vk(k.vkey), k.down) {
                            self.kbd_dirty = true;
                            if !self.kbd_timer_on {
                                // SAFETY: our window.
                                unsafe { SetTimer(self.hwnd, KBD_TIMER_ID, 50, null()) };
                                self.kbd_timer_on = true;
                            }
                        }
                    }
                }
                None
            }
            // A keyboard unplugged (`RIDEV_DEVNOTIFY` on the keyboard registration; the mice
            // notify the input thread's window): the measured one gone means new numbers.
            WM_INPUT_DEVICE_CHANGE => {
                if w == GIDC_REMOVAL && self.kbd.removed(&mut self.keys, l as usize) {
                    self.invalidate();
                }
                Some(0)
            }
            WM_KILLFOCUS => {
                self.keys.discontinuity();
                None
            }
            // On the Keyboard tab every key is a measurement, never a shortcut or system-menu
            // trigger (except Alt+F4 so the user can always close the window).
            WM_SYSKEYDOWN | WM_SYSKEYUP if self.tab == Tab::Keyboard => {
                if w == VK_F4 && (l & (1 << 29)) != 0 {
                    None
                } else {
                    Some(0)
                }
            }
            WM_KEYDOWN if self.tab == Tab::Keyboard => Some(0),
            WM_KEYDOWN => {
                let step = (WHEEL_STEP * s).round() as i32;
                let page = self.scroll.page_h();
                let moved = match w {
                    0x31..=0x34 => {
                        *after = self.act(Action::Tab(TABS[w - 0x31].0));
                        false
                    }
                    // Not on auto-repeat: holding Space must not flicker freeze / resume.
                    VK_SPACE if l & (1 << 30) == 0 => {
                        self.bench_cmd(BenchCmd::Toggle);
                        false
                    }
                    VK_ESCAPE if self.bench.running() => {
                        self.bench_cmd(BenchCmd::Cancel);
                        false
                    }
                    VK_PRIOR => self.scroll.scroll_by(-page),
                    VK_NEXT => self.scroll.scroll_by(page),
                    VK_HOME => self.scroll.scroll_by(i32::MIN / 2),
                    VK_END => self.scroll.scroll_by(i32::MAX / 2),
                    VK_UP => self.scroll.scroll_by(-step),
                    VK_DOWN => self.scroll.scroll_by(step),
                    _ => return None,
                };
                if moved {
                    self.invalidate();
                }
                Some(0)
            }
            WM_APP_VALIDATED => {
                // The wakeup carries nothing; pending answers wait in `self.answer`.
                let pending: Vec<_> = {
                    let mut guard = self.answer.lock().unwrap_or_else(|e| e.into_inner());
                    std::mem::take(&mut *guard)
                };
                for (gen, r) in pending {
                    self.on_validated(gen, r);
                }
                Some(0)
            }
            _ => None,
        }
    }

    /// Refresh period of the current mode (ns).
    pub fn period_ns(&self) -> u64 {
        if self.sys.refresh_hz > 1 {
            1_000_000_000 / u64::from(self.sys.refresh_hz)
        } else {
            16_666_667
        }
    }

    pub fn proof_done(&mut self, r: Result<crate::d3d::Proof, String>) {
        match r {
            Ok(p) => {
                let measured = p.stats.measured_period_ns().map(|v| 1e9 / v);
                let refresh_hz = crate::frames::nominal_hz(&p.mode_hz, measured, f64::from(self.sys.refresh_hz));
                let certified = p.stats.certified(p.stopped_early);
                self.proof = Some(ProofResult { stats: p.stats, refresh_hz, certified, stopped_early: p.stopped_early, abort: p.abort });
                self.proof_err = None;
            }
            Err(e) => {
                self.proof = None;
                self.proof_err = Some(e);
            }
        }
        self.invalidate();
    }
}

/// The work area (screen less taskbars) of the monitor `hwnd` is on.
pub fn work_area(hwnd: HWND) -> RECT {
    // SAFETY: a monitor handle from the system and an initialised out-struct.
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..MONITORINFO::default() };
        if !mon.is_null() && GetMonitorInfoW(mon, &mut mi) != 0 && mi.rcWork.right > mi.rcWork.left {
            return mi.rcWork;
        }
        RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) }
    }
}

/// Width and height the window frame adds to the client at `dpi`.
pub fn frame_size(dpi: u32) -> (i32, i32) {
    let mut rc = RECT { left: 0, top: 0, right: 100, bottom: 100 };
    if dpi::adjust_rect(&mut rc, WS_OVERLAPPEDWINDOW, 0, dpi) {
        (rc.right - rc.left - 100, rc.bottom - rc.top - 100)
    } else {
        let s = dpi as f32 / 96.0;
        ((16.0 * s).round() as i32, (40.0 * s).round() as i32)
    }
}

/// `text` on the clipboard as Unicode text.
pub fn copy_text(hwnd: HWND, text: &str) -> bool {
    let w = wide(text);
    let bytes = w.len() * 2;
    // SAFETY: the global block is handed to the clipboard on success and freed otherwise.
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return false;
        }
        EmptyClipboard();
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
        let mut ok = false;
        if !h.is_null() {
            let p = GlobalLock(h) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                GlobalUnlock(h);
                ok = !SetClipboardData(CF_UNICODETEXT, h).is_null();
            }
            if !ok {
                GlobalFree(h);
            }
        }
        CloseClipboard();
        ok
    }
}

/// The window procedure: the state is borrowed per message; work that re-enters the message
/// loop runs after the borrow ends.
///
/// # Safety
/// Called by the system with a valid window and message parameters.
pub unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_GETMINMAXINFO => {
            // The minimum client size at the window's DPI plus the frame at that DPI, never more
            // than the monitor's work area.
            let dpi = dpi::for_window(hwnd).max(96);
            let s = dpi as f32 / 96.0;
            let work = work_area(hwnd);
            let (w, h) = crate::layout::min_track((MIN_W, MIN_H), s, (work.right - work.left, work.bottom - work.top), frame_size(dpi));
            let mm = &mut *(l as *mut MINMAXINFO);
            mm.ptMinTrackSize = POINT { x: w, y: h };
            return 0;
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return 0;
        }
        _ => {}
    }
    let mut after = After::None;
    let r = APP.with(|a| {
        let mut g = a.try_borrow_mut().ok()?;
        g.as_mut()?.handle(msg, w, l, &mut after)
    });
    match after {
        After::None => {}
        After::SetPos(rc) => {
            SetWindowPos(hwnd, null_mut(), rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        After::Capture(true) => {
            SetCapture(hwnd);
        }
        After::Capture(false) => {
            ReleaseCapture();
        }
        After::Proof => {
            let period = APP.with(|a| {
                let mut g = a.borrow_mut();
                if let Some(app) = g.as_mut() {
                    let (mw, mh, mhz) = sysinfo::display_mode(hwnd);
                    if mw > 0 {
                        app.sys.width = mw;
                        app.sys.height = mh;
                        app.sys.refresh_hz = mhz;
                    }
                    app.period_ns()
                } else {
                    16_666_667
                }
            });
            EnableWindow(hwnd, 0);
            let res = crate::d3d::run(hwnd, period);
            let alive = IsWindow(hwnd) != 0;
            if alive {
                EnableWindow(hwnd, 1);
            }
            APP.with(|a| {
                if let Some(app) = a.borrow_mut().as_mut() {
                    app.proof_running = false;
                    if alive {
                        app.proof_done(res);
                    }
                }
            });
            if alive {
                SetForegroundWindow(hwnd);
            }
        }
    }
    match r {
        Some(v) => v,
        None => DefWindowProcW(hwnd, msg, w, l),
    }
}
