//! The platform-neutral summary of one probe run: what a proof card shows and what online
//! validation submits. Each platform fills it from its own measurements; nothing in it may name
//! the user, the machine, a device path or a process (see [`crate::privacy`]).

use crate::accel::MouseAccelState;
use crate::stats::WAKEUP_LABELS;

/// The display path frames take to the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayStackKind {
    /// Native X11, no compositor: direct scan-out.
    X11Uncomposited,
    /// Native X11 under a compositor.
    X11Composited,
    /// Wayland or XWayland: always composited.
    WaylandComposited,
    /// Windows desktop window manager composition.
    WindowsDwm,
    /// Windows flip-model swap chain promoted to direct / independent flip.
    WindowsFlipDirect,
}

/// How good a display stack is for latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Warn,
    Bad,
}

impl DisplayStackKind {
    /// Stable id of the v1 validation schema.
    pub fn key(self) -> &'static str {
        match self {
            Self::X11Uncomposited => "x11_uncomposited",
            Self::X11Composited => "x11_composited",
            Self::WaylandComposited => "wayland_composited",
            Self::WindowsDwm => "windows_dwm",
            Self::WindowsFlipDirect => "windows_flip_direct",
        }
    }

    /// English label (`display_label` of the payload).
    pub fn label(self) -> &'static str {
        match self {
            Self::X11Uncomposited => "X11 · Uncomposited Direct",
            Self::X11Composited => "X11 · Composited",
            Self::WaylandComposited => "Wayland / XWayland · Composited",
            Self::WindowsDwm => "Windows · Composited",
            Self::WindowsFlipDirect => "Windows · Flip Direct",
        }
    }

    /// The card's pill text (English; translated by [`crate::strings`]).
    pub fn pill(self) -> &'static str {
        match self {
            Self::X11Uncomposited => "X11 · UNCOMPOSITED DIRECT",
            Self::X11Composited => "X11 · COMPOSITED",
            Self::WaylandComposited => "WAYLAND · COMPOSITED",
            Self::WindowsDwm => "WINDOWS · COMPOSITED",
            Self::WindowsFlipDirect => "WINDOWS · FLIP DIRECT",
        }
    }

    pub fn tone(self) -> Tone {
        match self {
            Self::X11Uncomposited | Self::WindowsFlipDirect => Tone::Good,
            Self::X11Composited => Tone::Warn,
            Self::WaylandComposited | Self::WindowsDwm => Tone::Bad,
        }
    }

    pub fn parse(key: &str) -> Option<Self> {
        [Self::X11Uncomposited, Self::X11Composited, Self::WaylandComposited, Self::WindowsDwm, Self::WindowsFlipDirect]
            .into_iter()
            .find(|d| d.key() == key)
    }
}

/// The clock the report timestamps come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockSource {
    /// Linux evdev µs stamps taken by the kernel.
    KernelEvdevUs,
    /// X server delivery (XI2 receipt) on `CLOCK_MONOTONIC`.
    Xinput2Us,
    /// Win32 raw input on `QueryPerformanceCounter`.
    Win32RawInputQpcUs,
}

impl ClockSource {
    pub fn key(self) -> &'static str {
        match self {
            Self::KernelEvdevUs => "kernel_evdev_us",
            Self::Xinput2Us => "xinput2_us",
            Self::Win32RawInputQpcUs => "win32_rawinput_qpc_us",
        }
    }

    /// The card's source pill (English; translated by [`crate::strings`]).
    pub fn pill(self) -> &'static str {
        match self {
            Self::KernelEvdevUs => "KERNEL µs",
            Self::Xinput2Us => "X SERVER µs",
            Self::Win32RawInputQpcUs => "RAW INPUT QPC",
        }
    }

    /// Whether the stamps are taken where the report enters the OS (the good case).
    pub fn tone(self) -> Tone {
        match self {
            Self::KernelEvdevUs | Self::Win32RawInputQpcUs => Tone::Good,
            Self::Xinput2Us => Tone::Warn,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Windows,
}

impl Platform {
    pub fn key(self) -> &'static str {
        match self {
            Platform::Linux => "linux",
            Platform::Windows => "windows",
        }
    }
}

/// The input numbers of one run.
#[derive(Debug, Clone, PartialEq)]
pub struct InputNumbers {
    pub polling_hz: f64,
    pub polling_tier_hz: Option<u32>,
    /// Tier interval `T` in µs (1000 when no tier is known yet).
    pub target_us: u64,
    pub packets: u64,
    pub missing: u64,
    /// `missing / (packets + missing)` ([`crate::stats::missing_share`]).
    pub miss_rate: f64,
    pub overflow: u64,
    /// Seconds of sustained motion (the readiness gate: at least 5).
    pub sustained_s: f64,
    /// Elapsed seconds of a completed benchmark ([`crate::bench::Benchmark::run_elapsed_s`]):
    /// the submitted `duration_s` when set, else the sustained motion time.
    pub run_s: Option<f64>,
    /// Share (0..1) of intervals within `T/8` of `T`.
    pub stability: Option<f64>,
    pub jitter_sigma_us: Option<f64>,
    pub p50_us: Option<u64>,
    pub p99_us: Option<u64>,
    pub p999_us: Option<u64>,
    pub delivery_p50_us: Option<u64>,
    pub delivery_p99_us: Option<u64>,
    pub delivery_p999_us: Option<u64>,
    pub events_per_wakeup: Option<f64>,
    /// [`crate::hist::COMPACT_BINS`] counts over `0..4·T`.
    pub histogram: Vec<u32>,
    /// Events per wakeup in the bins of [`WAKEUP_LABELS`].
    pub wakeup_bins: [u64; 8],
}

impl Default for InputNumbers {
    fn default() -> Self {
        Self {
            polling_hz: 0.0,
            polling_tier_hz: None,
            target_us: 1000,
            packets: 0,
            missing: 0,
            miss_rate: 0.0,
            overflow: 0,
            sustained_s: 0.0,
            run_s: None,
            stability: None,
            jitter_sigma_us: None,
            p50_us: None,
            p99_us: None,
            p999_us: None,
            delivery_p50_us: None,
            delivery_p99_us: None,
            delivery_p999_us: None,
            events_per_wakeup: None,
            histogram: vec![0; crate::hist::COMPACT_BINS],
            wakeup_bins: [0; WAKEUP_LABELS.len()],
        }
    }
}

impl InputNumbers {
    /// The `duration_s` to submit: a completed benchmark's elapsed time, else the sustained
    /// motion time.
    pub fn duration_s(&self) -> f64 {
        self.run_s.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(self.sustained_s)
    }
}

/// The frame-pacing proof.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameSummary {
    /// The rate the display mode claims.
    pub refresh_hz: f64,
    /// The rate the VBlank stamps measured.
    pub measured_hz: f64,
    pub frame_count: u64,
    /// Refreshes the probe missed or that the display dropped.
    pub dropped_frames: u64,
    pub p99_frametime_ms: Option<f64>,
    /// `XPresent · FLIP`, `DXGI · FLIP_DISCARD`, …
    pub sync_mode: String,
}

/// One line of the card's System box: an English key ([`crate::strings`] translates it) and a
/// value that is already scrubbed.
#[derive(Debug, Clone, PartialEq)]
pub struct SystemRow {
    pub key: &'static str,
    pub value: String,
}

/// Everything a card shows and a validation submits.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeSummary {
    pub platform: Platform,
    pub os_name: String,
    pub kernel: String,
    pub display_stack: Option<DisplayStackKind>,
    pub clock_source: ClockSource,
    pub cpu: String,
    pub gpu: String,
    /// `3840×2160 · 144 Hz`.
    pub monitor: String,
    pub mouse: String,
    pub scheduler: String,
    /// The OS timer resolution in µs, where the platform has one.
    pub timer_res_us: Option<f64>,
    pub input: InputNumbers,
    pub frames: Option<FrameSummary>,
    pub system_rows: Vec<SystemRow>,
    /// The OS pointer acceleration of the measured mouse: the card's `Mouse accel` row. Local
    /// only: the v1 payload has no field for it.
    pub mouse_accel: Option<MouseAccelState>,
    /// The online validation id once the run was validated.
    pub validated_id: Option<String>,
    /// The numbers come from a recorded stream, not a live mouse.
    pub replay: bool,
    /// Sample numbers (`--card-demo`), not a measurement: no validation badge is drawn on them…
    pub demo: bool,
    /// …unless a test render asks for it explicitly.
    pub demo_badge: bool,
}

impl ProbeSummary {
    /// The validation id the card may show: only of a real run (a demo only for a test render).
    pub fn badge_id(&self) -> Option<&str> {
        self.validated_id.as_deref().filter(|_| !self.demo || self.demo_badge)
    }

    /// The `duration_s` to submit: a completed benchmark's elapsed time, else the sustained
    /// motion time.
    pub fn duration_s(&self) -> f64 {
        self.input.duration_s()
    }
}

impl ProbeSummary {
    pub fn new(platform: Platform, clock_source: ClockSource) -> Self {
        Self {
            platform,
            os_name: String::new(),
            kernel: String::new(),
            display_stack: None,
            clock_source,
            cpu: String::new(),
            gpu: String::new(),
            monitor: String::new(),
            mouse: String::new(),
            scheduler: String::new(),
            timer_res_us: None,
            input: InputNumbers::default(),
            frames: None,
            system_rows: Vec::new(),
            mouse_accel: None,
            validated_id: None,
            replay: false,
            demo: false,
            demo_badge: false,
        }
    }
}
