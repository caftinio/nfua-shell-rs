//! The probe window, hard-pixel text, 90° corners. Two tab sets (`NFUA_PROBE_LAYOUT=a|b`):
//!
//! * **A** (default): **Mouse Polling | Keyboard / Rapid Trigger | Frames & Skips | System**, one
//!   signal per tab;
//! * **B**: an **Overview** with mouse, keyboard and frame-skip cards side by side, then the
//!   **Mouse | Keyboard | Frames | System** drill-downs.
//!
//! Layout is in logical pixels at 100 %; every edge is snapped as `x0 = round(lx·s)`,
//! `x1 = round((lx+lw)·s)` and borders are `round(b·s).max(1)`, so there are no seams at
//! 125 / 150 / 175 %. Histograms are drawn per physical pixel column.

use std::collections::BTreeMap;

use nfua_common_rs::display_hz::CrtcRate;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::display_stack::DisplayStack;
use crate::input_thread::{InputStats, KbdSource, KernelState, Source, SourceStats, BURST_BUCKETS};
use crate::proof::{EndReason, ProofOutcome, Warning};
use crate::scene::Sweep;
use crate::strings::tr;
use crate::vblank::{SkipKind, Verdict, PROOF_MIN_NS};
use crate::xi2::XiPointer;
use crate::xorg_sched::ThreadRow;
use nfua_probe_core::accel::MouseAccelState;
use nfua_probe_core::bench::{BenchTone, BenchView};
use nfua_probe_core::frames::FrameVerdict;
use nfua_probe_core::keyboard::{self, KeyClock, KeyStats};
use nfua_probe_core::summary::Tone;
use nfua_probe_core::validate::Validated;

/// Preferred logical window size (and the size of a proof card).
pub const WIN_W: f32 = 960.0;
pub const WIN_H: f32 = 680.0;

/// Height of the tab strip, which stays pinned while the content scrolls.
pub const STRIP_H: f32 = 36.0;
/// Width of a scroll bar.
pub const BAR_W: f32 = 8.0;
/// Height of the message line at the bottom.
pub const MSG_H: f32 = 26.0;
/// Narrowest view that holds both columns side by side (right column ends at 944) plus a
/// vertical scroll bar. A narrower view stacks the right column under the left one.
pub const TWO_COL_W: f32 = 954.0;
/// Width the stacked layout needs: the 580 px left column and its margins.
pub const ONE_COL_W: f32 = 620.0;
/// Smallest window the probe asks the window manager for. Fits 1366×768 at 100 % and
/// 1920×1080 at 200 % with the frame and the taskbar.
pub const MIN_W: f32 = ONE_COL_W + BAR_W;
pub const MIN_H: f32 = 360.0;
/// Logical x of the right column in the two-column layout.
pub const RIGHT_X: f32 = 624.0;

/// Logical widths of the fixed-size controls. The layout tests measure the English and the
/// Ukrainian text of every one of them against these at 100–200 %.
pub const LOG_W: f32 = 120.0;
pub const RESET_W: f32 = 120.0;
/// The HUD heartbeat of the Input tab.
pub const WIDE_W: f32 = 190.0;
/// The right column: pointers, Sweep, Shutter, Start proof.
pub const COL_W: f32 = 320.0;
/// Late latch and Hide cursor side by side.
pub const HALF_W: f32 = 155.0;
/// The benchmark's status strip under its buttons.
pub const STRIP_BOX_H: f32 = 40.0;
/// Text inset of the status strip on each side.
pub const STRIP_PAD: f32 = 8.0;
/// Labels of the label/value rows (`kv`).
pub const KEY_W: f32 = 150.0;
/// The speed text between the − and + buttons (8 px clear of the +).
pub const SPEED_W: f32 = 222.0;
/// The headline sentence of the Input tab.
pub const HEADLINE_W: f32 = 580.0;

/// Side of the NFUA 3×3 logo in the tab strip, and its gap to the title.
pub const LOGO_W: f32 = 18.0;
pub const LOGO_GAP: f32 = 6.0;

/// A translator: [`tr`] for the window, `tr_in(lang, …)` in the tests.
pub type Tr<'a> = &'a dyn Fn(&'static str) -> &'static str;

type Rgb = (u8, u8, u8);

pub const BG: Rgb = (0x10, 0x12, 0x16);
pub const PANEL: Rgb = (0x1a, 0x1d, 0x23);
pub const LINE: Rgb = (0x34, 0x39, 0x42);
pub const TEXT: Rgb = (0xec, 0xee, 0xf1);
pub const MUTED: Rgb = (0x9a, 0xa1, 0xac);
pub const ACCENT: Rgb = (0x38, 0xbd, 0xf8);
pub const GOOD: Rgb = (0x3d, 0xd6, 0x8c);
pub const WARN: Rgb = (0xf5, 0xb7, 0x2e);
pub const BAD: Rgb = (0xff, 0x4d, 0x4d);

/// Dynamic Dark / Light UI palette resolved from `nfua_common_rs::theme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub bg: Rgb,
    pub panel: Rgb,
    pub line: Rgb,
    pub text: Rgb,
    pub muted: Rgb,
    pub accent: Rgb,
    pub good: Rgb,
    pub warn: Rgb,
    pub bad: Rgb,
    pub btn_on: Rgb,
    pub cta_bg: Rgb,
    pub cta_text: Rgb,
    pub ccd_even: Rgb,
    pub ccd_odd: Rgb,
    pub ccd_used: Rgb,
    pub ccd_active_text: Rgb,
}

impl Palette {
    pub const DARK: Self = Self {
        bg: BG,
        panel: PANEL,
        line: LINE,
        text: TEXT,
        muted: MUTED,
        accent: ACCENT,
        good: GOOD,
        warn: WARN,
        bad: BAD,
        btn_on: (0x1f, 0x4e, 0x66),
        cta_bg: (0x0e, 0x5a, 0x7a),
        cta_text: TEXT,
        ccd_even: (0x1c, 0x30, 0x3a),
        ccd_odd: (0x30, 0x26, 0x3a),
        ccd_used: (0x56, 0x63, 0x73),
        ccd_active_text: TEXT,
    };

    pub const LIGHT: Self = Self {
        bg: (0xf5, 0xf6, 0xf8),
        panel: (0xff, 0xff, 0xff),
        line: (0xc8, 0xce, 0xd8),
        text: (0x14, 0x17, 0x1f),
        muted: (0x52, 0x5c, 0x6b),
        accent: (0x00, 0x67, 0xc0),
        good: (0x12, 0x7d, 0x46),
        warn: (0xb0, 0x67, 0x00),
        bad: (0xc6, 0x1f, 0x1f),
        btn_on: (0xd6, 0xea, 0xf8),
        cta_bg: (0x00, 0x67, 0xc0),
        cta_text: (0xff, 0xff, 0xff),
        ccd_even: (0xd8, 0xe8, 0xf2),
        ccd_odd: (0xe6, 0xde, 0xf0),
        ccd_used: (0xb5, 0xc0, 0xce),
        ccd_active_text: (0xff, 0xff, 0xff),
    };

    pub fn for_mode(mode: nfua_common_rs::theme::ThemeMode) -> Self {
        match mode {
            nfua_common_rs::theme::ThemeMode::Dark => Self::DARK,
            nfua_common_rs::theme::ThemeMode::Light => Self::LIGHT,
        }
    }

    pub fn from_theme() -> Self {
        Self::for_mode(nfua_common_rs::theme::current_theme().apps_mode)
    }

    pub fn stack_colour(self, d: DisplayStack) -> Rgb {
        match d {
            DisplayStack::X11Direct => self.good,
            DisplayStack::X11Composited => self.warn,
            DisplayStack::XWayland => self.bad,
        }
    }

    pub fn accel_colour(self, a: &MouseAccelState) -> Rgb {
        match a.tone() {
            Some(Tone::Good) => self.good,
            Some(Tone::Warn) => self.warn,
            Some(Tone::Bad) => self.bad,
            None => self.muted,
        }
    }

    pub fn bench_colour(self, t: BenchTone) -> Rgb {
        match t {
            BenchTone::Muted => self.muted,
            BenchTone::Countdown => self.warn,
            BenchTone::Recording => self.accent,
            BenchTone::Locked => self.good,
            BenchTone::Bad => self.bad,
        }
    }

    pub fn tone_colour(self, t: Tone) -> Rgb {
        match t {
            Tone::Good => self.good,
            Tone::Warn => self.warn,
            Tone::Bad => self.bad,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    /// Mouse polling.
    Input,
    /// Keyboard poll rate, Rapid Trigger taps, chatter.
    Keyboard,
    Frames,
    System,
    /// Layout B: all three signals side by side.
    Overview,
}

impl Tab {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "input" | "mouse" => Some(Tab::Input),
            "keyboard" => Some(Tab::Keyboard),
            "frames" => Some(Tab::Frames),
            "system" => Some(Tab::System),
            "overview" => Some(Tab::Overview),
            _ => None,
        }
    }
    pub fn id(self) -> &'static str {
        match self {
            Tab::Input => "input",
            Tab::Keyboard => "keyboard",
            Tab::Frames => "frames",
            Tab::System => "system",
            Tab::Overview => "overview",
        }
    }

    /// Keys typed here are measured (and never act as shortcuts).
    pub fn measures_keys(self) -> bool {
        matches!(self, Tab::Keyboard | Tab::Overview)
    }

    /// Repainted on every new input snapshot.
    pub fn live_input(self) -> bool {
        matches!(self, Tab::Input | Tab::Keyboard | Tab::Overview)
    }
}

/// Which tab set the window shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Layout {
    /// Clean tabs, one signal each.
    #[default]
    A,
    /// Overview dashboard plus drill-down tabs.
    B,
}

/// `(tab, label, short label)` of layout A.
pub const TABS_A: [(Tab, &str, &str); 4] = [
    (Tab::Input, "Mouse Polling", "Mouse"),
    (Tab::Keyboard, "Keyboard / Rapid Trigger", "Keyboard"),
    (Tab::Frames, "Frames & Skips", "Frames"),
    (Tab::System, "System", "System"),
];
/// `(tab, label, short label)` of layout B.
pub const TABS_B: [(Tab, &str, &str); 5] = [
    (Tab::Overview, "Overview", "Overview"),
    (Tab::Input, "Mouse", "Mouse"),
    (Tab::Keyboard, "Keyboard", "Keyboard"),
    (Tab::Frames, "Frames", "Frames"),
    (Tab::System, "System", "System"),
];

impl Layout {
    /// `a` (or nothing, or anything else) → A, `b` → B.
    pub fn parse(v: Option<&str>) -> Self {
        match v.map(|v| v.trim().to_ascii_lowercase()) {
            Some(v) if v == "b" => Layout::B,
            _ => Layout::A,
        }
    }

    /// From `NFUA_PROBE_LAYOUT`.
    pub fn from_env() -> Self {
        Self::parse(std::env::var("NFUA_PROBE_LAYOUT").ok().as_deref())
    }

    pub fn tabs(self) -> &'static [(Tab, &'static str, &'static str)] {
        match self {
            Layout::A => &TABS_A,
            Layout::B => &TABS_B,
        }
    }

    /// The tab a new window opens on.
    pub fn first_tab(self) -> Tab {
        self.tabs()[0].0
    }

    pub fn key(self) -> &'static str {
        match self {
            Layout::A => "a",
            Layout::B => "b",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    Tab(Tab),
    Reset,
    Export,
    ExportJson,
    Validate,
    ToggleLog,
    Pointer(Option<u16>),
    Monitor(usize),
    Sweep,
    Latch,
    HideCursor,
    StepDown,
    StepUp,
    Shutter,
    Hud,
    StartProof,
    /// `20s Benchmark` / `Cancel` / `Run again`.
    BenchPrimary,
    /// `Live`: back from a lock.
    BenchLive,
    /// `Space`: freeze ↔ live, cancels a run.
    BenchToggle,
    /// `Esc`: cancel a run.
    BenchCancel,
    /// System tab: one new snapshot.
    SystemRefresh,
    /// System tab: sample at 1 Hz for [`SYSTEM_SAMPLE_S`] (again: stop).
    SystemSample,
}

/// Physical rectangle `(x, y, w, h)`.
pub type PRect = (i32, i32, i32, i32);

/// Edge-snapped physical rectangle of a logical one.
pub fn snap(lx: f32, ly: f32, lw: f32, lh: f32, s: f32) -> PRect {
    let x0 = (lx * s).round() as i32;
    let y0 = (ly * s).round() as i32;
    let x1 = ((lx + lw) * s).round() as i32;
    let y1 = ((ly + lh) * s).round() as i32;
    (x0, y0, x1 - x0, y1 - y0)
}

/// Border thickness.
pub fn border(b: f32, s: f32) -> i32 {
    ((b * s).round() as i32).max(1)
}

/// Position `(x, y)`, client size `(w, h)` and minimum size `(min_w, min_h)` for the first map, all
/// physical: the preferred size, never larger than the work area `wa = (x, y, w, h)` minus the
/// frame `(left, right, top, bottom)` the window manager adds, centred in the work area. With
/// north-west gravity the position is where the frame's top-left corner goes (ICCCM).
pub fn initial_geometry(wa: (i32, i32, i32, i32), frame: (i32, i32, i32, i32), s: f32) -> (i32, i32, u32, u32, u32, u32) {
    let (l, r, t, b) = frame;
    let max_w = (wa.2 - l - r).max(1);
    let max_h = (wa.3 - t - b).max(1);
    let w = ((WIN_W * s).round() as i32).min(max_w);
    let h = ((WIN_H * s).round() as i32).min(max_h);
    let min_w = ((MIN_W * s).round() as i32).min(max_w);
    let min_h = ((MIN_H * s).round() as i32).min(max_h);
    let x = wa.0 + (max_w - w) / 2;
    let y = wa.1 + (max_h - h) / 2;
    (x, y, w as u32, h as u32, min_w as u32, min_h as u32)
}

/// What a press at a point does to the scroll view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarPress {
    /// Not on a scroll bar.
    Miss,
    /// On a track: the view moved one page.
    Paged,
    /// On the vertical (`true`) or horizontal thumb, `grab` px from its leading edge.
    Thumb { vertical: bool, grab: i32 },
}

/// The scroll view over the content, all in physical pixels. The tab strip (`top`) stays pinned;
/// content coordinates start at the top of the window, under the strip.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Scroll {
    pub x: i32,
    pub y: i32,
    pub content_w: i32,
    pub content_h: i32,
    pub view_w: i32,
    pub view_h: i32,
    pub top: i32,
    pub bar: i32,
}

impl Scroll {
    /// Which bars are shown: `(vertical, horizontal)`. Each one takes room from the other axis.
    pub fn bars(&self) -> (bool, bool) {
        let mut v = self.content_h > self.view_h;
        let h = self.content_w > self.view_w - if v { self.bar } else { 0 };
        if h && !v {
            v = self.content_h > self.view_h - self.bar;
        }
        (v, h)
    }

    /// The part of the window the content shows through (the bars cut it).
    pub fn avail(&self) -> (i32, i32) {
        let (v, h) = self.bars();
        (self.view_w - if v { self.bar } else { 0 }, self.view_h - if h { self.bar } else { 0 })
    }

    pub fn max(&self) -> (i32, i32) {
        let (aw, ah) = self.avail();
        ((self.content_w - aw).max(0), (self.content_h - ah).max(0))
    }

    /// Keep the offset inside the content; `true` when it moved.
    pub fn clamp(&mut self) -> bool {
        let (mx, my) = self.max();
        let old = (self.x, self.y);
        self.x = self.x.clamp(0, mx);
        self.y = self.y.clamp(0, my);
        old != (self.x, self.y)
    }

    pub fn scroll_by(&mut self, dx: i32, dy: i32) -> bool {
        let old = (self.x, self.y);
        self.x = self.x.saturating_add(dx);
        self.y = self.y.saturating_add(dy);
        self.clamp();
        old != (self.x, self.y)
    }

    /// One page of the vertical view (a tenth kept for context).
    pub fn page_h(&self) -> i32 {
        ((self.avail().1 - self.top) * 9 / 10).max(1)
    }

    pub fn page_w(&self) -> i32 {
        (self.avail().0 * 9 / 10).max(1)
    }

    /// Track and thumb along one axis: `(track start, track length, thumb start, thumb length)`.
    fn axis(track0: i32, track_len: i32, visible: i32, content: i32, off: i32, max: i32, min_thumb: i32) -> (i32, i32, i32, i32) {
        let len = (i64::from(track_len) * i64::from(visible) / i64::from(content.max(1))) as i32;
        let len = len.clamp(min_thumb.min(track_len), track_len);
        let pos = if max > 0 { (i64::from(track_len - len) * i64::from(off) / i64::from(max)) as i32 } else { 0 };
        (track0, track_len, track0 + pos, len)
    }

    /// Vertical bar `(track, thumb)` in window pixels.
    pub fn v_bar(&self) -> Option<(PRect, PRect)> {
        let (v, _) = self.bars();
        if !v {
            return None;
        }
        let (aw, ah) = self.avail();
        let (_, my) = self.max();
        let (t0, tl, p0, pl) = Self::axis(self.top, ah - self.top, ah - self.top, self.content_h - self.top, self.y, my, self.bar * 3);
        Some(((aw, t0, self.bar, tl), (aw, p0, self.bar, pl)))
    }

    /// Horizontal bar `(track, thumb)` in window pixels.
    pub fn h_bar(&self) -> Option<(PRect, PRect)> {
        let (_, h) = self.bars();
        if !h {
            return None;
        }
        let (aw, ah) = self.avail();
        let (mx, _) = self.max();
        let (t0, tl, p0, pl) = Self::axis(0, aw, aw, self.content_w, self.x, mx, self.bar * 3);
        Some(((t0, ah, tl, self.bar), (p0, ah, pl, self.bar)))
    }

    /// A left press at window `(x, y)`.
    pub fn press(&mut self, x: i32, y: i32) -> BarPress {
        let inside = |r: PRect| x >= r.0 && y >= r.1 && x < r.0 + r.2 && y < r.1 + r.3;
        if let Some((track, thumb)) = self.v_bar() {
            if inside(thumb) {
                return BarPress::Thumb { vertical: true, grab: y - thumb.1 };
            }
            if inside(track) {
                let page = self.page_h();
                self.scroll_by(0, if y < thumb.1 { -page } else { page });
                return BarPress::Paged;
            }
        }
        if let Some((track, thumb)) = self.h_bar() {
            if inside(thumb) {
                return BarPress::Thumb { vertical: false, grab: x - thumb.0 };
            }
            if inside(track) {
                let page = self.page_w();
                self.scroll_by(if x < thumb.0 { -page } else { page }, 0);
                return BarPress::Paged;
            }
        }
        BarPress::Miss
    }

    /// Drag a thumb so its leading edge sits at pointer `pos − grab`; `true` when the view moved.
    pub fn drag(&mut self, vertical: bool, pos: i32, grab: i32) -> bool {
        let bar = if vertical { self.v_bar() } else { self.h_bar() };
        let Some((track, thumb)) = bar else { return false };
        let (t0, tl, pl) = if vertical { (track.1, track.3, thumb.3) } else { (track.0, track.2, thumb.2) };
        let room = (tl - pl).max(1);
        let (mx, my) = self.max();
        let max = if vertical { my } else { mx };
        let off = (i64::from((pos - grab - t0).clamp(0, room)) * i64::from(max) / i64::from(room)) as i32;
        let old = (self.x, self.y);
        if vertical {
            self.y = off;
        } else {
            self.x = off;
        }
        self.clamp();
        old != (self.x, self.y)
    }
}

#[derive(Debug, Clone)]
pub struct FramesState {
    pub crtcs: Vec<CrtcRate>,
    pub monitor: usize,
    pub backend: &'static str,
    pub warnings: Vec<Warning>,
    pub sweep: Sweep,
    pub latch: bool,
    pub hide_cursor: bool,
    pub step: i32,
    /// Index into [`SHUTTERS`].
    pub shutter: usize,
    pub hud: bool,
    pub last: Option<ProofOutcome>,
}

/// Camera shutter times the helper cycles through (seconds).
pub const SHUTTERS: [f64; 5] = [1.0 / 30.0, 1.0 / 60.0, 1.0 / 15.0, 1.0 / 8.0, 1.0 / 4.0];

impl Default for FramesState {
    fn default() -> Self {
        Self {
            crtcs: Vec::new(),
            monitor: 0,
            backend: "—",
            warnings: Vec::new(),
            sweep: Sweep::Tile,
            latch: true,
            hide_cursor: false,
            step: 8,
            shutter: 0,
            hud: false,
            last: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SystemState {
    pub xorg_pid: Option<u32>,
    pub rows: Vec<ThreadRow>,
    pub ccds: BTreeMap<u32, u32>,
    pub sched: Option<String>,
    pub kernel: String,
    /// `PRETTY_NAME` of `/etc/os-release`.
    pub os: String,
    /// CPU and GPU model names (`/proc/cpuinfo`, the GPU driver / PCI ids).
    pub cpu: String,
    pub gpu: String,
    pub slack_ns: u64,
    pub virtual_display: bool,
    /// Seconds of active 1 Hz sampling left (`Sample 10 s`); 0 = idle, no timer at all.
    pub sampling_left: u32,
}

/// Seconds one `Sample` press records at 1 Hz.
pub const SYSTEM_SAMPLE_S: u32 = 10;

pub struct UiState {
    pub tab: Tab,
    /// The tab set (`NFUA_PROBE_LAYOUT`).
    pub layout: Layout,
    pub scale: f32,
    pub input: InputStats,
    pub log_y: bool,
    pub frames: FramesState,
    pub system: SystemState,
    pub hits: Vec<(PRect, Action)>,
    pub message: Option<(String, bool)>,
    pub replay_name: Option<String>,
    pub now_ns: u64,
    /// Rendering a shared proof card: no device nodes, no error texts.
    pub card: bool,
    /// `8000 Hz (bInterval 1, 480 Mbps)` precomputed for a card (which carries no node).
    pub configured: Option<String>,
    /// The view over the content; [`render`] sets its sizes.
    pub scroll: Scroll,
    /// What the frames go through; `None` without an X connection.
    pub display: Option<DisplayStack>,
    /// The online validation of this run, once it succeeded; stamped on later cards.
    pub validated: Option<Validated>,
    /// A validation request is on its way.
    pub validating: bool,
    /// Why the last validation failed.
    pub validation_error: Option<String>,
    /// Finished validation attempts (success, refusal or not ready yet).
    pub validation_seq: u64,
    /// The OS acceleration of the measured pointer; `None` without an X connection.
    pub accel: Option<MouseAccelState>,
    /// Where `Validate online` submits: nfuaos.org, or a loopback test server.
    pub api_base: String,
    /// Active Dark/Light colour palette.
    pub palette: Palette,
}

impl UiState {
    pub fn new(scale: f32) -> Self {
        let layout = Layout::from_env();
        Self {
            tab: layout.first_tab(),
            layout,
            scale,
            input: InputStats::default(),
            log_y: false,
            frames: FramesState { step: crate::scene::default_step(f64::from(scale)), ..FramesState::default() },
            system: SystemState::default(),
            hits: Vec::new(),
            message: None,
            replay_name: None,
            now_ns: 0,
            card: false,
            configured: None,
            scroll: Scroll::default(),
            display: None,
            validated: None,
            validating: false,
            validation_error: None,
            validation_seq: 0,
            accel: None,
            api_base: nfua_probe_core::validate::api_base(),
            palette: Palette::DARK,
        }
    }

    pub fn hit(&self, x: i32, y: i32) -> Option<Action> {
        self.hits
            .iter()
            .rev()
            .find(|((rx, ry, rw, rh), _)| x >= *rx && y >= *ry && x < rx + rw && y < ry + rh)
            .map(|(_, a)| *a)
    }
}

struct Painter<'a> {
    surf: &'a mut ShmSurface,
    text: &'a mut TextEngine,
    s: f32,
    pal: Palette,
    /// Scroll offset in physical pixels, subtracted from every snapped edge (whole pixels, so the
    /// snapping holds).
    ox: i32,
    oy: i32,
    /// Logical width the content may use, and whether the right column sits under the left one.
    w: f32,
    stacked: bool,
    /// Lowest logical y drawn so far: the content height.
    bottom: f32,
}

impl Painter<'_> {
    fn new<'a>(surf: &'a mut ShmSurface, text: &'a mut TextEngine, s: f32, pal: Palette) -> Painter<'a> {
        Painter { surf, text, s, pal, ox: 0, oy: 0, w: WIN_W, stacked: false, bottom: 0.0 }
    }

    /// Window-space rectangle of a logical one.
    fn place(&self, lx: f32, ly: f32, lw: f32, lh: f32) -> PRect {
        let r = snap(lx, ly, lw, lh, self.s);
        (r.0 - self.ox, r.1 - self.oy, r.2, r.3)
    }

    fn fill(&mut self, r: PRect, c: Rgb) {
        self.surf.fill_rect(r.0, r.1, r.2, r.3, c);
    }

    fn rect(&mut self, lx: f32, ly: f32, lw: f32, lh: f32, c: Rgb) -> PRect {
        self.bottom = self.bottom.max(ly + lh);
        let r = self.place(lx, ly, lw, lh);
        self.fill(r, c);
        r
    }

    fn frame(&mut self, lx: f32, ly: f32, lw: f32, lh: f32, c: Rgb) -> PRect {
        self.bottom = self.bottom.max(ly + lh);
        let r = self.place(lx, ly, lw, lh);
        let b = border(1.0, self.s);
        self.surf.stroke_rect(r.0, r.1, r.2, r.3, b, c);
        r
    }

    /// Text with its top-left at logical `(lx, ly)`; returns the logical width.
    fn text(&mut self, lx: f32, ly: f32, t: &str, pt: f32, bold: bool, c: Rgb) -> f32 {
        self.text_clip(lx, ly, f32::MAX / 4.0, t, pt, bold, c)
    }

    #[allow(clippy::too_many_arguments)]
    fn text_clip(&mut self, lx: f32, ly: f32, max_lw: f32, t: &str, pt: f32, bold: bool, c: Rgb) -> f32 {
        let role = if bold { FontRole::UiBold } else { FontRole::UiRegular };
        let (asc, desc, _) = self.text.line_metrics(pt, self.s, role);
        self.bottom = self.bottom.max(ly + (asc + desc.abs()) as f32 / self.s);
        let x = (lx * self.s).round() as i32 - self.ox;
        let base = (ly * self.s).round() as i32 + asc - self.oy;
        let clip = (((lx + max_lw) * self.s).round().min(i32::MAX as f32) as i32).saturating_sub(self.ox);
        let w = self.surf.draw_text(self.text, x, base, clip, t, pt, self.s, role, c);
        w as f32 / self.s
    }

    fn measure(&mut self, t: &str, pt: f32, bold: bool) -> f32 {
        let role = if bold { FontRole::UiBold } else { FontRole::UiRegular };
        self.text.measure_width(t, pt, self.s, role) as f32 / self.s
    }

    /// Text right-aligned to logical `rx`.
    fn text_right(&mut self, rx: f32, ly: f32, t: &str, pt: f32, bold: bool, c: Rgb) {
        let w = self.measure(t, pt, bold);
        self.text(rx - w, ly, t, pt, bold, c);
    }

    /// A sharp button; returns its physical rectangle.
    fn button(&mut self, lx: f32, ly: f32, lw: f32, label: &str, on: bool) -> PRect {
        let pal = self.pal;
        let r = self.rect(lx, ly, lw, 26.0, if on { pal.btn_on } else { pal.panel });
        self.frame(lx, ly, lw, 26.0, if on { pal.accent } else { pal.line });
        let tw = self.measure(label, 12.0, false);
        self.text_clip(lx + ((lw - tw) / 2.0).max(6.0), ly + 5.0, lw - 12.0, label, 12.0, false, pal.text);
        r
    }

    /// The NFUA 3×3 logo in the snapped square at logical `(lx, ly)`: integer cells and gaps,
    /// 90° corners, centred in the square.
    fn logo(&mut self, lx: f32, ly: f32, lw: f32) -> PRect {
        self.bottom = self.bottom.max(ly + lw);
        let r = self.place(lx, ly, lw, lw);
        self.surf.draw_nfua_logo_3x3(r.0, r.1, r.2.min(r.3));
        r
    }

    /// A sharp badge: panel fill, 1 px border and bold 11 pt text in `c`; returns the logical width.
    fn badge(&mut self, lx: f32, ly: f32, label: &str, c: Rgb) -> f32 {
        let pal = self.pal;
        let bw = self.measure(label, 11.0, true) + 16.0;
        self.rect(lx, ly, bw, 20.0, pal.panel);
        self.frame(lx, ly, bw, 20.0, c);
        self.text(lx + 8.0, ly + 3.0, label, 11.0, true, c);
        bw
    }

    /// An 8×8 sharp status square.
    fn square(&mut self, lx: f32, ly: f32, c: Rgb) {
        self.rect(lx, ly, 8.0, 8.0, c);
    }
}

fn fmt_us(v: Option<u64>) -> String {
    v.map_or("—".into(), |v| format!("{v} {}", tr("µs")))
}

fn fmt_num(v: Option<u64>) -> String {
    v.map_or("—".into(), |v| v.to_string())
}

fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push('\u{202f}');
        }
        out.push(ch);
    }
    out
}

/// Headline sentence: "0 missing in 412 816 reports (8000 Hz, 51.6 s sustained motion)".
pub fn headline(src: &SourceStats) -> String {
    headline_with(&tr, src)
}

pub fn headline_with(t: Tr<'_>, src: &SourceStats) -> String {
    let tier = src.poll.tier().map_or("—".to_string(), |tier| format!("{tier} {}", t("Hz")));
    format!(
        "{} {} {} {} ({}, {} {} {})",
        fmt_count(src.missing.missing),
        t("missing in"),
        fmt_count(src.missing.sustained_reports),
        t("reports"),
        tier,
        fdec(src.missing.sustained_ns as f64 / 1e9, 1),
        t("s"),
        t("sustained motion")
    )
}

/// Logical x and width of each tab for the widths of its label (13 pt bold).
pub fn tab_rects(label_ws: &[f32]) -> Vec<(f32, f32)> {
    let mut x = 12.0;
    label_ws
        .iter()
        .map(|lw| {
            let w = lw * 1.2 + 28.0;
            let r = (x, w);
            x += w + 4.0;
            r
        })
        .collect()
}

/// Logical right end of a tab row.
pub fn tabs_end(rects: &[(f32, f32)]) -> f32 {
    rects.last().map_or(12.0, |(x, w)| x + w)
}

fn sweep_label(t: Tr<'_>, sweep: Sweep) -> String {
    format!("{}: {}", t("Sweep"), match sweep { Sweep::Tile => t("Tile"), Sweep::Ghost => t("Ghost") })
}

fn speed_label(t: Tr<'_>, step: i32) -> String {
    format!("{} {} {}", t("Speed"), step, t("px/frame"))
}

fn shutter_label(t: Tr<'_>, hz: f64, sh: f64) -> String {
    let bars = crate::scene::bars_per_exposure(hz, sh);
    format!("{} 1/{:.0} {} @ {hz:.0} {} → {} {}", t("Shutter"), 1.0 / sh, t("s"), t("Hz"), fdec(bars, 1), t("bars"))
}

/// Truncate `text` cleanly with a trailing `…` so `measure(out) <= max_w` (never hard-clipping
/// mid-glyph on narrow viewports).
pub fn ellipsize(text: &str, max_w: f32, measure: &mut dyn FnMut(&str) -> f32) -> String {
    if max_w <= 0.0 || text.is_empty() || measure(text) <= max_w {
        return text.to_string();
    }
    if measure("…") > max_w {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let cand: String = chars[..mid].iter().collect::<String>() + "…";
        if measure(&cand) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let head: String = chars[..lo].iter().collect();
    format!("{}…", head.trim_end())
}

/// Draw the whole window.
pub fn render(surf: &mut ShmSurface, text: &mut TextEngine, st: &mut UiState) {
    let s = st.scale;
    let pal = st.palette;
    let (vw, vh) = (surf.width() as i32, surf.height() as i32);
    let view_lw = vw as f32 / s;
    // Two columns when they fit next to a scroll bar, else the right column goes under the left.
    let stacked = view_lw < TWO_COL_W;
    let lay_w = if stacked { (view_lw - BAR_W).max(ONE_COL_W) } else { view_lw - BAR_W };
    let need_w = if stacked { ONE_COL_W } else { TWO_COL_W - BAR_W };
    let message = st.message.clone();
    // A second pass only when the content got shorter and the old offset ran past its end.
    for _ in 0..2 {
        st.hits.clear();
        surf.clear(pal.bg);
        let mut p = Painter::new(surf, text, s, pal);
        p.ox = st.scroll.x;
        p.oy = st.scroll.y;
        p.w = lay_w;
        p.stacked = stacked;
        p.bottom = STRIP_H;
        match st.tab {
            Tab::Input => input_tab(&mut p, st),
            Tab::Keyboard => keyboard_tab(&mut p, st),
            Tab::Frames => frames_tab(&mut p, st),
            Tab::System => system_tab(&mut p, st),
            Tab::Overview => overview_tab(&mut p, st),
        }
        let content_lh = p.bottom + 16.0 + if message.is_some() { MSG_H } else { 0.0 };
        let mut sc = Scroll {
            content_w: (need_w * s).round() as i32,
            content_h: (content_lh * s).round() as i32,
            view_w: vw,
            view_h: vh,
            top: (STRIP_H * s).round() as i32,
            bar: border(BAR_W, s),
            ..st.scroll
        };
        let moved = sc.clamp();
        st.scroll = sc;
        if moved {
            continue;
        }
        // Content hits only where the content shows: not under the strip or the bars.
        let (aw, ah) = sc.avail();
        let view = (0, sc.top, aw, ah - sc.top);
        st.hits = st.hits.iter().filter_map(|&(r, a)| clip(r, view).map(|r| (r, a))).collect();
        // Column rule of the Input tab's two columns, from the strip to the end of the content
        // (or of the view, when that is longer). The Frames tab's columns have their own
        // edges and the System tab's CCD strip runs across the whole width.
        if !stacked && matches!(st.tab, Tab::Input | Tab::Keyboard) {
            let to = (content_lh - if message.is_some() { MSG_H } else { 0.0 }).max((ah + sc.y) as f32 / s);
            p.rect(RIGHT_X - 12.0, STRIP_H, 1.0, to - STRIP_H, pal.line);
        }
        // Pinned parts: no scroll offset.
        p.ox = 0;
        p.oy = 0;
        strip(&mut p, st, vw as f32 / s);
        let ah_l = ah as f32 / s;
        if let Some((msg, err)) = &message {
            let aw_l = aw as f32 / s;
            let room = (aw_l - 28.0).max(0.0);
            p.rect(0.0, ah_l - MSG_H, aw_l, MSG_H, pal.panel);
            let shown = ellipsize(msg, room, &mut |t| p.measure(t, 12.0, false));
            p.text_clip(14.0, ah_l - MSG_H + 5.0, room, &shown, 12.0, false, if *err { pal.bad } else { pal.good });
        }
        for (track, thumb) in [sc.v_bar(), sc.h_bar()].into_iter().flatten() {
            p.fill(track, pal.panel);
            p.fill(thumb, pal.muted);
        }
        if let (Some(_), Some(_)) = (sc.v_bar(), sc.h_bar()) {
            p.fill((aw, ah, sc.bar, sc.bar), pal.panel);
        }
        break;
    }
}

/// `r` cut to `view`, `None` when nothing is left.
fn clip(r: PRect, view: PRect) -> Option<PRect> {
    let x0 = r.0.max(view.0);
    let y0 = r.1.max(view.1);
    let x1 = (r.0 + r.2).min(view.0 + view.2);
    let y1 = (r.1 + r.3).min(view.1 + view.3);
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

/// The pinned tab strip across the whole view; the title only where it clears the tabs.
fn strip(p: &mut Painter<'_>, st: &mut UiState, view_lw: f32) {
    let pal = p.pal;
    p.rect(0.0, 0.0, view_lw, STRIP_H, pal.panel);
    let (dy, dh) = nfua_probe_core::card::divider(STRIP_H, p.s);
    p.fill((0, dy, (view_lw * p.s).round() as i32, dh), pal.line);
    let tabs = st.layout.tabs();
    // The full labels, or the short ones when the full row does not fit this view.
    let mut labels: Vec<&str> = tabs.iter().map(|(_, en, _)| tr(en)).collect();
    let mut rects = tab_rects(&labels.iter().map(|l| p.measure(l, 13.0, true)).collect::<Vec<_>>());
    if tabs_end(&rects) > view_lw - 8.0 {
        labels = tabs.iter().map(|(_, _, short)| tr(short)).collect();
        rects = tab_rects(&labels.iter().map(|l| p.measure(l, 13.0, true)).collect::<Vec<_>>());
    }
    for (((tab, _, _), label), &(x, w)) in tabs.iter().zip(&labels).zip(&rects) {
        let on = st.tab == *tab;
        let r = p.rect(x, 4.0, w, 32.0, if on { pal.bg } else { pal.panel });
        if on {
            p.rect(x, 4.0, w, 2.0, pal.accent);
        }
        p.text(x + 14.0, 12.0, label, 13.0, true, if on { pal.text } else { pal.muted });
        st.hits.push((r, Action::Tab(*tab)));
    }
    let tabs_end = tabs_end(&rects);
    let title = tr("NFUA Latency Probe");
    let title_x = view_lw - 14.0 - p.measure(title, 12.0, false);
    let logo_x = title_x - LOGO_GAP - LOGO_W;
    if logo_x >= tabs_end + 8.0 {
        p.logo(logo_x, 9.0, LOGO_W);
        p.text(title_x, 11.0, title, 12.0, false, pal.muted);
    }
}

/// Colour of a display stack: direct scan-out is the good case.
pub fn stack_colour(d: DisplayStack) -> Rgb {
    match d {
        DisplayStack::X11Direct => GOOD,
        DisplayStack::X11Composited => WARN,
        DisplayStack::XWayland => BAD,
    }
}

/// Colour of an acceleration state: flat is the good case, unreadable is muted.
pub fn accel_colour(a: &MouseAccelState) -> Rgb {
    match a.tone() {
        Some(Tone::Good) => GOOD,
        Some(Tone::Warn) => WARN,
        Some(Tone::Bad) => BAD,
        None => MUTED,
    }
}

/// The Input tab's pill: `Accel · Flat 1:1 · 0.00`.
pub fn accel_pill(t: Tr<'_>, a: &MouseAccelState, lang: &str) -> String {
    format!("{} · {}", t("Accel"), a.text(lang))
}

/// Logical top-left of the Input tab's three pills of widths `ws` (0 = not drawn) and how far
/// the content under them moves down: all on one row at y 96 when they fit in the headline
/// width, else the third one alone on a second row.
pub fn pill_row(ws: [f32; 3]) -> ([(f32, f32); 3], f32) {
    let gap = |w: f32| if w > 0.0 { w + 8.0 } else { 0.0 };
    let x1 = 20.0 + gap(ws[0]);
    let x2 = x1 + gap(ws[1]);
    if ws[2] <= 0.0 || x2 + ws[2] <= 20.0 + HEADLINE_W {
        ([(20.0, 96.0), (x1, 96.0), (x2, 96.0)], 0.0)
    } else {
        ([(20.0, 96.0), (x1, 96.0), (20.0, 122.0)], PILL_ROW_H)
    }
}

/// The second pill row's height.
pub const PILL_ROW_H: f32 = 26.0;

/// Label and value; the value is right-aligned at `x + 270` unless it would run into the label.
fn kv(p: &mut Painter<'_>, x: f32, y: f32, k: &str, v: &str, vc: Rgb) {
    let pal = p.pal;
    let kw = p.text_clip(x, y, KEY_W, k, 12.0, false, pal.muted);
    let vw = p.measure(v, 12.0, true);
    if x + 270.0 - vw >= x + kw + 10.0 {
        p.text_right(x + 270.0, y, v, 12.0, true, vc);
    } else {
        p.text_clip(x + kw + 10.0, y, 560.0 - kw, v, 12.0, true, vc);
    }
}

fn input_tab(p: &mut Painter<'_>, st: &mut UiState) {
    let pal = p.pal;
    let inp = &st.input;
    let src = inp.headline();
    let now = st.now_ns.max(inp.last_ns);
    // Live Hz while measuring; a locked run shows the rate it sustained (taking the hand off the
    // mouse does not fade it).
    let live = src.poll.live_hz(now);
    let hz = if inp.bench.records() && live > 0.0 { live } else { src.sustained_hz() };
    let w = p.text(20.0, 52.0, &format!("{hz:.0} {}", tr("Hz")), 28.0, true, pal.text);
    if let Some(t) = src.poll.tier() {
        p.text(28.0 + w, 66.0, &tr("{0} Hz tier").replace("{0}", &t.to_string()), 13.0, false, pal.muted);
    }
    let (badge, bc) = match inp.source() {
        Source::Kernel => (tr("Kernel µs"), pal.good),
        Source::Delivery => (tr("X server (delivery)"), pal.warn),
    };
    // Clock, display stack and mouse acceleration pills; the last one goes under the others
    // when the row is too narrow for it in this language.
    let stack = st.display.map(|d| (tr(d.label()), pal.stack_colour(d)));
    let accel = st.accel.as_ref().map(|a| (accel_pill(&tr, a, crate::strings::lang()), pal.accel_colour(a)));
    let pill_w = |p: &mut Painter<'_>, l: Option<&str>| l.map_or(0.0, |l| p.measure(l, 11.0, true) + 16.0);
    let widths = [pill_w(p, Some(badge)), pill_w(p, stack.map(|s| s.0)), pill_w(p, accel.as_ref().map(|a| a.0.as_str()))];
    let (at, dy) = pill_row(widths);
    p.badge(at[0].0, at[0].1, badge, bc);
    if let Some((l, c)) = stack {
        p.badge(at[1].0, at[1].1, l, c);
    }
    if let Some((l, c)) = &accel {
        p.badge(at[2].0, at[2].1, l, *c);
    }
    let bx = at[2].0 + widths[2] + if widths[2] > 0.0 { 8.0 } else { 0.0 };
    if let Some(name) = &st.replay_name {
        p.text_clip(bx, at[2].1 + 3.0, (20.0 + HEADLINE_W - bx).max(0.0), &format!("{} · {name}", tr("Replay")), 11.0, false, pal.muted);
    }
    // Headline.
    let miss_c = if src.missing.missing == 0 { pal.good } else { pal.bad };
    p.text_clip(20.0, 124.0 + dy, HEADLINE_W, &headline(src), 13.0, true, miss_c);

    // Stats.
    let y0 = 150.0 + dy;
    stat_rows(p, inp, 20.0, y0);
    if inp.overflow > 0 {
        p.text(20.0, y0 + 82.0, tr("probe fell behind, not a mouse fault"), 11.0, false, pal.warn);
    }

    // Interval histogram 540×170 over 0..4·T.
    let (hx, hy, hw, hh) = (20.0, 256.0 + dy, 580.0, 170.0);
    p.text(hx, hy - 18.0, tr("Report intervals"), 12.0, true, pal.text);
    let lb = p.button(hx + hw - LOG_W, hy - 22.0, LOG_W, tr("Log scale"), st.log_y);
    st.hits.push((lb, Action::ToggleLog));
    hist(p, hx, hy, hw, hh, src, st.log_y);

    // Events per wakeup (XI2 bursts).
    let (bx, by, bw2, bh) = (20.0, 470.0 + dy, 580.0, 70.0);
    p.text(bx, by - 18.0, tr("Events per wakeup"), 12.0, true, pal.text);
    bursts(p, inp, bx, by, bw2, bh);
    stats_right_column(p, st, by + bh);
}

/// The eight label/value rows of the input numbers, two per line from `(x, y)`.
fn stat_rows(p: &mut Painter<'_>, inp: &InputStats, x: f32, y0: f32) {
    let pal = p.pal;
    let src = inp.headline();
    let miss_c = if src.missing.missing == 0 { pal.good } else { pal.bad };
    let lat = &inp.matcher.latency;
    let rows: [(&str, String, Rgb); 8] = [
        (tr("Packets"), fmt_count(src.packets), pal.text),
        (tr("Missing"), format!("{} ({} %)", fmt_count(src.missing.missing), fdec(nfua_probe_core::stats::missing_share(src.missing.missing, src.packets) * 100.0, 4)), miss_c),
        (tr("Overflow"), fmt_count(inp.overflow), if inp.overflow == 0 { pal.text } else { pal.warn }),
        ("p50 / p99 / p99.9", format!("{} / {} / {}", fmt_num(src.intervals.percentile(0.5)), fmt_num(src.intervals.percentile(0.99)), fmt_us(src.intervals.percentile(0.999))), pal.text),
        (tr("Jitter σ"), src.intervals.stddev().map_or("—".into(), |v| format!("{} {}", fdec(v, 1), tr("µs"))), pal.text),
        (tr("Stability"), src.stability().map_or("—".into(), |v| format!("{} %", fdec(v * 100.0, 2))), pal.text),
        (tr("Kernel → app"), if lat.count() > 0 { format!("{} / {} / {}", lat.percentile(0.5).unwrap_or(0), lat.percentile(0.99).unwrap_or(0), fmt_us(lat.percentile(0.999))) } else { "—".into() }, pal.accent),
        (tr("Events per wakeup"), inp.events_per_wakeup().map_or("—".into(), |v| fdec(v, 2)), pal.text),
    ];
    for (i, (k, v, c)) in rows.iter().enumerate() {
        let col = (i % 2) as f32;
        let row = (i / 2) as f32;
        kv(p, x + col * 290.0, y0 + row * 20.0, k, v, *c);
    }
}

/// Tail sum (`32+`) and maximum column value for the burst bar chart (B14).
pub fn burst_scale(bursts: &[u64; BURST_BUCKETS]) -> (u64, u64) {
    let cols = 33usize;
    let tail: u64 = bursts[cols - 1..BURST_BUCKETS].iter().sum();
    let maxb = bursts[1..cols - 1].iter().copied().max().unwrap_or(0).max(tail).max(1);
    (tail, maxb)
}

/// Bars of XI2 events per wakeup (1 … 32+), square-root scaled.
fn bursts(p: &mut Painter<'_>, inp: &InputStats, bx: f32, by: f32, bw2: f32, bh: f32) {
    let pal = p.pal;
    p.rect(bx, by, bw2, bh, pal.panel);
    let cols = 33usize;
    let (tail, maxb) = burst_scale(&inp.bursts);
    for (i, &bucket) in inp.bursts.iter().enumerate().take(cols).skip(1) {
        let c = if i == cols - 1 { tail } else { bucket };
        if c == 0 {
            continue;
        }
        let colw = bw2 / cols as f32;
        let h = (bh - 4.0) * (c as f32 / maxb as f32).sqrt();
        p.rect(bx + i as f32 * colw + 1.0, by + bh - h, colw - 2.0, h, if i == 1 { pal.good } else { pal.accent });
    }
    p.text(bx + 4.0, by + bh + 4.0, "1", 10.0, false, pal.muted);
    p.text_right(bx + bw2 - 2.0, by + bh + 4.0, "32+", 10.0, false, pal.muted);
}

/// The Input tab's right column (under the charts, which end at `charts_end`, when the view is
/// narrow).
fn stats_right_column(p: &mut Painter<'_>, st: &mut UiState, charts_end: f32) {
    let pal = p.pal;
    let inp = &st.input;
    let src = inp.headline();
    let (rx, top) = if p.stacked { (20.0, charts_end + 34.0) } else { (RIGHT_X, 52.0) };
    p.text(rx, top, tr("Pointers"), 13.0, true, pal.text);
    let mut y = top + 22.0;
    let auto_on = inp.source_id.is_none();
    let r = p.button(rx, y, COL_W, tr("Auto (first that moves)"), auto_on);
    st.hits.push((r, Action::Pointer(None)));
    y += 30.0;
    let pointers: Vec<XiPointer> = inp.pointers.clone();
    for ptr in pointers.iter().take(6) {
        let on = inp.source_id == Some(ptr.id);
        let suffix = if st.card { None } else { Some(node_suffix(ptr.node.as_deref())) };
        let label = pointer_label(&ptr.name, suffix.as_deref(), 320.0 - BUTTON_PAD, &mut |t| p.measure(t, 12.0, false));
        let r = p.button(rx, y, 320.0, &label, on);
        st.hits.push((r, Action::Pointer(Some(ptr.id))));
        y += 30.0;
    }
    y += 6.0;
    match &inp.kernel_state {
        KernelState::On => {}
        KernelState::NoAccess => {
            p.text(rx, y, tr("Kernel timestamps: off"), 12.0, true, pal.warn);
            y += 18.0;
            y = wrap(p, rx, y, 320.0, tr("Pointer node not readable. Install the opt-in mouse rule (71-nfua-pointer-uaccess) for µs kernel stamps."), 11.0, pal.muted);
        }
        KernelState::NoNode if inp.xwayland => {
            p.text(rx, y, tr("Kernel timestamps: off"), 12.0, true, pal.muted);
            y += 18.0;
            y = wrap(p, rx, y, 320.0, tr("XWayland shows no kernel node: move the mouse to find it among the readable pointers, or install the opt-in mouse rule (71-nfua-pointer-uaccess)."), 11.0, pal.muted);
        }
        KernelState::NoNode => {
            p.text(rx, y, tr("Kernel timestamps: off"), 12.0, true, pal.muted);
            y += 18.0;
            y = wrap(p, rx, y, 320.0, tr("This pointer has no kernel node (XTEST, virtual or remote)."), 11.0, pal.muted);
        }
        KernelState::Error(e) => {
            p.text(rx, y, tr("Kernel timestamps: off"), 12.0, true, pal.bad);
            y += 18.0;
            // The reason is the system's own text; a card never carries it (it can name paths).
            if !st.card && !e.is_empty() {
                let e = nfua_probe_core::strings::error_summary(crate::strings::lang(), e);
                p.text_clip(rx, y, 320.0, &e, 11.0, false, pal.muted);
                y += 16.0;
            }
        }
    }
    let configured = st.configured.clone().or_else(|| inp.node.as_deref().and_then(configured_rate));
    if let Some(rate) = configured {
        p.text_clip(rx, y + 4.0, 320.0, &format!("{} {rate}", tr("Configured")), 11.0, false, pal.muted);
        y += 20.0;
    }
    // Motion meter.
    y = y.max(top + 278.0);
    let motion = src.missing.motion_per_report();
    p.text(rx, y, tr("Sustained motion"), 12.0, true, pal.text);
    p.rect(rx, y + 20.0, 320.0, 12.0, pal.panel);
    let frac = (motion / 8.0).clamp(0.0, 1.0) as f32;
    p.rect(rx, y + 20.0, 320.0 * frac, 12.0, if src.missing.sustained() { pal.good } else { pal.warn });
    p.rect(rx + 80.0, y + 18.0, 1.0, 16.0, pal.text);
    p.text(rx, y + 38.0, if src.packets == 0 { tr("Move the mouse in fast circles.") } else if src.missing.sustained() { tr("Sustained motion") } else { tr("Keep circling faster") }, 11.0, false, pal.muted);
    // The 20 s benchmark: its button(s) and status strip.
    let lang = crate::strings::lang();
    let bench = inp.bench;
    let packets = src.packets;
    let yb = y + 66.0;
    let primary = bench.primary_label(lang);
    let prominent = !bench.running();
    let r = match bench.live_label(lang) {
        Some(live) => {
            let r = p.button(rx + COL_W - HALF_W, yb, HALF_W, live, false);
            st.hits.push((r, Action::BenchLive));
            p.button(rx, yb, HALF_W, primary, prominent)
        }
        None => p.button(rx, yb, COL_W, primary, prominent),
    };
    st.hits.push((r, Action::BenchPrimary));
    let view = bench.view(st.now_ns.max(st.input.last_ns), packets, lang);
    bench_strip(p, rx, yb + 34.0, &view);
    let yb = yb + 34.0 + STRIP_BOX_H + 8.0;
    let r = p.button(rx, yb, HALF_W, tr("Export proof card"), false);
    st.hits.push((r, Action::Export));
    let label = if st.validating { tr("Validating…") } else { tr("Validate online") };
    let r = p.button(rx + COL_W - HALF_W, yb, HALF_W, label, st.validated.is_some() || st.validating || st.input.bench.complete());
    st.hits.push((r, Action::Validate));
    let r = p.button(rx, yb + 34.0, RESET_W, tr("Reset"), false);
    st.hits.push((r, Action::Reset));
    let r = p.button(rx + COL_W - WIDE_W, yb + 34.0, WIDE_W, tr("HUD heartbeat"), st.frames.hud);
    st.hits.push((r, Action::Hud));
    // Validation readiness: what is still missing, live (5 s and 20 000 reports).
    let mut ny = yb + 68.0;
    if let Some((line, c)) = readiness_line(st, crate::strings::lang()) {
        ny = wrap(p, rx, ny, COL_W, &line, 11.0, c) + 4.0;
    }
    wrap(p, rx, ny, 320.0, tr("Kernel timestamps are exact to 1 µs and land on 125 µs USB micro-frames; controller interrupt batching adds some spread."), 10.0, pal.muted);
}

/// Colour of a benchmark tone.
pub fn bench_colour(t: BenchTone) -> Rgb {
    Palette::DARK.bench_colour(t)
}

/// The benchmark's status strip at `(x, y)`: a bold first line, a second line and a 3 px
/// progress bar along the bottom, framed in the state's colour.
fn bench_strip(p: &mut Painter<'_>, x: f32, y: f32, v: &BenchView) {
    let pal = p.pal;
    let c = pal.bench_colour(v.tone);
    let frame = if v.tone == BenchTone::Muted { pal.line } else { c };
    p.rect(x, y, COL_W, STRIP_BOX_H, pal.panel);
    if let Some(f) = v.progress {
        let w = ((COL_W - 2.0) * f.clamp(0.0, 1.0) as f32).max(0.0);
        if w > 0.0 {
            p.rect(x + 1.0, y + STRIP_BOX_H - 4.0, w, 3.0, c);
        }
    }
    p.frame(x, y, COL_W, STRIP_BOX_H, frame);
    let room = COL_W - 2.0 * STRIP_PAD;
    p.text_clip(x + STRIP_PAD, y + 5.0, room, &v.title, 11.0, true, if v.tone == BenchTone::Muted { pal.text } else { c });
    p.text_clip(x + STRIP_PAD, y + 21.0, room, &v.detail, 11.0, false, if v.tone == BenchTone::Muted { pal.muted } else { pal.text });
}

/// The live line under `Validate online`: what the run still needs (amber) or that it is ready
/// (green); nothing once validated, while a request runs or while a benchmark runs (its strip
/// says it all).
pub fn readiness_line(st: &UiState, lang: &str) -> Option<(String, Rgb)> {
    if st.validated.is_some() || st.validating || st.card || st.input.bench.running() {
        return None;
    }
    let n = crate::card::input_numbers(&st.input);
    Some(match nfua_probe_core::validate::readiness(&n, st.replay_name.is_some(), &st.api_base) {
        Ok(()) => (nfua_probe_core::validate::ready_message(lang).to_string(), st.palette.good),
        Err(n) => (n.message(lang), st.palette.warn),
    })
}

/// What a [`Painter::button`] label may not use of the button width: 6 px padding each side plus
/// 1 px headroom for rounding at fractional scales.
pub const BUTTON_PAD: f32 = 13.0;

/// `event7` for `/dev/input/event7`, `—` without a node.
pub fn node_suffix(node: Option<&str>) -> String {
    node.map_or_else(|| "—".to_string(), |n| n.rsplit('/').next().unwrap_or(n).to_string())
}

/// Drop a word run the driver repeated: `Endgame Gear Endgame Gear XM2` → `Endgame Gear XM2`
/// (case-insensitive, anywhere in the name). Whitespace is normalised to single spaces.
pub fn dedupe_name(name: &str) -> String {
    let mut words: Vec<&str> = name.split_whitespace().collect();
    let mut i = 0;
    while i < words.len() {
        let max_k = (words.len() - i) / 2;
        let rep = (1..=max_k).rev().find(|&k| (0..k).all(|j| words[i + j].eq_ignore_ascii_case(words[i + k + j])));
        match rep {
            Some(k) => {
                words.drain(i + k..i + 2 * k);
            }
            None => i += 1,
        }
    }
    words.join(" ")
}

/// Button label `name · eventN` no wider than `max_w` (as `measure` reports it). The name is
/// de-duplicated and, when still too long, shortened in the middle (`Endgame Gear…Wireless`);
/// the ` · eventN` suffix is always kept whole. `suffix = None` gives the name alone.
pub fn pointer_label(name: &str, suffix: Option<&str>, max_w: f32, measure: &mut dyn FnMut(&str) -> f32) -> String {
    let name = dedupe_name(name);
    let tail = suffix.map_or(String::new(), |s| format!(" · {s}"));
    let full = format!("{name}{tail}");
    if measure(&full) <= max_w {
        return full;
    }
    let chars: Vec<char> = name.chars().collect();
    let build = |keep: usize| {
        let head: String = chars[..keep.div_ceil(2)].iter().collect();
        let end: String = chars[chars.len() - keep / 2..].iter().collect();
        format!("{}…{}{tail}", head.trim_end(), end.trim_start())
    };
    // Widest `keep` that fits (width grows with `keep`, so a binary search finds it).
    let (mut lo, mut hi) = (0usize, chars.len().saturating_sub(1));
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if measure(&build(mid)) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    build(lo)
}

/// `Configured 8000 Hz (bInterval 1, 480 Mbps)` for an event node.
pub fn configured_rate(node: &str) -> Option<String> {
    let name = std::path::Path::new(node).file_name()?.to_str()?.to_string();
    let dev = std::path::Path::new("/sys/class/input").join(name).join("device");
    let r = crate::evdev::usb_rate_of(&dev)?;
    Some(format!("{} {} (bInterval {}, {} {})", r.hz, tr("Hz"), r.b_interval, r.speed_mbps, tr("Mbps")))
}

fn wrap(p: &mut Painter<'_>, x: f32, mut y: f32, w: f32, t: &str, pt: f32, c: Rgb) -> f32 {
    let mut line = String::new();
    for word in t.split(' ') {
        let cand = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
        if p.measure(&cand, pt, false) > w && !line.is_empty() {
            p.text(x, y, &line, pt, false, c);
            y += pt + 5.0;
            line = word.to_string();
        } else {
            line = cand;
        }
    }
    if !line.is_empty() {
        p.text(x, y, &line, pt, false, c);
        y += pt + 5.0;
    }
    y
}

/// Interval histogram over `0..4·T` µs, one bucket range per physical pixel column.
fn hist(p: &mut Painter<'_>, lx: f32, ly: f32, lw: f32, lh: f32, src: &SourceStats, log_y: bool) {
    let pal = p.pal;
    let r = p.rect(lx, ly, lw, lh, pal.panel);
    p.frame(lx, ly, lw, lh, pal.line);
    let target_us = src.poll.target_ns().map_or(1000, |t| (t / 1000).max(1)) as usize;
    let range = target_us * 4;
    let b = border(1.0, p.s);
    let (x0, y0, w, h) = (r.0 + b, r.1 + b, r.2 - 2 * b, r.3 - 2 * b);
    if w <= 1 || h <= 1 {
        return;
    }
    // Sum buckets per column; the last column also holds everything beyond the range.
    let mut cols = vec![0u64; w as usize];
    for (c, slot) in cols.iter_mut().enumerate() {
        let a = c * range / w as usize;
        let z = ((c + 1) * range / w as usize).max(a + 1);
        *slot = src.intervals.count_range(a, z);
    }
    let over = src.intervals.count_range(range, crate::hist::LINEAR) + src.intervals.overflow();
    let max = cols.iter().copied().max().unwrap_or(0).max(1);
    let scale = |v: u64| -> i32 {
        if v == 0 {
            return 0;
        }
        let f = if log_y { (v as f64).ln_1p() / (max as f64).ln_1p() } else { v as f64 / max as f64 };
        ((f * f64::from(h - 2)).round() as i32).max(1)
    };
    // Target line at T, behind the bars.
    let tx = x0 + (target_us as i64 * i64::from(w) / range as i64) as i32;
    p.fill((tx, y0, border(1.0, p.s), h), pal.line);
    for (c, &v) in cols.iter().enumerate() {
        let bh = scale(v);
        if bh > 0 {
            let us = c * range / w as usize;
            let colour = if us.abs_diff(target_us) <= target_us / 8 { pal.good } else if us > target_us * 3 / 2 { pal.bad } else { pal.accent };
            p.fill((x0 + c as i32, y0 + h - bh, 1, bh), colour);
        }
    }
    if over > 0 {
        let oh = scale(over.min(max));
        let ow = border(4.0, p.s);
        p.fill((x0 + w - ow, y0 + h - oh, ow, oh), pal.bad);
    }
    p.text(lx + 4.0, ly + lh + 4.0, "0", 10.0, false, pal.muted);
    p.text_right(lx + lw * 0.25 + 30.0, ly + lh + 4.0, &format!("T = {target_us} {}", tr("µs")), 10.0, false, pal.text);
    p.text_right(lx + lw - 2.0, ly + lh + 4.0, &format!("{range} {}", tr("µs")), 10.0, false, pal.muted);
}

/// Refresh rate for the Shutter helper: RandR period, else last proof's measured rate on the
/// selected monitor, else 60 Hz (BUG-07).
pub fn shutter_hz(f: &FramesState) -> f64 {
    let crtc = f.crtcs.get(f.monitor);
    if let Some(p) = crtc.map(|c| c.period_ns).filter(|&p| p > 0) {
        return 1e9 / p as f64;
    }
    if let Some(p) = f.last.as_ref().filter(|o| crtc.is_none_or(|c| o.crtc == *c)).and_then(|o| o.measured_period_ns).filter(|&p| p > 0) {
        return 1e9 / p as f64;
    }
    60.0
}

fn warning_text(t: Tr<'_>, w: &Warning) -> &'static str {
    match w {
        Warning::Compositor => t("A compositor is running: frames are copied, not flipped."),
        Warning::NeverFlipped => t("Present never flipped (copy path)."),
        Warning::Vrr => t("Variable refresh is on. Fix: gsync off"),
        Warning::TearFree => t("TearFree is on: it adds a copy."),
        Warning::ForcePipeline => t("ForceCompositionPipeline is set in the X config."),
        Warning::NoVblank => t("The X server gives no VBlank counter. No proof is possible here."),
    }
}

fn frames_tab(p: &mut Painter<'_>, st: &mut UiState) {
    let pal = p.pal;
    let f = st.frames.clone();
    p.text(20.0, 52.0, tr("Monitor"), 13.0, true, pal.text);
    let mut y = 74.0;
    for (i, c) in f.crtcs.iter().enumerate().take(4) {
        let measured = f.last.as_ref().filter(|o| o.crtc == *c).and_then(|o| o.measured_period_ns);
        let randr = if c.period_ns > 0 { format!("{} {}", fdec(1e9 / c.period_ns as f64, 3), tr("Hz")) } else { "—".into() };
        let label = format!(
            "{}×{} +{}+{} · RandR {}{}",
            c.w,
            c.h,
            c.x,
            c.y,
            randr,
            measured.map_or(String::new(), |m| format!(" · {} {} {}", tr("Measured"), fdec(1e9 / m as f64, 3), tr("Hz")))
        );
        let r = p.button(20.0, y, 560.0, &label, f.monitor == i);
        st.hits.push((r, Action::Monitor(i)));
        y += 30.0;
    }
    y += 8.0;
    kv(p, 20.0, y, tr("Backend"), f.backend, pal.text);
    y += 26.0;
    for w in &f.warnings {
        p.square(20.0, y + 4.0, pal.bad);
        p.text_clip(34.0, y, 560.0, warning_text(&tr, w), 12.0, false, pal.bad);
        y += 20.0;
    }
    // Options (under the monitor list when the view is narrow).
    let (ox, mut oy) = if p.stacked { (20.0, y + 6.0) } else { (RIGHT_X, 52.0) };
    let r = p.button(ox, oy, COL_W, &sweep_label(&tr, f.sweep), false);
    st.hits.push((r, Action::Sweep));
    oy += 32.0;
    let r = p.button(ox, oy, HALF_W, tr("Late latch"), f.latch);
    st.hits.push((r, Action::Latch));
    let r = p.button(ox + COL_W - HALF_W, oy, HALF_W, tr("Hide cursor"), f.hide_cursor);
    st.hits.push((r, Action::HideCursor));
    oy += 32.0;
    let r = p.button(ox, oy, 40.0, "−", false);
    st.hits.push((r, Action::StepDown));
    p.text_clip(ox + 50.0, oy + 5.0, SPEED_W, &speed_label(&tr, f.step), 12.0, false, pal.text);
    let r = p.button(ox + COL_W - 40.0, oy, 40.0, "+", false);
    st.hits.push((r, Action::StepUp));
    oy += 32.0;
    let hz = shutter_hz(&f);
    let sh = SHUTTERS[f.shutter % SHUTTERS.len()];
    let r = p.button(ox, oy, COL_W, &shutter_label(&tr, hz, sh), false);
    st.hits.push((r, Action::Shutter));
    oy += 32.0;
    let r = p.button(ox, oy, COL_W, tr("HUD heartbeat"), f.hud);
    st.hits.push((r, Action::Hud));
    oy += 44.0;
    let r = p.rect(ox, oy, COL_W, 40.0, pal.cta_bg);
    p.frame(ox, oy, COL_W, 40.0, pal.accent);
    let tw = p.measure(tr("Start proof"), 15.0, true);
    p.text(ox + (COL_W - tw) / 2.0, oy + 10.0, tr("Start proof"), 15.0, true, pal.cta_text);
    st.hits.push((r, Action::StartProof));
    p.text(ox, oy + 48.0, tr("Esc exits the proof."), 11.0, false, pal.muted);

    // Results.
    let ry = if p.stacked { oy + 80.0 } else { y.max(250.0) + 10.0 };
    p.text(20.0, ry, tr("Result"), 13.0, true, pal.text);
    let Some(o) = &f.last else {
        p.text(20.0, ry + 24.0, tr("No proof yet."), 12.0, false, pal.muted);
        let lang = crate::strings::lang();
        p.badge(20.0, ry + 48.0, &FrameVerdict::Waiting.badge(lang), pal.muted);
        wrap(p, 20.0, ry + 78.0, 560.0, tr("Start proof: every VBlank stamp is checked against the refresh period; a gap over 1.5 periods is a skip."), 11.0, pal.muted);
        return;
    };
    let s = &o.stats;
    let (verdict, vc) = match (s.verdict(PROOF_MIN_NS), o.ended) {
        (Verdict::Skips(n), _) if !o.complete() => (format!("{} ({n} {})", tr("Incomplete"), nfua_probe_core::frames::skips_word(crate::strings::lang(), n).to_lowercase()), pal.bad),
        (Verdict::Skips(n), _) => (format!("{n} {}", nfua_probe_core::frames::skips_word(crate::strings::lang(), n).to_lowercase()), pal.bad),
        (Verdict::NoVblank, _) => (tr("no hardware VBlank").to_string(), pal.bad),
        // Cut short by a display change: whatever came before proves nothing whole.
        (_, EndReason::Aborted(a)) => (format!("{}: {}", tr("Incomplete"), tr(a.reason())), pal.warn),
        (Verdict::ZeroSkip, _) => (tr("ZERO SKIP").to_string(), pal.good),
        (Verdict::Running, _) => (format!("{} {sec} < 10 {sec}", fdec(s.covered_ns() as f64 / 1e9, 1), sec = tr("s")), pal.warn),
    };
    p.text(20.0, ry + 22.0, &verdict, 24.0, true, vc);
    // The frame-skip detector: its badge from the same VBlank stamps and the proof's state.
    let fv = s.skip.verdict(o.scanout_path(st.display), o.context());
    let tc = pal.tone_colour(fv.tone());
    p.badge(20.0, ry + 58.0, &fv.badge(crate::strings::lang()), tc);
    for (i, (k, v)) in skip_rows(o, false).iter().enumerate() {
        let c = if i == 0 && s.skip.confirmed_skips() > 0 { pal.bad } else { pal.text };
        kv(p, 20.0 + (i % 2) as f32 * 290.0, ry + 88.0 + (i / 2) as f32 * 20.0, k, v, c);
    }
    let mut yy = ry + 140.0;
    let rows = [
        (tr("Backend"), format!("{} · {}", o.backend.label(), s.last_mode.map_or("—", |m| m.label()))),
        (tr("Missed"), s.missed.to_string()),
        (tr("Late"), s.late.to_string()),
        (tr("Discarded"), s.discarded.to_string()),
        (tr("Drift"), format!("{} {} {us} · σ {} {us}", tr("max"), fdec(s.drift_max_ns as f64 / 1000.0, 1), fdec(s.drift_sigma_ns() / 1000.0, 1), us = tr("µs"))),
        (tr("Slack"), format!("p50 {} · p99 {}", fmt_us(s.slack.percentile(0.5)), fmt_us(s.slack.percentile(0.99)))),
    ];
    for (i, (k, v)) in rows.iter().enumerate() {
        kv(p, 20.0 + (i % 2) as f32 * 290.0, yy + (i / 2) as f32 * 20.0, k, v, pal.text);
    }
    yy += 70.0;
    if !s.events.is_empty() {
        p.text(20.0, yy, tr("Last skips"), 12.0, true, pal.text);
        yy += 18.0;
        for e in s.events.iter().rev().take(8) {
            let what = match e.kind {
                SkipKind::Missed(n) => format!("{} ×{n}", tr("Missed")),
                SkipKind::Late => tr("Late").to_string(),
                SkipKind::Discarded => tr("Discarded").to_string(),
            };
            p.text(20.0, yy, &format!("#{} · MSC {} · {what}", e.frame, e.msc), 11.0, false, pal.bad);
            yy += 16.0;
        }
    }
}

// ---------------------------------------------------------------------------
// Keyboard / Rapid Trigger
// ---------------------------------------------------------------------------

/// `v` with `dec` decimals in the active language (`0,125` in Ukrainian).
pub fn fdec(v: f64, dec: usize) -> String {
    nfua_probe_core::strings::fmt_dec(crate::strings::lang(), v, dec)
}

/// `0.125 ms` (`dec` decimals).
fn fmt_ms(ns: u64, dec: usize) -> String {
    format!("{} {}", fdec(ns as f64 / 1e6, dec), tr("ms"))
}

/// A key delta in both units: `125 µs · 0.125 ms`.
pub fn fmt_delta(t: Tr<'_>, ns: u64) -> String {
    format!("{} {} · {} {}", (ns + 500) / 1000, t("µs"), fdec(ns as f64 / 1e6, 3), t("ms"))
}

/// The keyboard's headline rate: the measured tier, else the floor `≥ 1/min delta` on kernel
/// stamps; on a receipt clock only the delivery cadence `≈ 1/median`, never a USB rate.
pub fn key_rate_text(t: Tr<'_>, k: &KeyStats) -> (String, Rgb) {
    key_rate_text_pal(t, k, Palette::DARK)
}

fn key_rate_text_pal(t: Tr<'_>, k: &KeyStats, pal: Palette) -> (String, Rgb) {
    if let Some(tier) = k.tier() {
        (format!("{tier} {}", t("Hz")), pal.good)
    } else if let Some(f) = k.floor_hz() {
        (format!("≥ {f:.0} {}", t("Hz")), pal.text)
    } else if let Some(c) = k.receipt_clock().then(|| k.cadence_hz()).flatten() {
        (format!("≈ {c:.0} {}", t("Hz")), pal.warn)
    } else {
        (format!("— {}", t("Hz")), pal.muted)
    }
}

/// What the line under the rate says.
pub fn key_rate_note(t: Tr<'_>, k: &KeyStats) -> &'static str {
    if k.tier().is_some() {
        t("measured USB poll tier")
    } else if k.receipt_clock() && k.min_delta_ns.is_some() {
        t("delivery cadence on receipt: no USB rate")
    } else if k.min_delta_ns.is_some() {
        t("at least: roll two keys to find the poll period")
    } else {
        t("Roll two keys or mash to start.")
    }
}

/// The keyboard clock pill.
pub fn key_clock_pill(t: Tr<'_>, k: &KeyStats) -> (&'static str, Rgb) {
    key_clock_pill_pal(t, k, Palette::DARK)
}

fn key_clock_pill_pal(t: Tr<'_>, k: &KeyStats, pal: Palette) -> (&'static str, Rgb) {
    match k.clock {
        KeyClock::Kernel => (t("Kernel µs"), pal.good),
        KeyClock::Delivery | KeyClock::RawInputQpc => (t("X server (delivery)"), pal.warn),
    }
}

/// Chatter count and its colour: confirmed bounces in red, short taps alone only suspected.
fn chatter_text(k: &KeyStats, pal: Palette) -> (String, Rgb) {
    let suspected = k.suspected_chatter();
    let extra = if suspected > 0 { format!(" · {} {}", fmt_count(suspected), tr("suspected")) } else { String::new() };
    match k.chatter_min_ns {
        Some(m) if k.chatter > 0 => (format!("{} ({} {}){extra}", fmt_count(k.chatter), tr("min"), fmt_ms(m, 2)), pal.bad),
        _ if suspected > 0 => (format!("0{extra}"), pal.warn),
        _ => ("0".into(), if k.events > 0 { pal.good } else { pal.text }),
    }
}

/// The row labels that depend on the clock: a receipt clock has no USB report delta or rate.
fn key_delta_label(k: &KeyStats) -> &'static str {
    if k.receipt_clock() {
        tr("Min receipt delta")
    } else {
        tr("Min event delta")
    }
}

fn key_rate_label(k: &KeyStats) -> &'static str {
    if k.receipt_clock() {
        tr("Delivery cadence")
    } else {
        tr("Poll rate")
    }
}

/// Label and value inside a box of logical width `w`: the label clipped on the left, the value
/// right-aligned at `x + w`.
fn kv_in(p: &mut Painter<'_>, x: f32, y: f32, w: f32, k: &str, v: &str, vc: Rgb) {
    let pal = p.pal;
    let vw = p.measure(v, 12.0, true);
    p.text_clip(x, y, (w - vw - 8.0).max(0.0), k, 12.0, false, pal.muted);
    p.text_clip(x + (w - vw).max(0.0), y, w, v, 12.0, true, vc);
}

/// The keyboard's eight label/value rows, two per line from `(x, y0)`.
fn key_rows(p: &mut Painter<'_>, k: &KeyStats, x: f32, y0: f32) {
    let pal = p.pal;
    let (chatter, cc) = chatter_text(k, pal);
    let delivery = if k.delivery.count() > 0 {
        format!("{} / {}", k.delivery.percentile(0.5).unwrap_or(0), fmt_us(k.delivery.percentile(0.99)))
    } else {
        "—".into()
    };
    let rows: [(&str, String, Rgb); 8] = [
        (key_delta_label(k), k.min_delta_ns.map_or("—".into(), |d| fmt_delta(&tr, d)), pal.accent),
        (key_rate_label(k), key_rate_text_pal(&tr, k, pal).0, pal.text),
        (tr("Fastest tap"), k.fastest_tap_ns().map_or("—".into(), |d| fmt_ms(d, 1)), pal.accent),
        (tr("Mean tap"), k.mean_tap_ns().map_or("—".into(), |d| fmt_ms(d, 1)), pal.text),
        (tr("Chatter < 5 ms"), chatter, cc),
        (tr("Key → app"), delivery, pal.text),
        (tr("Key events"), fmt_count(k.events), pal.text),
        (tr("Taps"), fmt_count(k.taps), pal.text),
    ];
    for (i, (key, v, c)) in rows.iter().enumerate() {
        kv(p, x + (i % 2) as f32 * 290.0, y0 + (i / 2) as f32 * 20.0, key, v, *c);
    }
}

/// Bins of the rolling key-interval histogram: four per octave over 62.5 µs … 128 ms.
pub const KEY_BINS: usize = 44;

/// The last 256 key report intervals on a logarithmic axis, with the 8000 / 1000 / 125 Hz periods
/// marked.
fn key_hist(p: &mut Painter<'_>, lx: f32, ly: f32, lw: f32, lh: f32, k: &KeyStats) {
    let pal = p.pal;
    let r = p.rect(lx, ly, lw, lh, pal.panel);
    p.frame(lx, ly, lw, lh, pal.line);
    let b = border(1.0, p.s);
    let (x0, y0, w, h) = (r.0 + b, r.1 + b, r.2 - 2 * b, r.3 - 2 * b);
    if w <= KEY_BINS as i32 || h <= 2 {
        return;
    }
    for hz in [8000u32, 1000, 125] {
        let x = x0 + (keyboard::rolling_x(keyboard::tier_period_ns(hz) as f64) * f64::from(w)).round() as i32;
        p.fill((x, y0, border(1.0, p.s), h), pal.line);
    }
    let bins = k.rolling_bins(KEY_BINS);
    let max = bins.iter().copied().max().unwrap_or(0).max(1);
    let tier_bin = k.tier().map(|hz| keyboard::rolling_bin(keyboard::tier_period_ns(hz), KEY_BINS));
    let gap = border(1.0, p.s);
    for (i, &c) in bins.iter().enumerate() {
        if c == 0 {
            continue;
        }
        let a = x0 + (i as i64 * i64::from(w) / KEY_BINS as i64) as i32;
        let z = x0 + ((i as i64 + 1) * i64::from(w) / KEY_BINS as i64) as i32;
        let bh = ((f64::from(c) / f64::from(max)) * f64::from(h - 2)).round().max(1.0) as i32;
        p.fill((a + gap, y0 + h - bh, (z - a - 2 * gap).max(1), bh), if Some(i) == tier_bin { pal.good } else { pal.accent });
    }
    for (hz, label) in [(8000u32, "8000"), (1000, "1000"), (125, "125")] {
        let lxm = lx + keyboard::rolling_x(keyboard::tier_period_ns(hz) as f64) as f32 * lw;
        p.text(lxm + 4.0, ly + 4.0, &format!("{label} {}", tr("Hz")), 10.0, false, pal.muted);
    }
    p.text(lx + 4.0, ly + lh + 4.0, &format!("{} {}", fdec(62.5, 1), tr("µs")), 10.0, false, pal.muted);
    p.text_right(lx + lw - 2.0, ly + lh + 4.0, &format!("128 {}", tr("ms")), 10.0, false, pal.muted);
}

/// The recent key events: class, interval, tap and chatter, newest first. Never a key name.
fn key_log(p: &mut Painter<'_>, x: f32, mut y: f32, w: f32, k: &KeyStats, rows: usize) -> f32 {
    let pal = p.pal;
    if k.log.is_empty() {
        p.text(x, y, tr("No keys yet."), 11.0, false, pal.muted);
        return y + 16.0;
    }
    for e in k.log.iter().rev().take(rows) {
        let c = if e.chatter {
            pal.bad
        } else if e.suspect {
            pal.warn
        } else {
            pal.text
        };
        let arrow = if e.down { "↓" } else { "↑" };
        p.text(x, y, &format!("{arrow} {}", tr(e.class.label())), 11.0, true, c);
        let delta = match e.delta_ns {
            Some(d) => format!("+{} {}", fdec(d as f64 / 1e6, 3), tr("ms")),
            None if e.same_report => tr("same report").to_string(),
            None if e.ambiguous => tr("same batch?").to_string(),
            None => "—".into(),
        };
        p.text_clip(x + 90.0, y, 120.0, &delta, 11.0, false, if e.chatter { pal.bad } else { pal.muted });
        if let Some(t) = e.tap_ns {
            p.text_clip(x + 220.0, y, 170.0, &format!("{} {}", tr("tap"), fmt_ms(t, 1)), 11.0, false, c);
        }
        if e.chatter {
            p.text_clip(x + 400.0, y, (w - 400.0).max(0.0), tr("CHATTER"), 11.0, true, pal.bad);
        } else if e.suspect {
            p.text_clip(x + 400.0, y, (w - 400.0).max(0.0), tr("SUSPECTED"), 11.0, true, pal.warn);
        }
        y += 16.0;
    }
    y
}

fn keyboard_tab(p: &mut Painter<'_>, st: &mut UiState) {
    let pal = p.pal;
    let inp = st.input.clone();
    let k = &inp.keys;
    let (rate, rc) = key_rate_text_pal(&tr, k, pal);
    let w = p.text(20.0, 52.0, &rate, 28.0, true, rc);
    p.text_clip(28.0 + w, 66.0, (HEADLINE_W - 8.0 - w).max(0.0), key_rate_note(&tr, k), 13.0, false, pal.muted);
    let (clock, cc) = key_clock_pill_pal(&tr, k, pal);
    let (arm, ac) = if inp.kbd_armed { (tr("Measuring"), pal.good) } else { (tr("Paused: focus this tab"), pal.muted) };
    let bw = p.badge(20.0, 96.0, clock, cc);
    let aw = p.badge(28.0 + bw, 96.0, arm, ac);
    if let Some(name) = &st.replay_name {
        let bx = 36.0 + bw + aw;
        p.text_clip(bx, 99.0, (20.0 + HEADLINE_W - bx).max(0.0), &format!("{} · {name}", tr("Replay")), 11.0, false, pal.muted);
    }
    let chatter_head = if nfua_probe_core::strings::is_uk(crate::strings::lang()) {
        format!("{}: {}", tr("chatter"), fmt_count(k.chatter))
    } else {
        format!("{} {}", fmt_count(k.chatter), tr("chatter"))
    };
    let head = format!(
        "{} {} · {} {} · {chatter_head}",
        tr("Min delta"),
        k.min_delta_ns.map_or("—".into(), |d| fmt_ms(d, 3)),
        tr("fastest tap"),
        k.fastest_tap_ns().map_or("—".into(), |d| fmt_ms(d, 1)),
    );
    p.text_clip(20.0, 124.0, HEADLINE_W, &head, 13.0, true, if k.chatter > 0 { pal.bad } else if k.events > 0 { pal.good } else { pal.muted });
    key_rows(p, k, 20.0, 150.0);
    let (hx, hy, hw, hh) = (20.0, 256.0, 580.0, 170.0);
    p.text(hx, hy - 18.0, &format!("{} ({})", tr("Key report intervals"), keyboard::ROLLING_LEN), 12.0, true, pal.text);
    key_hist(p, hx, hy, hw, hh, k);
    p.text(20.0, 452.0, tr("Recent keys"), 12.0, true, pal.text);
    let log_end = key_log(p, 20.0, 472.0, 580.0, k, 10);
    keyboard_right_column(p, st, &inp, log_end);
}

fn keyboard_right_column(p: &mut Painter<'_>, st: &mut UiState, inp: &InputStats, left_end: f32) {
    let pal = p.pal;
    let (rx, top) = if p.stacked { (20.0, left_end + 24.0) } else { (RIGHT_X, 52.0) };
    p.text(rx, top, tr("Keyboard"), 13.0, true, pal.text);
    let mut y = top + 22.0;
    match inp.kbd {
        KbdSource::Kernel(_) => {
            let node = if st.replay_name.is_some() {
                tr("Replay")
            } else {
                inp.kbd_node.as_deref().filter(|_| !st.card).unwrap_or(tr("first key that types"))
            };
            p.text_clip(rx, y, COL_W, &format!("{} · {node}", tr("Kernel µs")), 12.0, true, pal.good);
            y += 20.0;
        }
        KbdSource::NoAccess => {
            p.text(rx, y, tr("Kernel timestamps: off"), 12.0, true, pal.warn);
            y = wrap(p, rx, y + 18.0, COL_W, tr("Keyboard nodes are not readable: the stamps are the X server's delivery (no USB grid, so no poll tier)."), 11.0, pal.muted);
        }
        KbdSource::NoNode => {
            p.text(rx, y, tr("Kernel timestamps: off"), 12.0, true, pal.muted);
            y = wrap(p, rx, y + 18.0, COL_W, tr("No keyboard node (virtual or remote display): the stamps are the X server's delivery."), 11.0, pal.muted);
        }
    }
    y += 10.0;
    p.text(rx, y, tr("How to test"), 12.0, true, pal.text);
    y += 20.0;
    for tip in [
        tr("Poll rate: roll two keys (or mash). The shortest gap between two reports is one poll period."),
        tr("Rapid Trigger: tap one key as fast as you can. The fastest press → release is the switch's reset speed."),
        tr("Chatter: a re-press or a tap under 5 ms on one key is switch bounce."),
    ] {
        p.square(rx, y + 4.0, pal.accent);
        y = wrap(p, rx + 14.0, y, COL_W - 14.0, tip, 11.0, pal.muted) + 4.0;
    }
    y += 6.0;
    p.text(rx, y, tr("Poll periods"), 12.0, true, pal.text);
    y += 20.0;
    for (hz, ms, dec) in [(125u32, 8.0, 1), (1000, 1.0, 1), (8000, 0.125, 3)] {
        kv_in(p, rx, y, COL_W, &format!("{hz} {}", tr("Hz")), &format!("{} {}", fdec(ms, dec), tr("ms")), if k_tier(inp) == Some(hz) { pal.good } else { pal.text });
        y += 18.0;
    }
    y += 10.0;
    let r = p.button(rx, y, RESET_W, tr("Reset"), false);
    st.hits.push((r, Action::Reset));
    y += 36.0;
    wrap(p, rx, y, COL_W, tr("Only timings and a key class (KEY, MOD, FN, NAV) are kept, and only while this tab has the focus. No key is ever recorded or exported."), 10.0, pal.muted);
}

fn k_tier(inp: &InputStats) -> Option<u32> {
    inp.keys.tier()
}

// ---------------------------------------------------------------------------
// Frame skips
// ---------------------------------------------------------------------------

/// Colour of a summary tone.
pub fn tone_colour(t: Tone) -> Rgb {
    match t {
        Tone::Good => GOOD,
        Tone::Warn => WARN,
        Tone::Bad => BAD,
    }
}

/// The frame-skip verdict of the last proof, in the window's language.
pub fn frame_verdict(st: &UiState) -> Option<FrameVerdict> {
    let o = st.frames.last.as_ref()?;
    Some(o.stats.skip.verdict(o.scanout_path(st.display), o.context()))
}

/// `stall` / `stalls`; Ukrainian `затримка` / `затримки` / `затримок` by the number's form.
pub fn stalls_word(lang: &str, n: u64) -> &'static str {
    if nfua_probe_core::strings::is_uk(lang) {
        let (d, h) = (n % 10, n % 100);
        if d == 1 && h != 11 {
            "затримка"
        } else if (2..=4).contains(&d) && !(12..=14).contains(&h) {
            "затримки"
        } else {
            "затримок"
        }
    } else if n == 1 {
        "stall"
    } else {
        "stalls"
    }
}

/// The detector's rows for the last proof; `compact` (an overview card) gives the period in Hz
/// only.
fn skip_rows(o: &ProofOutcome, compact: bool) -> [(&'static str, String); 4] {
    let k = &o.stats.skip;
    // A display that reports no rate: the period the VBlank counter measured.
    let how = if o.randr_period_ns.is_none() { format!(" · {}", tr("measured")) } else { String::new() };
    let refresh = match k.refresh_hz() {
        None => "—".into(),
        Some(hz) if compact => format!("{} {}{how}", fdec(hz, 3), tr("Hz")),
        // Measured: the rate is on the Monitor line already.
        Some(_) if o.randr_period_ns.is_none() => format!("{}{how}", fmt_ms(k.period_ns.round() as u64, 3)),
        Some(hz) => format!("{} · {} {}", fmt_ms(k.period_ns.round() as u64, 3), fdec(hz, 3), tr("Hz")),
    };
    [
        (tr("Skipped VBlanks"), {
            let mut v = format!("{} ({} {})", fmt_count(k.confirmed_skips()), fmt_count(k.stalls), stalls_word(crate::strings::lang(), k.stalls));
            if k.gaps > 0 {
                // Spans without VBlank stamps: unknown, neither skipped nor clean.
                v = format!("{v} · {} {}", fmt_count(k.gaps), tr("unknown gaps"));
            }
            v
        }),
        (tr("Longest stall"), if k.intervals > 0 { fmt_ms(k.longest_ns, 2) } else { "—".into() }),
        (tr("1 % worst interval"), k.worst_1pct_ns().map_or("—".into(), |d| fmt_ms(d, 2))),
        (tr("Refresh period"), refresh),
    ]
}

// ---------------------------------------------------------------------------
// Overview (layout B)
// ---------------------------------------------------------------------------

/// Height of an overview card.
pub const CARD_H: f32 = 212.0;

/// A card's frame and title; returns the y its content starts at.
fn card_box(p: &mut Painter<'_>, x: f32, y: f32, w: f32, title: &str) -> f32 {
    let pal = p.pal;
    p.rect(x, y, w, CARD_H, pal.panel);
    p.frame(x, y, w, CARD_H, pal.line);
    p.text_clip(x + 12.0, y + 10.0, w - 24.0, title, 12.0, true, pal.muted);
    y + 30.0
}

/// The big number, the line under it and a pill; returns the y of the first row.
#[allow(clippy::too_many_arguments)]
fn card_head(p: &mut Painter<'_>, x: f32, y: f32, w: f32, big: &str, bc: Rgb, note: &str, pill: (&str, Rgb)) -> f32 {
    let pal = p.pal;
    p.text_clip(x + 12.0, y, w - 24.0, big, 24.0, true, bc);
    p.text_clip(x + 12.0, y + 34.0, w - 24.0, note, 11.0, false, pal.muted);
    let pw = p.measure(pill.0, 11.0, true) + 16.0;
    if pw <= w - 24.0 {
        p.badge(x + 12.0, y + 56.0, pill.0, pill.1);
    } else {
        p.text_clip(x + 12.0, y + 59.0, w - 24.0, pill.0, 11.0, true, pill.1);
    }
    y + 88.0
}

fn overview_tab(p: &mut Painter<'_>, st: &mut UiState) {
    let pal = p.pal;
    let inp = st.input.clone();
    let lang = crate::strings::lang();
    let (cw, step_x, step_y) = if p.stacked { (580.0, 0.0, CARD_H + 12.0) } else { ((p.w.min(TWO_COL_W - BAR_W) - 40.0 - 24.0) / 3.0, 0.0, 0.0) };
    let step_x = if p.stacked { step_x } else { cw + 12.0 };
    let at = |i: usize| (20.0 + i as f32 * step_x, 52.0 + i as f32 * step_y);
    let iw = cw - 24.0;

    // Mouse.
    let (x, y) = at(0);
    let y = card_box(p, x, y, cw, tr("Mouse Polling"));
    let src = inp.headline();
    let now = st.now_ns.max(inp.last_ns);
    let live = src.poll.live_hz(now);
    let hz = if inp.bench.records() && live > 0.0 { live } else { src.sustained_hz() };
    let tier = src.poll.tier().map_or(tr("Move the mouse in fast circles.").to_string(), |t| tr("{0} Hz tier").replace("{0}", &t.to_string()));
    let pill = match inp.source() {
        Source::Kernel => (tr("Kernel µs"), pal.good),
        Source::Delivery => (tr("X server (delivery)"), pal.warn),
    };
    let mut ry = card_head(p, x, y, cw, &format!("{hz:.0} {}", tr("Hz")), pal.text, &tier, pill);
    let lat = &inp.matcher.latency;
    let rows: [(&str, String, Rgb); 4] = [
        (tr("Missing"), fmt_count(src.missing.missing), if src.missing.missing == 0 { pal.good } else { pal.bad }),
        ("p50 / p99", format!("{} / {}", fmt_num(src.intervals.percentile(0.5)), fmt_us(src.intervals.percentile(0.99))), pal.text),
        (tr("Jitter σ"), src.intervals.stddev().map_or("—".into(), |v| format!("{} {}", fdec(v, 1), tr("µs"))), pal.text),
        (tr("Kernel → app"), if lat.count() > 0 { fmt_us(lat.percentile(0.5)) } else { "—".into() }, pal.accent),
    ];
    for (k, v, c) in &rows {
        kv_in(p, x + 12.0, ry, iw, k, v, *c);
        ry += 20.0;
    }

    // Keyboard.
    let (x, y) = at(1);
    let y = card_box(p, x, y, cw, tr("Keyboard / Rapid Trigger"));
    let k = &inp.keys;
    let (rate, rc) = key_rate_text_pal(&tr, k, pal);
    let mut ry = card_head(p, x, y, cw, &rate, rc, key_rate_note(&tr, k), key_clock_pill_pal(&tr, k, pal));
    let (chatter, cc) = chatter_text(k, pal);
    let rows: [(&str, String, Rgb); 4] = [
        (key_delta_label(k), k.min_delta_ns.map_or("—".into(), |d| fmt_ms(d, 3)), pal.accent),
        (tr("Fastest tap"), k.fastest_tap_ns().map_or("—".into(), |d| fmt_ms(d, 1)), pal.accent),
        (tr("Chatter < 5 ms"), chatter, cc),
        (tr("Key → app"), if k.delivery.count() > 0 { fmt_us(k.delivery.percentile(0.5)) } else { "—".into() }, pal.text),
    ];
    for (key, v, c) in &rows {
        kv_in(p, x + 12.0, ry, iw, key, v, *c);
        ry += 20.0;
    }

    // Frames.
    let (x, y) = at(2);
    let y = card_box(p, x, y, cw, tr("Frames & Skips"));
    let mut ry = match (st.frames.last.clone(), frame_verdict(st)) {
        (Some(o), Some(v)) => {
            let n = o.stats.skip.confirmed_skips().max(o.stats.skips());
            let big = format!("{} {}", fmt_count(n), nfua_probe_core::frames::skips_word(lang, n));
            let vc = pal.tone_colour(v.tone());
            let ry = card_head(p, x, y, cw, &big, vc, &format!("{} · {}", o.backend.label(), o.stats.last_mode.map_or("—", |m| m.label())), (&v.badge(lang), vc));
            let mut ry = ry;
            for (key, v) in skip_rows(&o, true) {
                kv_in(p, x + 12.0, ry, iw, key, &v, pal.text);
                ry += 20.0;
            }
            ry
        }
        _ => {
            let ry = card_head(p, x, y, cw, "—", pal.muted, tr("No proof yet."), (&FrameVerdict::Waiting.badge(lang), pal.muted));
            wrap(p, x + 12.0, ry, iw, tr("Start proof: every VBlank stamp is checked against the refresh period; a gap over 1.5 periods is a skip."), 11.0, pal.muted)
        }
    };
    ry = ry.max(52.0);

    // Charts under the cards, side by side (stacked when narrow).
    let top = if p.stacked { 52.0 + 3.0 * step_y + 8.0 } else { 52.0 + CARD_H + 26.0 };
    let _ = ry;
    let (chart_w, cx2, cy2) = if p.stacked { (580.0, 20.0, top + 150.0) } else { ((3.0 * cw + 24.0 - 12.0) / 2.0, 0.0, top) };
    let cx2 = if p.stacked { cx2 } else { 20.0 + chart_w + 12.0 };
    p.text(20.0, top, tr("Report intervals"), 12.0, true, pal.text);
    hist(p, 20.0, top + 18.0, chart_w, 100.0, src, st.log_y);
    p.text(cx2, cy2, &format!("{} ({})", tr("Key report intervals"), keyboard::ROLLING_LEN), 12.0, true, pal.text);
    key_hist(p, cx2, cy2 + 18.0, chart_w, 100.0, k);

    // Actions.
    let by = cy2 + 18.0 + 100.0 + 30.0;
    let r = p.rect(20.0, by, COL_W, 40.0, pal.cta_bg);
    p.frame(20.0, by, COL_W, 40.0, pal.accent);
    let tw = p.measure(tr("Start proof"), 15.0, true);
    p.text(20.0 + (COL_W - tw) / 2.0, by + 10.0, tr("Start proof"), 15.0, true, pal.cta_text);
    st.hits.push((r, Action::StartProof));
    let bench = inp.bench;
    let (bx, bly) = if p.stacked { (20.0, by + 48.0) } else { (20.0 + COL_W + 12.0, by + 7.0) };
    let r = p.button(bx, bly, WIDE_W, bench.primary_label(lang), !bench.running());
    st.hits.push((r, Action::BenchPrimary));
    let r = p.button(bx + WIDE_W + 12.0, bly, RESET_W, tr("Reset"), false);
    st.hits.push((r, Action::Reset));
    let ny = if p.stacked { bly + 36.0 } else { by + 50.0 };
    wrap(p, 20.0, ny, if p.stacked { 580.0 } else { 3.0 * cw + 24.0 }, tr("One screen for all three signals. The Mouse, Keyboard and Frames tabs hold the full numbers. Keys count only while this window has the focus."), 10.0, pal.muted);
}

fn system_tab(p: &mut Painter<'_>, st: &mut UiState) {
    let pal = p.pal;
    let sys = st.system.clone();
    p.text(20.0, 52.0, tr("Xorg input thread"), 13.0, true, pal.text);
    // A snapshot on entry and on Refresh; the 1 Hz timer only runs while sampling.
    let r = p.button(20.0, 76.0, 130.0, tr("Refresh"), false);
    st.hits.push((r, Action::SystemRefresh));
    let sample = if sys.sampling_left > 0 { format!("{} · {} {}", tr("Stop"), sys.sampling_left, tr("s")) } else { tr("Sample 10 s").to_string() };
    let r = p.button(158.0, 76.0, 148.0, &sample, sys.sampling_left > 0);
    st.hits.push((r, Action::SystemSample));
    // BUG-05: Export Proof Card and Export JSON buttons on Tab 4 (System).
    let r = p.button(314.0, 76.0, HALF_W, tr("Export proof card"), false);
    st.hits.push((r, Action::Export));
    let r = p.button(477.0, 76.0, 123.0, tr("Export JSON"), false);
    st.hits.push((r, Action::ExportJson));
    let mut y = 116.0;
    if sys.virtual_display {
        p.text(20.0, y, tr("n/a (virtual display)"), 12.0, false, pal.muted);
        y += 22.0;
    }
    if sys.xorg_pid.is_none() {
        p.text(20.0, y, tr("X server not found"), 12.0, false, pal.warn);
        y += 22.0;
    }
    let mut used: Vec<u32> = Vec::new();
    let mut shown = 0;
    let mut rows = sys.rows.clone();
    // InputThread first.
    rows.sort_by_key(|r| (r.comm != "InputThread", r.tid));
    let lang = crate::strings::lang();
    let ctxsw_unit = nfua_probe_core::strings::is_uk(lang).then(|| tr("ctxsw/s"));
    for r in rows.iter().take(14) {
        let c = if r.comm == "InputThread" { pal.accent } else { pal.text };
        // The thread row's own numbers (wait µs) as this language writes decimals.
        let line = nfua_probe_core::strings::localize_decimals(lang, &r.line_with_ctxsw([tr("wait"), tr("µs/wake"), tr("allowed")], ctxsw_unit));
        p.text_clip(20.0, y, p.w - 32.0, &line, 12.0, r.comm == "InputThread", c);
        used.push(r.stat.cpu);
        y += 20.0;
        shown += 1;
    }
    let _ = shown;
    // CCD strip.
    y += 14.0;
    p.text(20.0, y, tr("CCD map"), 13.0, true, pal.text);
    y += 22.0;
    let n = sys.ccds.len().max(1);
    let cell = ((p.w - 32.0) / n as f32).min(48.0);
    for (i, (cpu, ccd)) in sys.ccds.iter().enumerate() {
        let x = 20.0 + i as f32 * cell;
        let base = if ccd % 2 == 0 { pal.ccd_even } else { pal.ccd_odd };
        let input_here = sys.rows.iter().any(|r| r.comm == "InputThread" && r.stat.cpu == *cpu);
        let c = if input_here { pal.accent } else if used.contains(cpu) { pal.ccd_used } else { base };
        let fg = if input_here { pal.ccd_active_text } else { pal.text };
        p.rect(x, y, cell - 4.0, 28.0, c);
        p.text(x + 4.0, y + 7.0, &cpu.to_string(), 11.0, true, fg);
        p.text(x + 4.0, y + 32.0, &format!("CCD{ccd}"), 9.0, false, pal.muted);
    }
    y += 60.0;
    // One value column for every row, right of the widest label in this language.
    let keys = SYSTEM_KEYS.map(tr);
    let vx = 20.0 + key_column(&keys.map(|k| p.measure(k, 12.0, false)));
    let room = p.w - 12.0 - vx;
    let slack = format!("{} {}", sys.slack_ns, tr("ns"));
    let values = [
        sys.sched.as_deref().unwrap_or(tr("not running")),
        if sys.kernel.is_empty() { "—" } else { &sys.kernel },
        &slack,
        if sys.os.is_empty() { "—" } else { &sys.os },
    ];
    for (k, v) in keys.iter().zip(values) {
        p.text(20.0, y, k, 12.0, false, pal.muted);
        p.text_clip(vx, y, room, v, 12.0, true, pal.text);
        y += 20.0;
    }
    p.text(20.0, y + 4.0, keys[4], 12.0, false, pal.muted);
    match st.display {
        Some(d) => {
            p.badge(vx, y + 1.0, tr(d.label()), pal.stack_colour(d));
        }
        None => {
            p.text(vx, y + 4.0, "—", 12.0, true, pal.text);
        }
    }
    y += 26.0;
    p.text(20.0, y + 4.0, keys[5], 12.0, false, pal.muted);
    match &st.accel {
        Some(a) => {
            p.badge(vx, y + 1.0, &a.text(crate::strings::lang()), pal.accel_colour(a));
        }
        None => {
            p.text(vx, y + 4.0, "—", 12.0, true, pal.text);
        }
    }
}

/// Labels of the System tab's key/value rows, in their order.
pub const SYSTEM_KEYS: [&str; 6] = ["Scheduler", "Kernel", "Timer slack", "OS", "Display stack", "Mouse accel"];

/// Logical x offset of the value column for labels of these widths: 16 px past the widest.
pub fn key_column(key_ws: &[f32]) -> f32 {
    key_ws.iter().fold(0.0f32, |a, &w| a.max(w)).ceil() + 16.0
}

/// `144 Hz`, or `59.94 Hz` when the rate is not a whole number.
fn fmt_hz(hz: f64) -> String {
    if (hz - hz.round()).abs() < 0.05 {
        format!("{hz:.0} {}", tr("Hz"))
    } else {
        format!("{} {}", fdec(hz, 2), tr("Hz"))
    }
}

/// `3840×2160 · 144 Hz` of the chosen monitor: the measured rate of the last proof on it, else
/// the RandR rate.
pub fn monitor_fact(f: &FramesState) -> String {
    let Some(c) = f.crtcs.get(f.monitor).or_else(|| f.crtcs.first()) else { return "—".into() };
    let measured = f.last.as_ref().filter(|o| o.crtc == *c).and_then(|o| o.measured_period_ns);
    match measured.or((c.period_ns > 0).then_some(c.period_ns)) {
        Some(p) => format!("{}×{} · {}", c.w, c.h, fmt_hz(1e9 / p as f64)),
        None => format!("{}×{}", c.w, c.h),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapped_neighbours_share_edges_at_every_scale() {
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let mut x = 0.0;
            let mut prev_end = 0;
            for w in [13.0f32, 7.5, 33.3, 100.0, 0.75] {
                let r = snap(x, 0.0, w, 10.0, s);
                assert_eq!(r.0, prev_end, "scale {s}");
                prev_end = r.0 + r.2;
                x += w;
            }
            assert!(border(1.0, s) >= 1);
            assert_eq!(border(1.0, 1.75), 2);
        }
        assert_eq!(snap(10.0, 10.0, 20.0, 20.0, 1.5), (15, 15, 30, 30));
    }

    #[test]
    fn layouts_come_from_the_environment_value() {
        assert_eq!(Layout::parse(None), Layout::A);
        assert_eq!(Layout::parse(Some("a")), Layout::A);
        assert_eq!(Layout::parse(Some(" B ")), Layout::B);
        assert_eq!(Layout::parse(Some("dashboard")), Layout::A);
        assert_eq!(Layout::A.first_tab(), Tab::Input);
        assert_eq!(Layout::B.first_tab(), Tab::Overview);
        for layout in [Layout::A, Layout::B] {
            for (tab, _, _) in layout.tabs() {
                assert_eq!(Tab::parse(tab.id()), Some(*tab));
            }
            assert!(layout.tabs().iter().any(|(t, _, _)| *t == Tab::Keyboard));
        }
        assert!(Tab::Keyboard.measures_keys() && Tab::Overview.measures_keys() && !Tab::Input.measures_keys());
        assert_eq!(stalls_word("en", 1), "stall");
        assert_eq!(stalls_word("uk", 2), "затримки");
        assert_eq!(stalls_word("uk", 5), "затримок");
        assert_eq!(fmt_delta(&|e| e, 125_000), "125 µs · 0.125 ms");
    }

    #[test]
    fn counts_get_thin_spaces() {
        assert_eq!(fmt_count(412_816), "412\u{202f}816");
        assert_eq!(fmt_count(7), "7");
        assert_eq!(fmt_count(1_000_000), "1\u{202f}000\u{202f}000");
        assert_eq!(Tab::parse("frames"), Some(Tab::Frames));
        assert_eq!(Tab::parse("x"), None);
        assert_eq!(Tab::System.id(), "system");
    }

    #[test]
    fn repeated_brand_prefixes_are_dropped() {
        assert_eq!(dedupe_name("Endgame Gear Endgame Gear XM2 8k"), "Endgame Gear XM2 8k");
        assert_eq!(dedupe_name("Logitech  LOGITECH G Pro"), "Logitech G Pro");
        assert_eq!(dedupe_name("Razer Razer Razer Viper"), "Razer Viper");
        assert_eq!(dedupe_name("USB Mouse Endgame Gear Endgame Gear"), "USB Mouse Endgame Gear");
        assert_eq!(dedupe_name("Pulsar X2 Mini"), "Pulsar X2 Mini");
        assert_eq!(dedupe_name(""), "");
        assert_eq!(node_suffix(Some("/dev/input/event17")), "event17");
        assert_eq!(node_suffix(None), "—");
    }

    #[test]
    fn long_pointer_names_are_shortened_in_the_middle_and_keep_the_node() {
        // 1 unit per character.
        let mut m = |t: &str| t.chars().count() as f32;
        assert_eq!(pointer_label("Pulsar X2", Some("event3"), 40.0, &mut m), "Pulsar X2 · event3");
        let l = pointer_label("Endgame Gear Endgame Gear OP1 8k Wireless Receiver Mouse", Some("event12"), 30.0, &mut m);
        assert!(l.ends_with(" · event12"), "{l}");
        assert!(l.starts_with("Endgame"), "{l}");
        assert!(l.contains('…'), "{l}");
        assert!(m(&l) <= 30.0, "{l}");
        assert!(!l.contains("Endgame Gear Endgame"), "{l}");
        // The card form has no node at all.
        let c = pointer_label("Endgame Gear Endgame Gear XM2", None, 100.0, &mut m);
        assert_eq!(c, "Endgame Gear XM2");
        // Nothing fits: the suffix still wins.
        let tiny = pointer_label("Very Long Name", Some("event1"), 3.0, &mut m);
        assert!(tiny.ends_with(" · event1"), "{tiny}");
    }

    const SCALES: [f32; 5] = [1.0, 1.25, 1.5, 1.75, 2.0];

    fn engine() -> Option<TextEngine> {
        let mut t = TextEngine::new(None)?;
        t.set_mode(nfua_common_rs::text::TextMode::HardPixel);
        Some(t)
    }

    /// The longest Input headline: seven-digit counts, an 8 kHz tier, a long run.
    fn worst_headline(t: Tr<'_>) -> String {
        let mut src = SourceStats::default();
        for i in 0..4000u64 {
            src.poll.on_packet(1_000_000_000 + i * 125_000);
        }
        src.missing.missing = 9_999_999;
        src.missing.sustained_reports = 99_999_999;
        src.missing.sustained_ns = 9_999_000_000_000;
        headline_with(t, &src)
    }

    /// Every text drawn into a fixed logical width: text, pt, bold, room (logical px).
    fn fixed_texts(t: Tr<'_>) -> Vec<(String, f32, bool, f32)> {
        let btn = |l: &str, w: f32| (l.to_string(), 12.0, false, w - BUTTON_PAD);
        let mut v = vec![
            btn(t("Log scale"), LOG_W),
            btn(t("Auto (first that moves)"), COL_W),
            btn(t("Reset"), RESET_W),
            btn(t("Export proof card"), HALF_W),
            btn(t("Export JSON"), 123.0),
            btn(t("Refresh"), 130.0),
            btn(t("Sample 10 s"), 148.0),
            btn(t("Validate online"), HALF_W),
            btn(t("Validating…"), HALF_W),
            btn(t("HUD heartbeat"), WIDE_W),
            btn(t("Late latch"), HALF_W),
            btn(t("Hide cursor"), HALF_W),
            btn(&sweep_label(t, Sweep::Tile), COL_W),
            btn(&sweep_label(t, Sweep::Ghost), COL_W),
            (speed_label(t, 256), 12.0, false, SPEED_W),
            (t("Start proof").to_string(), 15.0, true, COL_W - 12.0),
            (t("Esc exits the proof.").to_string(), 11.0, false, COL_W),
            (t("Kernel timestamps: off").to_string(), 12.0, true, COL_W),
            (format!("{} 8000 {} (bInterval 1, 480 {})", t("Configured"), t("Hz"), t("Mbps")), 11.0, false, COL_W),
            (worst_headline(t), 13.0, true, HEADLINE_W),
            (t("ZERO SKIP").to_string(), 24.0, true, 580.0),
        ];
        for sh in SHUTTERS {
            for hz in [60.0, 144.0, 240.0, 540.0] {
                v.push(btn(&shutter_label(t, hz, sh), COL_W));
            }
        }
        for w in [
            Warning::Compositor,
            Warning::NeverFlipped,
            Warning::Vrr,
            Warning::TearFree,
            Warning::ForcePipeline,
            Warning::NoVblank,
        ] {
            v.push((warning_text(t, &w).to_string(), 12.0, false, 560.0));
        }
        for key in [
            "Packets", "Missing", "Overflow", "Jitter σ", "Stability", "Kernel → app", "Events per wakeup", "Backend",
            "Missed", "Late", "Discarded", "Drift", "Slack", "Scheduler", "Kernel", "Timer slack", "OS", "Display stack",
            "Mouse", "Monitor",
        ] {
            v.push((t(key).to_string(), 12.0, false, KEY_W));
        }
        v.push(("p50 / p99 / p99.9".to_string(), 12.0, false, KEY_W));
        v
    }

    #[test]
    fn fixed_width_controls_fit_in_both_languages_at_every_scale() {
        let Some(mut text) = engine() else { return };
        for lang in ["en", "uk"] {
            let t = |en: &'static str| crate::strings::tr_in(lang, en);
            for (label, pt, bold, room) in fixed_texts(&t) {
                let role = if bold { FontRole::UiBold } else { FontRole::UiRegular };
                for s in SCALES {
                    // Physical text width against the narrowest snapped room it can get.
                    let tw = text.measure_width(&label, pt, s, role);
                    let avail = (room * s).floor() as i32 - 1;
                    assert!(tw <= avail, "{lang} {s}: '{label}' is {tw} px, room {avail} px");
                }
            }
        }
    }

    #[test]
    fn the_benchmark_buttons_and_strip_fit_in_both_languages_at_every_scale() {
        let Some(mut text) = engine() else { return };
        let mut tightest = (i32::MAX, String::new());
        for lang in ["en", "uk"] {
            let mut items: Vec<(String, f32, bool, f32)> = nfua_probe_core::bench::fit_texts(lang)
                .into_iter()
                .map(|(t, bold)| (t, 11.0, bold, COL_W - 2.0 * STRIP_PAD))
                .collect();
            // Labels shown on a half-width button (the primary next to `Live`) and full width.
            for l in nfua_probe_core::bench::button_labels(lang) {
                items.push((l.to_string(), 12.0, false, HALF_W - BUTTON_PAD));
            }
            items.push((nfua_probe_core::bench::Benchmark::busy_message(lang).to_string(), 12.0, false, 580.0));
            items.push((nfua_probe_core::bench::Benchmark::incomplete_message(19_999, lang), 12.0, false, 580.0));
            for (label, pt, bold, room) in items {
                let role = if bold { FontRole::UiBold } else { FontRole::UiRegular };
                for s in SCALES {
                    let tw = text.measure_width(&label, pt, s, role);
                    let avail = (room * s).floor() as i32 - 1;
                    assert!(tw <= avail, "{lang} {s}: '{label}' is {tw} px, room {avail} px");
                    if avail - tw < tightest.0 {
                        tightest = (avail - tw, format!("{lang} {s} '{label}'"));
                    }
                }
            }
        }
        eprintln!("tightest benchmark text: {} px spare: {}", tightest.0, tightest.1);
    }

    /// The Input tab with the benchmark in each of its states.
    fn bench_states() -> Vec<(&'static str, nfua_probe_core::bench::Benchmark, u64)> {
        use nfua_probe_core::bench::{BenchCmd, Benchmark, COUNTDOWN_NS, TARGET_NS, TARGET_PACKETS};
        let t0 = 1_000_000_000;
        let live = Benchmark::new();
        let mut countdown = Benchmark::new();
        countdown.command(BenchCmd::Start, t0);
        let mut recording = countdown;
        recording.tick(t0 + COUNTDOWN_NS, 0);
        let mut locked = recording;
        locked.tick(t0 + COUNTDOWN_NS + TARGET_NS, TARGET_PACKETS);
        let mut incomplete = recording;
        incomplete.tick(t0 + COUNTDOWN_NS + nfua_probe_core::bench::CAP_NS, 100);
        let mut frozen = Benchmark::new();
        frozen.command(BenchCmd::Freeze, t0);
        vec![
            ("live", live, t0),
            ("countdown", countdown, t0 + 1_000_000_000),
            ("recording", recording, t0 + COUNTDOWN_NS + 5_000_000_000),
            ("locked", locked, t0),
            ("incomplete", incomplete, t0),
            ("frozen", frozen, t0),
        ]
    }

    #[test]
    fn the_benchmark_block_never_overlaps_and_shows_its_state_at_every_scale() {
        let Some(mut text) = engine() else { return };
        for s in SCALES {
            for (name, bench, now) in bench_states() {
                for (lw, lh) in [(WIN_W, WIN_H + 300.0), (700.0, 1200.0)] {
                    let mut st = UiState::new(s);
                    st.input.bench = bench;
                    st.now_ns = now;
                    let mut surf = ShmSurface::new_offscreen((lw * s).round() as u32, (lh * s).round() as u32);
                    render(&mut surf, &mut text, &mut st);
                    let ctx = format!("{s} {lw} {name}");
                    let find = |a: Action| st.hits.iter().find(|(_, h)| *h == a).map(|(r, _)| *r);
                    let primary = find(Action::BenchPrimary).unwrap_or_else(|| panic!("{ctx}: no benchmark button"));
                    assert_eq!(find(Action::BenchLive).is_some(), bench.frozen(), "{ctx}: Live only while frozen");
                    let rects: Vec<(Action, PRect)> = st.hits.iter().filter(|(_, a)| !matches!(a, Action::Tab(_))).map(|(r, a)| (*a, *r)).collect();
                    for (i, (a, r)) in rects.iter().enumerate() {
                        for (b, q) in rects.iter().skip(i + 1) {
                            let apart = r.0 + r.2 <= q.0 || q.0 + q.2 <= r.0 || r.1 + r.3 <= q.1 || q.1 + q.3 <= r.1;
                            assert!(apart, "{ctx}: {a:?} {r:?} overlaps {b:?} {q:?}");
                        }
                    }
                    // The strip sits between the benchmark button and `Export proof card`, in
                    // its state's colour.
                    let export = find(Action::Export).unwrap();
                    let strip_y = primary.1 + primary.3 + (8.0 * s).round() as i32;
                    let strip_h = (STRIP_BOX_H * s).round() as i32;
                    assert!(strip_y + strip_h <= export.1, "{ctx}: strip runs into Export");
                    let view = bench.view(now, 0, crate::strings::lang());
                    let want = if view.tone == BenchTone::Muted { LINE } else { bench_colour(view.tone) };
                    let edge = px(&surf, primary.0 + primary.2 / 2, strip_y);
                    assert_eq!(edge, want, "{ctx}: strip frame");
                    let primary_on = px(&surf, primary.0, primary.1) == ACCENT;
                    assert_eq!(primary_on, !bench.running(), "{ctx}: the start button is the prominent one");
                }
            }
        }
    }

    #[test]
    fn a_locked_run_shows_its_sustained_rate_not_the_fading_live_one() {
        use nfua_probe_core::bench::BenchCmd;
        let mut st = UiState::new(1.0);
        // 21 s of 1 kHz, then the hand slows down to click.
        let mut t = 1_000_000_000u64;
        let mut i = 0u64;
        while t < 22_000_000_000 {
            st.input.on_kernel(&crate::evdev::Packet { t_ns: t, dx: if i.is_multiple_of(2) { 3 } else { -3 }, dy: 2, ..Default::default() });
            t += 1_000_000;
            i += 1;
        }
        st.input.kernel_state = crate::input_thread::KernelState::On;
        for gap in [5u64, 9, 20, 40] {
            t += gap * 1_000_000;
            st.input.on_kernel(&crate::evdev::Packet { t_ns: t, dx: 0, dy: 1, ..Default::default() });
        }
        let src = st.input.headline();
        assert_eq!(src.missing.missing, 0, "slowing down is not a drop");
        assert_eq!(src.sustained_hz(), 1000.0);
        st.input.bench.command(BenchCmd::Freeze, t);
        st.now_ns = t + 300_000_000;
        assert!(st.input.headline().poll.live_hz(st.now_ns) < 900.0, "the live rate fades");
        let sum = crate::card::summary(&crate::card_state(&st), "en");
        assert_eq!(sum.input.polling_hz, 1000.0, "card and payload: the sustained rate");
        let p = nfua_probe_core::validate::Payload::build(&sum, "n", "", &nfua_probe_core::privacy::Scrubber::default());
        assert_eq!(p.polling_hz, 1000);
    }

    #[test]
    fn tabs_fit_and_never_reach_the_title_in_both_languages() {
        let Some(mut text) = engine() else { return };
        for lang in ["en", "uk"] {
            let t = |en: &'static str| crate::strings::tr_in(lang, en);
            for layout in [Layout::A, Layout::B] {
                for s in SCALES {
                    let m = |text: &mut TextEngine, l: &str, pt: f32, role| text.measure_width(l, pt, s, role) as f32 / s;
                    // The full labels next to the title in the preferred window, the short ones
                    // in the narrowest window the window manager may make.
                    for (short, view_lw, title) in [(false, WIN_W, true), (true, MIN_W, false)] {
                        let labels: Vec<&str> = layout.tabs().iter().map(|(_, en, sh)| t(if short { sh } else { en })).collect();
                        let rects = tab_rects(&labels.iter().map(|l| m(&mut text, l, 13.0, FontRole::UiBold)).collect::<Vec<_>>());
                        assert!(tabs_end(&rects) <= view_lw - 8.0, "{lang} {s} {layout:?} short={short}: {} > {view_lw}", tabs_end(&rects));
                        let mut prev_end = 0i32;
                        for (label, &(x, w)) in labels.iter().zip(&rects) {
                            let r = snap(x, 4.0, w, 32.0, s);
                            assert!(r.0 > prev_end, "{lang} {s}: tabs touch");
                            prev_end = r.0 + r.2;
                            // The label starts 14 px in and ends inside the tab.
                            let tx = ((x + 14.0) * s).round() as i32;
                            let tw = text.measure_width(label, 13.0, s, FontRole::UiBold);
                            assert!(tx + tw <= r.0 + r.2, "{lang} {s}: {label} leaves its tab");
                        }
                        if title {
                            let title = t("NFUA Latency Probe");
                            let title_lx = WIN_W - 14.0 - m(&mut text, title, 12.0, FontRole::UiRegular);
                            let logo_x = ((title_lx - LOGO_GAP - LOGO_W) * s).round() as i32;
                            assert!(prev_end + (8.0 * s) as i32 <= logo_x, "{lang} {s} {layout:?}: tabs end at {prev_end}, logo starts at {logo_x}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn every_fixed_label_is_translated() {
        let t = |en: &'static str| crate::strings::tr_in("uk", en);
        let en = |e: &'static str| e;
        for ((uk, _, _, _), (english, _, _, _)) in fixed_texts(&t).into_iter().zip(fixed_texts(&en)) {
            // The pointer-free texts all carry words; only the percentile key is the same.
            if english != "p50 / p99 / p99.9" {
                assert_ne!(uk, english, "{english} has no Ukrainian");
            }
        }
    }

    #[test]
    fn system_rows_and_drift_read_in_ukrainian() {
        let t = |en: &'static str| crate::strings::tr_in("uk", en);
        assert_eq!([t("wait"), t("µs/wake"), t("allowed")], ["очікування", "мкс/пробудження", "дозволено"]);
        assert_eq!(t("max"), "макс.");
    }

    #[test]
    fn pointer_buttons_fit_at_every_scale_with_the_real_font() {
        let Some(mut text) = TextEngine::new(None) else { return };
        text.set_mode(nfua_common_rs::text::TextMode::HardPixel);
        let name = "Endgame Gear Endgame Gear OP1 8k Wireless Gaming Mouse Receiver";
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let mut m = |t: &str| text.measure_width(t, 12.0, s, FontRole::UiRegular) as f32 / s;
            let l = pointer_label(name, Some("event23"), 320.0 - BUTTON_PAD, &mut m);
            assert!(l.ends_with(" · event23"), "{s}: {l}");
            // The drawn text (x0 rounded, width in physical pixels) ends inside the clip.
            let tw = text.measure_width(&l, 12.0, s, FontRole::UiRegular);
            let x0 = ((624.0 + 6.0) * s).round() as i32;
            let clip = ((624.0 + 6.0 + 320.0 - 12.0) * s).round() as i32;
            assert!(x0 + tw <= clip, "{s}: {l} is {tw} px");
        }
        // Render the Input tab with that pointer at every scale; keep PNGs when asked.
        let keep = std::env::var_os("NFUA_PROBE_SHOT_DIR").map(std::path::PathBuf::from);
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let mut st = UiState::new(s);
            st.input.pointers = vec![
                XiPointer { id: 9, name: name.into(), node: Some("/dev/input/event23".into()), enabled: true },
                XiPointer { id: 10, name: "Pulsar X2".into(), node: Some("/dev/input/event5".into()), enabled: true },
            ];
            st.input.source_id = Some(9);
            let mut surf = ShmSurface::new_offscreen((WIN_W * s).round() as u32, (WIN_H * s).round() as u32);
            render(&mut surf, &mut text, &mut st);
            if let Some(dir) = &keep {
                let _ = std::fs::create_dir_all(dir);
                let _ = surf.save_png(&dir.join(format!("pointer-{s}.png")));
            }
        }
    }

    /// nfua-wm's frame at `s`: 1 px borders and a 30 px title bar.
    fn wm_frame(s: f32) -> (i32, i32, i32, i32) {
        let b = border(1.0, s);
        (b, b, (30.0 * s).round() as i32, b)
    }

    #[test]
    fn the_first_window_fits_the_work_area_at_every_scale() {
        // 1920×1080 with a 40 px taskbar, 1366×768 with a 30 px one, 4K with an 80 px one.
        for (wa, scales) in [((0, 0, 1920, 1040), &SCALES[..]), ((0, 0, 1366, 738), &SCALES[..1]), ((0, 0, 3840, 2080), &SCALES[..])] {
            for &s in scales {
                let f = wm_frame(s);
                let (x, y, w, h, mw, mh) = initial_geometry(wa, f, s);
                // The frame's corner goes at (x, y), the client inside it.
                assert!(x >= wa.0 && y >= wa.1, "{wa:?} {s}");
                assert!(x + f.0 + w as i32 + f.1 <= wa.0 + wa.2, "{wa:?} {s}: {w} wide");
                assert!(y + f.2 + h as i32 + f.3 <= wa.1 + wa.3, "{wa:?} {s}: {h} tall");
                assert!(mw <= w && mh <= h, "{wa:?} {s}: min {mw}×{mh} over {w}×{h}");
                if wa.2 == 3840 {
                    assert_eq!((w, h), ((WIN_W * s).round() as u32, (WIN_H * s).round() as u32), "4K keeps the full size");
                }
            }
        }
        // 1080p at 150 %: the old 1440×1020 client with its title bar ran under the taskbar.
        let (_, _, w, h, _, _) = initial_geometry((0, 0, 1920, 1040), wm_frame(1.5), 1.5);
        assert_eq!((w, h), (1440, 1040 - 45 - 2));
        // 1080p at 200 %: both columns still fit side by side (958 logical px).
        let (_, _, w, _, _, _) = initial_geometry((0, 0, 1920, 1040), wm_frame(2.0), 2.0);
        assert!(w as f32 / 2.0 >= TWO_COL_W, "{w}");
    }

    #[test]
    fn scroll_view_clamps_pages_and_drags() {
        let mut sc = Scroll { content_w: 1000, content_h: 2000, view_w: 1000, view_h: 1000, top: 72, bar: 16, ..Scroll::default() };
        // The vertical bar takes 16 px, so the content no longer fits across: both bars.
        assert_eq!(sc.bars(), (true, true));
        assert_eq!(sc.max(), (16, 1016));
        assert!(sc.scroll_by(0, 5000));
        assert_eq!((sc.x, sc.y), (0, 1016));
        assert!(!sc.scroll_by(0, 1));
        let (track, thumb) = sc.v_bar().unwrap();
        assert_eq!(track, (984, 72, 16, 912));
        assert_eq!(thumb.1 + thumb.3, track.1 + track.3, "thumb at the end");
        // Dragging the thumb to the top of the track scrolls to the top.
        let BarPress::Thumb { vertical: true, grab } = sc.press(990, thumb.1 + 3) else { panic!() };
        assert!(sc.drag(true, track.1 + grab, grab));
        assert_eq!(sc.y, 0);
        // A press on the track below the thumb pages down.
        assert_eq!(sc.press(990, track.1 + track.3 - 2), BarPress::Paged);
        assert_eq!(sc.y, sc.page_h());
        assert_eq!(sc.press(10, 10), BarPress::Miss);
        // A view that holds everything has no bars and no offset.
        let mut fits = Scroll { content_w: 900, content_h: 900, view_w: 1000, view_h: 1000, x: 50, y: 50, top: 72, bar: 16 };
        assert!(fits.clamp());
        assert_eq!((fits.bars(), fits.x, fits.y), ((false, false), 0, 0));
        assert!(fits.v_bar().is_none() && fits.h_bar().is_none());
    }

    /// Render `tab` into a `lw × lh` logical view at `s`, scrolled to the end.
    fn render_view(text: &mut TextEngine, tab: Tab, s: f32, lw: f32, lh: f32) -> (UiState, ShmSurface) {
        let mut st = UiState::new(s);
        st.tab = tab;
        st.input.pointers = vec![XiPointer { id: 9, name: "Pulsar X2".into(), node: Some("/dev/input/event5".into()), enabled: true }];
        let mut surf = ShmSurface::new_offscreen((lw * s).round() as u32, (lh * s).round() as u32);
        render(&mut surf, text, &mut st);
        st.scroll.scroll_by(i32::MAX / 2, i32::MAX / 2);
        render(&mut surf, text, &mut st);
        (st, surf)
    }

    #[test]
    fn every_control_is_reachable_in_a_1080p_window_at_every_scale() {
        let Some(mut text) = engine() else { return };
        for s in SCALES {
            let f = wm_frame(s);
            let (_, _, w, h, mw, mh) = initial_geometry((0, 0, 1920, 1040), f, s);
            // The first window and the smallest one the window manager may make.
            for (w, h) in [(w, h), (mw, mh)] {
                let (lw, lh) = (w as f32 / s, h as f32 / s);
                for tab in [Tab::Input, Tab::Keyboard, Tab::Frames, Tab::System, Tab::Overview] {
                    let (st, _) = render_view(&mut text, tab, s, lw, lh);
                    let sc = st.scroll;
                    assert!(!sc.bars().1, "{s} {lw}×{lh} {tab:?}: no sideways scrolling");
                    let (aw, ah) = sc.avail();
                    // Scrolled to the end, the last button is whole and inside the view.
                    let last = st.hits.iter().filter(|(_, a)| !matches!(a, Action::Tab(_))).max_by_key(|(r, _)| r.1 + r.3);
                    if let Some((r, a)) = last {
                        assert!(r.0 + r.2 <= aw && r.1 + r.3 <= ah, "{s} {lw}×{lh} {tab:?}: {a:?} at {r:?} past {aw}×{ah}");
                        let full = (r.3 as f32 / s).round();
                        assert!(full >= 26.0, "{s} {tab:?}: {a:?} cut to {r:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_narrow_view_stacks_the_right_column() {
        let Some(mut text) = engine() else { return };
        let (st, _) = render_view(&mut text, Tab::Input, 2.0, 700.0, 400.0);
        let reset = st.hits.iter().find(|(_, a)| *a == Action::Reset).map(|(r, _)| *r).unwrap();
        // Under the charts at the left margin, not at the right column.
        assert_eq!(reset.0, (20.0f32 * 2.0).round() as i32);
        let (st, _) = render_view(&mut text, Tab::Input, 2.0, 958.0, 489.0);
        let reset = st.hits.iter().find(|(_, a)| *a == Action::Reset).map(|(r, _)| *r).unwrap();
        assert_eq!(reset.0, (RIGHT_X * 2.0).round() as i32);
        assert!(st.scroll.bars().0, "1080p at 200 % scrolls down");
    }

    #[test]
    fn units_read_in_ukrainian() {
        let t = |en: &'static str| crate::strings::tr_in("uk", en);
        let h = worst_headline(&t);
        assert!(h.contains(" Гц") && h.contains(" с "), "{h}");
        assert!(!h.contains("Hz"), "{h}");
        let sh = shutter_label(&t, 144.0, 1.0 / 60.0);
        assert!(sh.contains("1/60 с @ 144 Гц"), "{sh}");
        assert_eq!(t("{0} Hz tier").replace("{0}", "8000"), "рівень 8000 Гц");
    }

    const GOLD: Rgb = (0xff, 0xd7, 0x00);

    fn px(surf: &ShmSurface, x: i32, y: i32) -> Rgb {
        let i = (y as usize * surf.width() as usize + x as usize) * 4;
        let b = &surf.pixels()[i..i + 4];
        (b[2], b[1], b[0])
    }

    /// Runs of logo colour along a line: `(start, len)` of each.
    fn runs(colours: impl Iterator<Item = Rgb>) -> Vec<(i32, i32)> {
        let mut out: Vec<(i32, i32)> = Vec::new();
        let mut open: Option<i32> = None;
        let mut i = 0;
        for c in colours {
            let on = c == ACCENT || c == GOLD;
            match (on, open) {
                (true, None) => open = Some(i),
                (false, Some(a)) => {
                    out.push((a, i - a));
                    open = None;
                }
                _ => {}
            }
            i += 1;
        }
        if let Some(a) = open {
            out.push((a, i - a));
        }
        out
    }

    #[test]
    fn the_logo_is_a_crisp_integer_3x3_grid_at_every_scale() {
        let Some(mut text) = engine() else { return };
        for side in [LOGO_W, nfua_probe_core::card::LOGO_W] {
            for s in SCALES {
                let mut surf = ShmSurface::new_offscreen(200, 200);
                surf.clear(BG);
                let r = {
                    let mut p = Painter::new(&mut surf, &mut text, s, Palette::DARK);
                    p.logo(7.3, 5.9, side)
                };
                // Nothing outside the snapped square; inside only background, cyan and gold.
                let mut cells = std::collections::HashSet::new();
                for y in 0..200 {
                    for x in 0..200 {
                        let c = px(&surf, x, y);
                        let inside = x >= r.0 && y >= r.1 && x < r.0 + r.2 && y < r.1 + r.3;
                        assert!(c == BG || (inside && (c == ACCENT || c == GOLD)), "{side} {s}: {c:?} at {x},{y}");
                        if c != BG {
                            cells.insert((x, y));
                        }
                    }
                }
                // Three equal cells and two equal gaps across and down; the centre is gold.
                let row = runs((r.0..r.0 + r.2).map(|x| px(&surf, x, r.1 + r.3 / 2)));
                let col = runs((r.1..r.1 + r.3).map(|y| px(&surf, r.0 + r.2 / 2, y)));
                for line in [&row, &col] {
                    assert_eq!(line.len(), 3, "{side} {s}: {line:?}");
                    assert!(line.iter().all(|&(_, l)| l == line[0].1), "{side} {s}: cells {line:?}");
                    assert_eq!(line[1].0 - (line[0].0 + line[0].1), line[2].0 - (line[1].0 + line[1].1), "{side} {s}: gaps {line:?}");
                    assert!(line[1].0 > line[0].0 + line[0].1, "{side} {s}: no gap");
                }
                let cell = row[0].1;
                assert_eq!(cells.len() as i32, 9 * cell * cell, "{side} {s}: square cells, 90° corners");
                assert_eq!(px(&surf, r.0 + row[1].0 + cell / 2, r.1 + col[1].0 + cell / 2), GOLD, "{side} {s}");
                assert_eq!(px(&surf, r.0 + row[0].0, r.1 + col[0].0), ACCENT, "{side} {s}: sharp corner");
            }
        }
    }

    const STACKS: [DisplayStack; 3] = [DisplayStack::X11Direct, DisplayStack::X11Composited, DisplayStack::XWayland];

    #[test]
    fn stack_badges_and_the_card_header_fit_in_both_languages_at_every_scale() {
        let Some(mut text) = engine() else { return };
        for lang in ["en", "uk"] {
            let t = |en: &'static str| crate::strings::tr_in(lang, en);
            for d in STACKS {
                assert!(lang == "en" || t(d.label()) != d.label(), "{} has no Ukrainian", d.label());
            }
            for s in SCALES {
                let mut m = |l: &str, pt: f32, role| text.measure_width(l, pt, s, role) as f32 / s + 1.0;
                let widest_stack = STACKS.iter().map(|d| m(t(d.label()), 11.0, FontRole::UiBold)).fold(0.0, f32::max) + 16.0;
                let widest_source = [t("Kernel µs"), t("X server (delivery)")].iter().map(|l| m(l, 11.0, FontRole::UiBold)).fold(0.0, f32::max) + 16.0;
                // Input tab: both badges side by side in the left column.
                assert!(widest_source + 8.0 + widest_stack <= HEADLINE_W, "{lang} {s}: badges {widest_source} + {widest_stack}");
                // System tab: the value column leaves room for the widest badge in a 620 px view.
                let keys = SYSTEM_KEYS.map(|k| m(t(k), 12.0, FontRole::UiRegular));
                assert!(20.0 + key_column(&keys) + widest_stack <= ONE_COL_W - 12.0, "{lang} {s}");
            }
        }
    }

    /// Every acceleration state a Linux or Windows probe can show.
    fn accel_states() -> Vec<MouseAccelState> {
        vec![
            MouseAccelState::from_libinput(Some(&[0, 1]), Some(0.0)),
            MouseAccelState::from_libinput(Some(&[0, 1]), Some(-0.35)),
            MouseAccelState::from_libinput(Some(&[1, 0]), Some(0.0)),
            MouseAccelState::from_libinput(Some(&[0, 0, 1]), Some(0.0)),
            MouseAccelState::from_libinput(None, None),
            MouseAccelState::wayland(),
            MouseAccelState::unknown(),
        ]
    }

    #[test]
    fn accel_pills_never_clip_or_overlap_in_both_languages_at_every_scale() {
        let Some(mut text) = engine() else { return };
        for lang in ["en", "uk"] {
            let t = |en: &'static str| crate::strings::tr_in(lang, en);
            assert!(lang == "en" || t("Mouse accel") != "Mouse accel");
            for s in SCALES {
                // Physical widths, rounded up to whole logical pixels.
                let mut pill = |l: &str| (text.measure_width(l, 11.0, s, FontRole::UiBold) as f32 / s).ceil() + 1.0 + 16.0;
                for source in [t("Kernel µs"), t("X server (delivery)")] {
                    for d in STACKS {
                        for a in accel_states() {
                            let label = accel_pill(&t, &a, lang);
                            let ws = [pill(source), pill(t(d.label())), pill(&label)];
                            let (at, dy) = pill_row(ws);
                            let ctx = format!("{lang} {s} {source} / {} / {label}", d.label());
                            for (i, ((x, y), w)) in at.iter().zip(ws).enumerate() {
                                assert!(*x >= 20.0 && x + w <= 20.0 + HEADLINE_W, "{ctx}: pill {i} leaves the column");
                                for ((x2, y2), w2) in at.iter().zip(ws).skip(i + 1) {
                                    let apart = y != y2 || x + w + 8.0 <= *x2 || x2 + w2 + 8.0 <= *x;
                                    assert!(apart, "{ctx}: pills overlap");
                                }
                            }
                            // A second row moves the headline down by exactly its height.
                            assert_eq!(dy > 0.0, at[2].1 > 96.0, "{ctx}");
                            assert!(at[2].1 + 20.0 <= 124.0 + dy, "{ctx}: pill row reaches the headline");
                        }
                    }
                }
                // System tab: the widest state badge fits next to the widest key in a 620 px view.
                let keys = SYSTEM_KEYS.map(|k| text.measure_width(t(k), 12.0, s, FontRole::UiRegular) as f32 / s + 1.0);
                let widest = accel_states().iter().map(|a| (text.measure_width(&a.text(lang), 11.0, s, FontRole::UiBold) as f32 / s).ceil() + 17.0).fold(0.0, f32::max);
                assert!(20.0 + key_column(&keys) + widest <= ONE_COL_W - 12.0, "{lang} {s}: accel badge {widest}");
            }
        }
        // Short rows stay on one line; only a long one wraps.
        assert_eq!(pill_row([80.0, 180.0, 160.0]).1, 0.0);
        assert_eq!(pill_row([80.0, 280.0, 260.0]), ([(20.0, 96.0), (108.0, 96.0), (20.0, 122.0)], PILL_ROW_H));
        assert_eq!(pill_row([80.0, 280.0, 0.0]).1, 0.0);
    }

    #[test]
    fn the_accel_badge_and_readiness_line_are_drawn_in_their_colours() {
        let Some(mut text) = engine() else { return };
        for s in SCALES {
            for (a, c) in [
                (MouseAccelState::from_libinput(Some(&[0, 1]), Some(0.0)), GOOD),
                (MouseAccelState::from_libinput(Some(&[1, 0]), Some(0.0)), BAD),
                (MouseAccelState::from_libinput(Some(&[0, 1]), Some(0.4)), WARN),
            ] {
                for tab in [Tab::Input, Tab::System] {
                    // Pixels of colour `c` with and without the state: the badge adds its own.
                    let mut count = |accel: Option<MouseAccelState>| {
                        let mut st = UiState::new(s);
                        st.tab = tab;
                        st.display = Some(DisplayStack::X11Direct);
                        st.accel = accel;
                        let mut surf = ShmSurface::new_offscreen((WIN_W * s).round() as u32, (WIN_H * s).round() as u32);
                        render(&mut surf, &mut text, &mut st);
                        (0..surf.height() as i32).map(|y| (0..surf.width() as i32).filter(|&x| px(&surf, x, y) == c).count()).sum::<usize>()
                    };
                    let (without, with) = (count(None), count(Some(a.clone())));
                    assert!(with > without + 40, "{s} {tab:?}: {a:?} not drawn in {c:?} ({without} → {with})");
                }
            }
        }
        // The readiness line: amber with what is missing, green when ready, gone once validated.
        let mut st = UiState::new(1.0);
        let (line, c) = readiness_line(&st, "en").unwrap();
        assert_eq!((line.as_str(), c), ("Move mouse for 5 s to validate (0.0 / 5.0 s)", WARN));
        for i in 0..12_400u64 {
            st.input.on_xi2_batch(1_000_000_000 + i * 1_000_000, &[(6.0, 4.0)]);
        }
        let (line, c) = readiness_line(&st, "en").unwrap();
        assert_eq!(c, WARN);
        assert!(line.starts_with("Need 20,000 packets to validate ("), "{line}");
        assert!(readiness_line(&st, "uk").unwrap().0.starts_with("Потрібно 20\u{a0}000 пакетів"));
        for i in 12_400..21_000u64 {
            st.input.on_xi2_batch(1_000_000_000 + i * 1_000_000, &[(6.0, 4.0)]);
        }
        assert_eq!(readiness_line(&st, "en"), Some(("Ready to validate online".to_string(), GOOD)));
        st.replay_name = Some("run.evbin".into());
        assert!(readiness_line(&st, "en").unwrap().0.contains("cannot be validated online"));
        st.validating = true;
        assert_eq!(readiness_line(&st, "en"), None);
    }

    #[test]
    fn system_rows_share_one_value_column() {
        assert_eq!(key_column(&[60.2, 95.0, 80.0]), 111.0);
        assert_eq!(key_column(&[]), 16.0);
        // The rule of the two columns is an Input tab thing only: it never crosses the CCD map.
        let Some(mut text) = engine() else { return };
        for s in SCALES {
            for tab in [Tab::Input, Tab::Frames, Tab::System] {
                let (st, surf) = render_view(&mut text, tab, s, WIN_W, WIN_H);
                let x = ((RIGHT_X - 12.0) * s).round() as i32 - st.scroll.x;
                let top = (STRIP_H * s).round() as i32 + 2;
                let bottom = surf.height() as i32 - 2;
                let line = (top..bottom).filter(|&y| px(&surf, x, y) == LINE).count() as i32;
                if tab == Tab::Input {
                    assert!(line > (bottom - top) / 2, "{s}: the Input tab keeps its rule");
                } else {
                    assert!(line < (bottom - top) / 4, "{s} {tab:?}: a column rule at x {x} ({line} px)");
                }
            }
        }
    }

    /// A card state with a real-looking proof: 3 missed, 1 late, 0 discarded.
    fn card_fixture(s: f32) -> UiState {
        use crate::vblank::{Completion, Mode, VblankStats};
        let mut st = UiState::new(s);
        st.card = true;
        st.display = Some(DisplayStack::X11Direct);
        st.system.os = "NFUA OS 26.04 Beta 8.1 with a long codename to shorten".into();
        st.system.kernel = "7.3.8-nfua2".into();
        st.system.sched = Some("mode=esports · games=1 · names=secret-game".into());
        st.system.slack_ns = 1;
        st.input.pointers = vec![XiPointer { id: 9, name: "Endgame Gear OP1 8k Wireless Gaming Mouse Receiver".into(), node: None, enabled: true }];
        st.input.source_id = Some(9);
        for i in 0..4000u64 {
            st.input.on_xi2_batch(1_000_000_000 + i * 125_000, &[(3.0, 2.0)]);
        }
        let crtc = CrtcRate { x: 0, y: 0, w: 3840, h: 2160, period_ns: 6_944_444 };
        let mut stats = VblankStats::new(6_944_444);
        let mut msc = 100;
        for f in 0..2000u64 {
            let skip = if f % 500 == 499 { 1 } else { 0 };
            msc += 1 + skip;
            stats.on_complete(Completion { target_msc: msc - skip, msc, ust_ns: msc * 6_944_444, submit_ns: 0, mode: Mode::Flip });
        }
        st.frames.crtcs = vec![crtc];
        st.frames.last = Some(ProofOutcome {
            backend: crate::proof::BackendKind::Present,
            stats,
            randr_period_ns: Some(6_944_444),
            measured_period_ns: Some(6_944_450),
            crtc,
            ended: crate::proof::EndReason::Done,
            warnings: Vec::new(),
            wall_ns: 14_000_000_000,
            display_stack: Some(DisplayStack::X11Direct),
        });
        st
    }

    #[test]
    fn the_proof_card_is_1200x630_hard_pixel_and_branded_at_every_scale() {
        use nfua_probe_core::card as core_card;
        let Some(mut text) = engine() else { return };
        let keep = std::env::var_os("NFUA_PROBE_SHOT_DIR").map(std::path::PathBuf::from);
        for s in SCALES {
            for d in STACKS {
                for lang in ["en", "uk"] {
                    let mut st = card_fixture(s);
                    st.display = Some(d);
                    let mut sum = crate::card::summary(&crate::card_state(&st), lang);
                    if lang == "uk" {
                        sum.validated_id = Some("7k9m2x4p".into());
                    }
                    let surf = crate::card::render(&mut text, &sum, lang, s);
                    let (w, h) = (surf.width() as i32, surf.height() as i32);
                    assert_eq!((w, h), ((1200.0 * s).round() as i32, (630.0 * s).round() as i32));
                    let mut gold = 0;
                    for y in 0..h {
                        for x in 0..w {
                            let c = px(&surf, x, y);
                            assert!(core_card::PALETTE.contains(&c), "{s} {d:?} {lang}: {c:?} at {x},{y}");
                            gold += i32::from(c == core_card::GOLD);
                        }
                    }
                    assert!(gold > 0, "{s}: the logo's gold centre is on the card");
                    // The accent bar and the filled stack pill carry the stack's colour.
                    let want = core_card::tone_colour(crate::card::stack_kind(d).tone());
                    let bar = core_card::border(2.0, s);
                    assert!((0..bar).all(|y| px(&surf, w / 2, y) == want), "{s} {d:?}: accent bar");
                    let head = ((2.0 + 64.0) * s).round() as i32;
                    assert!((w * 3 / 4..w).any(|x| (bar + 2..head - 2).any(|y| px(&surf, x, y) == want)), "{s} {d:?}: no stack pill");
                    if let Some(dir) = &keep {
                        let _ = std::fs::create_dir_all(dir);
                        let _ = surf.save_png(&dir.join(format!("card-{}-{lang}-{s}.png", d.key())));
                    }
                }
            }
        }
    }

    #[test]
    fn the_card_summary_carries_the_real_numbers_and_the_frame_proof() {
        let st = card_fixture(1.0);
        let sum = crate::card::summary(&crate::card_state(&st), "en");
        assert_eq!(sum.input.polling_tier_hz, Some(8000));
        assert_eq!(sum.input.target_us, 125);
        assert_eq!(sum.input.packets, 4000);
        assert_eq!(sum.input.wakeup_bins[0], 4000);
        assert_eq!(sum.input.events_per_wakeup, Some(1.0));
        assert_eq!(sum.input.histogram.len(), 64);
        assert_eq!(sum.input.histogram[16], 3999, "every 125 µs interval at T");
        assert_eq!(sum.mouse, "Endgame Gear OP1 8k Wireless Gaming Mouse Receiver");
        assert_eq!(sum.monitor, "3840×2160 · 144 Hz");
        let f = sum.frames.as_ref().expect("a frame proof");
        assert_eq!(f.dropped_frames, 4, "4 late frames, each one repeated VBlank: 4 drops, never 8");
        assert_eq!(f.sync_mode, "XPresent · FLIP");
        assert!((f.measured_hz - 144.0).abs() < 0.01, "{}", f.measured_hz);
        assert_eq!(f.p99_frametime_ms, Some(6.944), "4 double frames in 2000 stay above p99");
        assert_eq!(st.frames.last.as_ref().unwrap().stats.frametime.max(), Some(13_888), "a skipped VBlank is a double frame");
        assert_eq!(sum.system_rows[0].value, "nfua-sched · esports");
        assert_eq!(sum.display_stack, Some(nfua_probe_core::summary::DisplayStackKind::X11Uncomposited));
        assert_eq!(sum.clock_source, nfua_probe_core::summary::ClockSource::Xinput2Us);
        assert!(nfua_probe_core::validate::can_validate(&sum).is_err(), "no sustained motion in the fixture");
    }

    #[test]
    fn the_monitor_fact_prefers_the_measured_rate() {
        let st = card_fixture(1.0);
        assert_eq!(monitor_fact(&st.frames), "3840×2160 · 144 Hz");
        let mut f = st.frames.clone();
        f.last = None;
        f.crtcs[0].period_ns = 16_683_350;
        assert_eq!(monitor_fact(&f), "3840×2160 · 59.94 Hz");
        f.crtcs[0].period_ns = 0;
        assert_eq!(monitor_fact(&f), "3840×2160");
        assert_eq!(monitor_fact(&FramesState::default()), "—");
    }

    #[test]
    fn burst_scale_includes_32_plus_tail_and_shutter_uses_measured_hz() {
        // B14: 32+ tail sum exceeds individual bucket max -> maxb must include tail so bars never overflow.
        let mut b = [0u64; BURST_BUCKETS];
        b[1] = 2;
        b[32] = 5;
        b[33] = 5;
        assert_eq!(burst_scale(&b), (10, 10));

        // BUG-07: Shutter uses measured_hz when RandR period_ns == 0.
        let mut f = FramesState::default();
        let crtc = CrtcRate { x: 0, y: 0, w: 1920, h: 1080, period_ns: 0 };
        f.crtcs = vec![crtc];
        assert!((shutter_hz(&f) - 60.0).abs() < 1e-6);
        f.last = Some(ProofOutcome {
            backend: crate::proof::BackendKind::Present,
            stats: crate::vblank::VblankStats::new(0),
            randr_period_ns: None,
            measured_period_ns: Some(16_964_104), // ~58.948 Hz
            crtc,
            ended: EndReason::Done,
            warnings: vec![],
            wall_ns: 10_000_000_000,
            display_stack: None,
        });
        assert!((shutter_hz(&f) - 58.948).abs() < 0.01, "{}", shutter_hz(&f));
    }

    #[test]
    fn light_palette_renders_light_canvas_and_system_tab_exposes_export_buttons() {
        // BUG-02 + BUG-05 + BUG-08: Light theme renders light bg/panel, System tab exposes Export & ExportJson,
        // and ellipsize truncates cleanly with `…`.
        let Some(mut text) = engine() else { return };
        let mut st = UiState::new(1.0);
        st.palette = Palette::for_mode(nfua_common_rs::theme::ThemeMode::Light);
        st.tab = Tab::System;
        st.message = Some(("Saved /very/long/path/to/nfua-latency-probe-1234567890.png".into(), false));
        let mut surf = ShmSurface::new_offscreen(WIN_W as u32, WIN_H as u32);
        render(&mut surf, &mut text, &mut st);
        assert_eq!(px(&surf, 2, (STRIP_H as i32) + 4), Palette::LIGHT.bg);
        assert_eq!(px(&surf, 2, 2), Palette::LIGHT.panel);
        assert!(st.hits.iter().any(|(_, a)| *a == Action::Export), "Export proof card button on System tab");
        assert!(st.hits.iter().any(|(_, a)| *a == Action::ExportJson), "Export JSON button on System tab");

        let mut measure = |s: &str| s.chars().count() as f32;
        let short = ellipsize("Saved /a/b/c/nfua-latency-probe.png", 12.0, &mut measure);
        assert!(short.ends_with('…') && measure(&short) <= 12.0, "{short}");
        assert_eq!(ellipsize("OK", 12.0, &mut measure), "OK");
    }

    #[test]
    fn uk_localization_polish_strings() {
        // BUG-10: verify polished Ukrainian strings.
        let t = |en: &'static str| crate::strings::tr_in("uk", en);
        assert_eq!(t("Roll two keys or mash to start."), "Швидко чергуйте дві клавіші або натискайте клавіші.");
        assert_eq!(t("bars"), "смуги");
        assert_eq!(t("ctxsw/s"), "перем./с");
        assert_eq!(t("Accel"), "Прискорення");
        assert_eq!(t("Mouse accel"), "Прискорення миші");
        assert_eq!(t("sustained motion"), "безперервного руху");
    }
}
