//! The one input thread: `ppoll([x_fd, ev_fd, wake_efd], None)`.
//!
//! It sleeps with no timeout while the mouse is still. Each wakeup is stamped once on
//! `CLOCK_MONOTONIC`; the evdev node is drained first (so the matcher already holds the kernel
//! packets), then the X queue. Kernel packets carry their own µs stamps and are measured one by
//! one; the XI2 events of one wakeup share its receipt stamp and are measured as one batch (one
//! real interval, `k` filled report slots), never as `k − 1` fake `0 µs` intervals.
//!
//! On XWayland the pointers carry no `Device Node`: the readable relative pointers under
//! `/dev/input` (the opt-in `71-nfua-pointer-uaccess` rule) are opened instead, and the first one
//! that moves becomes the kernel source. The thread owns all statistics; at most every 100 ms, and only
//! when new packets arrived, it copies a [`Snapshot`] into a mutex and bumps a generation
//! counter, so the UI repaints only when something changed.
//!
//! The keyboard is measured on the same thread, and only while the probe window has the focus
//! ([`Control::kbd_armed`]): the first readable keyboard node that types becomes the source (kernel
//! µs stamps); without one, the X server's raw key events are stamped on receipt. Key codes never
//! leave [`KeyStats`].
//!
//! The thread also owns the [`Benchmark`]: every report is admitted (or ignored) by it on the
//! report's own monotonic stamp, so a run locks exactly at its 20 s / 20 000th report and no
//! report behind that is ever measured.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use nfua_common_rs::display_hz::ppoll_ns;
use nfua_common_rs::input_timing::{MissingCounter, PollingTracker, PAUSE_NS};
use nfua_probe_core::bench::{Admit, BenchCmd, Benchmark, Effect};
use nfua_probe_core::keyboard::{KeyClass, KeyClock, KeyEvent, KeyStats};
use x11rb::connection::Connection;
use x11rb::rust_connection::RustConnection;

use crate::evdev::{self, EvdevNode, FrameParser, KeyItem, KeyParser, OpenError, Packet};
use crate::hist::FixedHist;
use crate::matcher::Matcher;
use crate::xi2::{self, Raw, XiPointer};

/// Snapshot spacing.
pub const PUBLISH_NS: u64 = 100_000_000;
/// Buckets of the events-per-wakeup histogram (last one = 64 or more).
pub const BURST_BUCKETS: usize = 65;

/// `clock_gettime(CLOCK_MONOTONIC)` in ns.
pub fn mono_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: valid out-pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// Statistics of one timestamp source.
#[derive(Debug, Clone, Default)]
pub struct SourceStats {
    pub poll: PollingTracker,
    /// Report intervals in µs (pauses excluded).
    pub intervals: FixedHist,
    pub missing: MissingCounter,
    pub packets: u64,
    last: Option<u64>,
}

impl SourceStats {
    fn on_packet(&mut self, t_ns: u64, dx: i32, dy: i32) {
        if let Some(prev) = self.last {
            let iv = t_ns.saturating_sub(prev);
            if iv < PAUSE_NS {
                self.intervals.record(iv / 1000);
            }
        }
        self.last = Some(t_ns.max(self.last.unwrap_or(0)));
        self.poll.on_packet(t_ns);
        self.missing.on_report(t_ns, dx, dy, self.poll.target_ns());
        self.packets += 1;
    }

    /// One wakeup's reports under one receipt stamp (XI2 delivery): the gap since the previous
    /// wakeup is recorded once, the `k` reports feed the rate and fill `k` slots of the miss
    /// counter.
    fn on_batch(&mut self, t_ns: u64, moves: &[(i32, i32)]) {
        if moves.is_empty() {
            return;
        }
        if let Some(prev) = self.last {
            let iv = t_ns.saturating_sub(prev);
            if iv < PAUSE_NS {
                self.intervals.record(iv / 1000);
            }
        }
        self.last = Some(t_ns.max(self.last.unwrap_or(0)));
        for _ in moves {
            self.poll.on_packet(t_ns);
        }
        self.missing.on_batch(t_ns, moves, self.poll.target_ns());
        self.packets += moves.len() as u64;
    }

    /// Share of intervals within `T/8` of the tier interval.
    pub fn stability(&self) -> Option<f64> {
        let t = self.poll.target_ns()? / 1000;
        self.intervals.share_within(t, t / 8)
    }

    /// The polling rate the run sustained (the card's, the payload's and a locked run's
    /// headline), never the fading live rate.
    pub fn sustained_hz(&self) -> f64 {
        nfua_probe_core::stats::sustained_polling_hz(self.intervals.percentile(0.5), self.poll.peak_hz(), self.poll.tier())
    }

    /// Reports were lost in front of the next packet (reader overflow): nothing is measured
    /// across the hole.
    fn discontinuity(&mut self) {
        self.last = None;
        self.poll.discontinuity();
        self.missing.discontinuity();
    }

    /// `p99.9 − p50` in µs.
    pub fn spread_us(&self) -> Option<u64> {
        Some(self.intervals.percentile(0.999)?.saturating_sub(self.intervals.percentile(0.5)?))
    }
}

/// Which clock the headline numbers come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Kernel evdev µs stamps.
    Kernel,
    /// X server delivery (XI2 receipt).
    Delivery,
}

/// Everything the UI shows about input.
#[derive(Debug, Clone)]
pub struct InputStats {
    pub kernel: SourceStats,
    pub xi2: SourceStats,
    pub matcher: Matcher,
    /// Kernel buffer overflows (`SYN_DROPPED`).
    pub overflow: u64,
    /// XI2 events delivered per wakeup.
    pub bursts: [u64; BURST_BUCKETS],
    pub wakeups: u64,
    pub source_id: Option<u16>,
    pub node: Option<String>,
    pub kernel_state: KernelState,
    /// The X server is XWayland (pointers without kernel nodes are normal there).
    pub xwayland: bool,
    pub pointers: Vec<XiPointer>,
    pub error: Option<String>,
    pub last_ns: u64,
    /// The 20 s benchmark (live, counting down, recording or locked).
    pub bench: Benchmark,
    /// Keyboard polling, taps and chatter.
    pub keys: KeyStats,
    /// Where the key stamps come from.
    pub kbd: KbdSource,
    /// `eventN` of the keyboard being measured (kernel stamps).
    pub kbd_node: Option<String>,
    /// Keys are measured: the probe window has the focus.
    pub kbd_armed: bool,
}

/// The keyboard clock and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KbdSource {
    /// This many readable keyboard nodes: kernel µs stamps.
    Kernel(usize),
    /// Keyboard nodes exist but are not readable: X server delivery stamps.
    NoAccess,
    /// No keyboard node at all (virtual or remote display): X server delivery stamps.
    #[default]
    NoNode,
}

impl KbdSource {
    pub fn key(self) -> &'static str {
        match self {
            KbdSource::Kernel(_) => "kernel",
            KbdSource::NoAccess => "no-access",
            KbdSource::NoNode => "no-node",
        }
    }
}

/// Whether kernel timestamps are on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelState {
    On,
    /// The pointer node is not readable: the opt-in rule is not installed.
    NoAccess,
    /// No node for the chosen pointer (virtual / XTEST / remote).
    NoNode,
    Error(String),
}

impl Default for InputStats {
    fn default() -> Self {
        Self {
            kernel: SourceStats::default(),
            xi2: SourceStats::default(),
            matcher: Matcher::new(),
            overflow: 0,
            bursts: [0; BURST_BUCKETS],
            wakeups: 0,
            source_id: None,
            node: None,
            kernel_state: KernelState::NoNode,
            xwayland: false,
            pointers: Vec::new(),
            error: None,
            last_ns: 0,
            bench: Benchmark::new(),
            keys: KeyStats::new(KeyClock::Delivery),
            kbd: KbdSource::NoNode,
            kbd_node: None,
            kbd_armed: false,
        }
    }
}

impl InputStats {
    pub fn reset_counters(&mut self) {
        self.kernel = SourceStats::default();
        self.xi2 = SourceStats::default();
        self.matcher.reset();
        self.overflow = 0;
        self.bursts = [0; BURST_BUCKETS];
        self.wakeups = 0;
    }

    /// The kernel stream lost reports (`SYN_DROPPED`): break the intervals and the pairing before
    /// any packet behind the hole is counted.
    pub fn kernel_discontinuity(&mut self) {
        self.kernel.discontinuity();
        self.matcher.discontinuity();
    }

    /// Reports the benchmark counts: the kernel's when its stamps are on (also right after a
    /// reset, before the first kernel packet), else the X server's.
    fn bench_packets(&self) -> u64 {
        if self.kernel_state == KernelState::On {
            self.kernel.packets
        } else {
            self.xi2.packets
        }
    }

    /// Ask the benchmark about a report stamped `t_ns`; clears the numbers when a run starts.
    fn admit(&mut self, t_ns: u64) -> Admit {
        let a = self.bench.admit(t_ns, self.bench_packets());
        if a.reset {
            self.reset_counters();
        }
        a
    }

    /// A benchmark command at `now_ns`; returns what it did to the numbers.
    pub fn bench_command(&mut self, cmd: BenchCmd, now_ns: u64) -> Effect {
        let e = self.bench.command(cmd, now_ns);
        if e == Effect::Reset {
            self.reset_counters();
        }
        e
    }

    /// Run the benchmark's clock to `now_ns` (the countdown and the 30 s cap end on time alone).
    pub fn bench_tick(&mut self, now_ns: u64) -> Effect {
        let e = self.bench.tick(now_ns, self.bench_packets());
        if e == Effect::Reset {
            self.reset_counters();
        }
        e
    }

    /// One kernel report, if the benchmark admits it.
    pub fn on_kernel_gated(&mut self, p: &Packet) -> bool {
        if !self.admit(p.t_ns).record {
            return false;
        }
        self.on_kernel(p);
        true
    }

    /// One wakeup's raw motion, admitted report by report: a run that ends inside the batch
    /// keeps only the reports in front of its end. The admitted reports are measured as one
    /// batch.
    pub fn on_xi2_batch_gated(&mut self, t_recv: u64, motions: &[(f64, f64)]) -> bool {
        let mut n = 0;
        while n < motions.len() {
            // The X reports admitted in front of this one count toward the run already.
            let counted = if self.kernel_state == KernelState::On { 0 } else { n as u64 };
            let a = self.bench.admit(t_recv, self.bench_packets() + counted);
            if a.reset {
                self.reset_counters();
            }
            if !a.record {
                break;
            }
            n += 1;
        }
        self.on_xi2_batch(t_recv, &motions[..n]);
        n > 0
    }

    pub fn on_kernel(&mut self, p: &Packet) {
        if p.resync {
            self.kernel_discontinuity();
        }
        self.kernel.on_packet(p.t_ns, p.dx, p.dy);
        if p.moved() {
            self.matcher.on_kernel(p.t_ns, p.dx, p.dy);
        }
        self.last_ns = self.last_ns.max(p.t_ns);
    }

    /// One wakeup's worth of raw motion `(dx, dy)` received at `t_recv`.
    pub fn on_xi2_batch(&mut self, t_recv: u64, motions: &[(f64, f64)]) {
        if motions.is_empty() {
            return;
        }
        self.wakeups += 1;
        self.bursts[motions.len().min(BURST_BUCKETS - 1)] += 1;
        let moves: Vec<(i32, i32)> = motions.iter().map(|&(dx, dy)| (dx.round() as i32, dy.round() as i32)).collect();
        self.xi2.on_batch(t_recv, &moves);
        if self.kernel_state == KernelState::On {
            for &(dx, dy) in motions {
                self.matcher.on_x(t_recv, dx, dy);
            }
        }
        self.last_ns = self.last_ns.max(t_recv);
    }

    /// The headline source.
    pub fn source(&self) -> Source {
        if self.kernel_state == KernelState::On && self.kernel.packets > 0 {
            Source::Kernel
        } else {
            Source::Delivery
        }
    }

    pub fn headline(&self) -> &SourceStats {
        match self.source() {
            Source::Kernel => &self.kernel,
            Source::Delivery => &self.xi2,
        }
    }

    /// Mean XI2 events per wakeup.
    pub fn events_per_wakeup(&self) -> Option<f64> {
        (self.wakeups > 0).then(|| self.xi2.packets as f64 / self.wakeups as f64)
    }

    /// JSON for `--status`, `--replay` and the proof card.
    pub fn to_json(&self, now_ns: u64) -> serde_json::Value {
        let src = |s: &SourceStats| {
            serde_json::json!({
                "packets": s.packets,
                "live_hz": (s.poll.live_hz(now_ns) * 10.0).round() / 10.0,
                "peak_hz": (s.poll.peak_hz() * 10.0).round() / 10.0,
                "sustained_hz": (s.sustained_hz() * 10.0).round() / 10.0,
                "tier": s.poll.tier(),
                "p50_us": s.intervals.percentile(0.5),
                "p99_us": s.intervals.percentile(0.99),
                "p999_us": s.intervals.percentile(0.999),
                "sigma_us": s.intervals.stddev().map(|v| (v * 100.0).round() / 100.0),
                "stability": s.stability().map(|v| (v * 10000.0).round() / 10000.0),
                "missing": s.missing.missing,
                "sustained_reports": s.missing.sustained_reports,
                "sustained_s": (s.missing.sustained_ns as f64 / 1e7).round() / 100.0,
                "drop_rate": s.missing.drop_rate(),
            })
        };
        serde_json::json!({
            "source": match self.source() { Source::Kernel => "kernel", Source::Delivery => "delivery" },
            "kernel_timestamps": match &self.kernel_state {
                KernelState::On => "on".to_string(),
                KernelState::NoAccess => "no-access".to_string(),
                KernelState::NoNode => "no-node".to_string(),
                KernelState::Error(e) => format!("error: {e}"),
            },
            "device_id": self.source_id,
            "node": self.node,
            "kernel": src(&self.kernel),
            "xi2": src(&self.xi2),
            "overflow": self.overflow,
            "events_per_wakeup": self.events_per_wakeup(),
            "latency": {
                "matched": self.matcher.matched,
                "unmatched": self.matcher.unmatched,
                "p50_us": self.matcher.latency.percentile(0.5),
                "p99_us": self.matcher.latency.percentile(0.99),
                "p999_us": self.matcher.latency.percentile(0.999),
            },
            "error": self.error,
            "bench": bench_json(&self.bench, now_ns, self.bench_packets()),
            "keyboard": {
                "source": self.kbd.key(),
                "armed": self.kbd_armed,
                "stats": self.keys.to_json(),
            },
        })
    }
}

/// The benchmark for `--status`: its state, the clock and the reports it counts.
pub fn bench_json(b: &Benchmark, now_ns: u64, packets: u64) -> serde_json::Value {
    use nfua_probe_core::bench::BenchState;
    let (state, extra) = match b.state(now_ns) {
        BenchState::Live => ("live", serde_json::json!({})),
        BenchState::Countdown { remaining_s } => ("countdown", serde_json::json!({ "remaining_s": (remaining_s * 10.0).round() / 10.0 })),
        BenchState::Recording { elapsed_s, .. } => ("recording", serde_json::json!({ "elapsed_s": (elapsed_s * 10.0).round() / 10.0 })),
        BenchState::Locked { run, elapsed_s } => ("locked", serde_json::json!({ "run": run, "elapsed_s": (elapsed_s * 1000.0).round() / 1000.0 })),
        BenchState::Incomplete { .. } => ("incomplete", serde_json::json!({})),
    };
    let mut j = serde_json::json!({ "state": state, "packets": packets });
    if let (Some(o), Some(e)) = (j.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    j
}

/// Feed a whole replay stream; returns the stats. Key events in it (a keyboard capture) feed the
/// keyboard numbers on kernel stamps.
pub fn replay(bytes: &[u8]) -> InputStats {
    let (packets, overflow) = evdev::parse_stream(bytes);
    let mut s = InputStats { kernel_state: KernelState::On, overflow, ..InputStats::default() };
    for p in &packets {
        s.on_kernel(p);
    }
    replay_keys(&mut s, bytes);
    s
}

/// Feed the key events of a keyboard capture (`cat /dev/input/eventN > FILE`) into `s`.
pub fn replay_keys(s: &mut InputStats, bytes: &[u8]) {
    let mut parser = KeyParser::default();
    let mut items = Vec::new();
    parser.push_bytes(bytes, &mut items);
    if !items.iter().any(|k| matches!(k, KeyItem::Key { .. })) {
        return;
    }
    s.keys = KeyStats::new(KeyClock::Kernel);
    s.kbd = KbdSource::Kernel(1);
    s.kbd_armed = true;
    feed_keys(&mut s.keys, &items, None);
    if let Some(t) = s.keys.last_ns {
        s.last_ns = s.last_ns.max(t);
    }
}

/// Key items of one read, received at `recv_ns` (none for a replay).
fn feed_keys(keys: &mut KeyStats, items: &[KeyItem], recv_ns: Option<u64>) {
    for k in items {
        match *k {
            KeyItem::Key { t_ns, code, down } => keys.on_key(KeyEvent { t_ns, code, class: KeyClass::of_linux(code), down, recv_ns }),
            KeyItem::Dropped => keys.discontinuity(),
        }
    }
}

/// The clock the key numbers of a keyboard source run on.
fn kbd_clock(src: KbdSource) -> KeyClock {
    if matches!(src, KbdSource::Kernel(_)) {
        KeyClock::Kernel
    } else {
        KeyClock::Delivery
    }
}

/// The key numbers for a keyboard source, empty.
fn fresh_keys(src: KbdSource) -> KeyStats {
    KeyStats::new(kbd_clock(src))
}

/// The keyboards the thread reads, and which one is measured.
#[derive(Debug, Default)]
pub struct Keyboards {
    /// Every readable keyboard node, sorted by event number.
    pub nodes: Vec<(EvdevNode, KeyParser)>,
    /// Index into `nodes` of the keyboard being measured (the first one that typed).
    pub active: Option<usize>,
    /// The X keyboard being measured (no kernel keyboard).
    pub x_active: Option<u16>,
    /// Bumped whenever `nodes` is replaced: poll readiness of an older list is never read.
    pub generation: u64,
}

impl Keyboards {
    /// Bring the open nodes in line with `root`'s keyboards: nodes still listed stay open (with
    /// their parsers), new ones are opened, vanished ones closed. The numbers start over when
    /// the measured keyboard is gone, when the clock changes (kernel ↔ X delivery), or on
    /// `reset`. Returns whether the node list changed.
    pub fn reconcile(&mut self, root: &std::path::Path, st: &mut InputStats, reset: bool) -> bool {
        let paths = evdev::list_keyboards(root);
        let active_path = self.active.and_then(|i| self.nodes.get(i)).map(|(n, _)| n.path.clone());
        let mut old: Vec<Option<(EvdevNode, KeyParser)>> = std::mem::take(&mut self.nodes).into_iter().map(Some).collect();
        let mut denied = false;
        let mut changed = false;
        for p in &paths {
            if let Some(slot) = old.iter_mut().find(|o| o.as_ref().is_some_and(|(n, _)| &n.path == p)) {
                self.nodes.extend(slot.take());
                continue;
            }
            match EvdevNode::open_keyboard(p) {
                Ok(n) => {
                    self.nodes.push((n, KeyParser::default()));
                    changed = true;
                }
                Err(OpenError::NoAccess) => denied = true,
                Err(_) => {}
            }
        }
        changed |= old.iter().any(Option::is_some);
        if changed {
            self.generation += 1;
        }
        let src = if !self.nodes.is_empty() {
            KbdSource::Kernel(self.nodes.len())
        } else if denied {
            KbdSource::NoAccess
        } else {
            KbdSource::NoNode
        };
        st.kbd = src;
        self.active = active_path.as_ref().and_then(|ap| self.nodes.iter().position(|(n, _)| &n.path == ap));
        let lost_active = active_path.is_some() && self.active.is_none();
        let clock_changed = st.keys.clock != kbd_clock(src);
        if reset || lost_active || clock_changed {
            self.restart(st, src);
        }
        changed
    }

    /// New numbers on the clock of `src`; no keyboard is the source any more.
    fn restart(&mut self, st: &mut InputStats, src: KbdSource) {
        st.keys = fresh_keys(src);
        st.kbd_node = None;
        self.active = None;
        self.x_active = None;
    }

    /// The X keyboard being measured left the hierarchy (`present` = the enabled X keyboards).
    pub fn x_hierarchy(&mut self, st: &mut InputStats, present: &[u16]) {
        if self.x_active.is_some_and(|id| !present.contains(&id)) {
            let src = st.kbd;
            self.restart(st, src);
        }
    }
}

// ---------------------------------------------------------------------------
// The thread
// ---------------------------------------------------------------------------

/// What the UI asks of the thread.
#[derive(Debug, Default)]
pub struct Control {
    pub stop: AtomicBool,
    pub reset: AtomicBool,
    /// The probe window has the focus: keys are measured.
    pub kbd_armed: AtomicBool,
    /// `Some(id)` = follow this XI2 device; `None` = the first one that moves.
    pub choose: Mutex<Option<Option<u16>>>,
    /// Benchmark commands with their sequence numbers, oldest first.
    pub bench: Mutex<Vec<(u64, BenchCmd)>>,
    bench_seq: AtomicU64,
    /// The last command whose result is in the published snapshot.
    bench_done: AtomicU64,
}

pub struct Shared {
    pub snap: Mutex<InputStats>,
    pub generation: AtomicU64,
    pub control: Control,
    wake_fd: OwnedFd,
    /// Readable after every published snapshot (the UI polls it).
    notify_fd: OwnedFd,
}

impl Shared {
    /// The fd the UI polls: readable after every published snapshot.
    pub fn notify_fd(&self) -> i32 {
        self.notify_fd.as_raw_fd()
    }

    pub fn lock(&self) -> MutexGuard<'_, InputStats> {
        self.snap.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn notify(&self) {
        let one: u64 = 1;
        // SAFETY: eventfd write of 8 bytes.
        unsafe { libc::write(self.notify_fd.as_raw_fd(), (&one as *const u64).cast(), 8) };
    }

    /// Drain the notification (UI side).
    pub fn take_notify(&self) {
        let mut v = 0u64;
        // SAFETY: eventfd read of 8 bytes.
        unsafe { libc::read(self.notify_fd.as_raw_fd(), (&mut v as *mut u64).cast(), 8) };
    }

    /// Hand `cmd` to the thread and wait (up to `timeout`) until the snapshot shows its result:
    /// a freeze returns with exactly the numbers the thread froze.
    pub fn bench_sync(&self, cmd: BenchCmd, timeout: Duration) -> bool {
        let seq = self.control.bench_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.control.bench.lock().unwrap_or_else(|e| e.into_inner()).push((seq, cmd));
        self.wake();
        let deadline = std::time::Instant::now() + timeout;
        while self.control.bench_done.load(Ordering::Acquire) < seq {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_micros(500));
        }
        true
    }

    /// Wake the thread (control changed).
    pub fn wake(&self) {
        let one: u64 = 1;
        // SAFETY: eventfd write of 8 bytes.
        unsafe { libc::write(self.wake_fd.as_raw_fd(), (&one as *const u64).cast(), 8) };
    }
}

pub struct InputThread {
    pub shared: Arc<Shared>,
    handle: Option<JoinHandle<()>>,
}

impl InputThread {
    /// Start reading; `root` is where the evdev nodes live (`/` outside tests).
    pub fn start(root: PathBuf) -> std::io::Result<Self> {
        // Owned from the start: a failed thread spawn below closes both.
        let efd = eventfd()?;
        let nfd = eventfd()?;
        let shared = Arc::new(Shared {
            snap: Mutex::new(InputStats::default()),
            generation: AtomicU64::new(0),
            control: Control::default(),
            wake_fd: efd,
            notify_fd: nfd,
        });
        let s2 = Arc::clone(&shared);
        let handle = std::thread::Builder::new().name("probe-input".into()).spawn(move || {
            if let Err(e) = run(&s2, &root) {
                s2.lock().error = Some(e);
                s2.generation.fetch_add(1, Ordering::Release);
                s2.notify();
            }
        })?;
        Ok(Self { shared, handle: Some(handle) })
    }

    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }
}

impl Drop for InputThread {
    fn drop(&mut self) {
        self.shared.control.stop.store(true, Ordering::SeqCst);
        self.shared.wake();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        // The eventfds close with the last `Arc<Shared>`.
    }
}

/// A non-blocking, close-on-exec eventfd.
fn eventfd() -> std::io::Result<OwnedFd> {
    // SAFETY: plain eventfd creation.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a fresh fd nobody else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The kernel node of the measured pointer: its XI2 `Device Node`, or on XWayland (whose
/// pointers have none) every readable relative pointer as a candidate until one of them moves.
fn open_node(stats: &mut InputStats, root: &std::path::Path) -> (Option<EvdevNode>, Vec<EvdevNode>) {
    let Some(id) = stats.source_id else { return (None, Vec::new()) };
    let node = stats.pointers.iter().find(|p| p.id == id).and_then(|p| p.node.clone());
    stats.node = node.clone();
    let Some(node) = node else {
        stats.kernel_state = KernelState::NoNode;
        let candidates = if stats.xwayland { discover_nodes(stats, root) } else { Vec::new() };
        return (None, candidates);
    };
    (open_path(stats, root, &node), Vec::new())
}

/// Every readable relative pointer under `root/dev/input` (XWayland). `NoAccess` when there are
/// pointers but none is readable (the opt-in rule is not installed).
fn discover_nodes(stats: &mut InputStats, root: &std::path::Path) -> Vec<EvdevNode> {
    let mut found = Vec::new();
    let mut denied = false;
    for p in evdev::list_pointers(root) {
        match EvdevNode::open(&p.dev) {
            Ok(n) => found.push(n),
            Err(OpenError::NoAccess) => denied = true,
            Err(_) => {}
        }
    }
    if found.is_empty() && denied {
        stats.kernel_state = KernelState::NoAccess;
    }
    found
}

/// The first candidate that delivered motion becomes the kernel source; the others are closed.
/// Dead candidates (`POLLERR | POLLHUP` or `read` error such as `ENODEV`) are removed immediately
/// so hot-unplugging an idle mouse on XWayland never spins `ppoll` at 100% CPU.
/// Returns `(adopted_node, changed)`.
fn adopt_candidate(
    stats: &mut InputStats,
    candidates: &mut Vec<EvdevNode>,
    buf: &mut [u8],
    revents: &[libc::c_short],
) -> (Option<EvdevNode>, bool) {
    let mut winner = None;
    let mut dead: Vec<usize> = Vec::new();
    for (i, c) in candidates.iter().enumerate() {
        let rev = revents.get(i).copied().unwrap_or(0);
        if rev == 0 {
            continue;
        }
        if rev & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            dead.push(i);
            continue;
        }
        let mut parser = FrameParser::new();
        let mut packets = Vec::new();
        loop {
            match c.read_into(buf) {
                Ok(0) => break,
                Ok(len) => parser.push_bytes(&buf[..len], &mut packets),
                Err(_) => {
                    dead.push(i);
                    break;
                }
            }
        }
        if winner.is_none() && packets.iter().any(Packet::moved) {
            winner = Some(i);
        }
    }
    if let Some(i) = winner {
        let node = candidates.swap_remove(i);
        candidates.clear();
        stats.node = Some(node.path.to_string_lossy().into_owned());
        stats.kernel_state = KernelState::On;
        // The headline source changes from X delivery to kernel stamps: start the numbers over.
        stats.reset_counters();
        stats.bench.restart();
        return (Some(node), true);
    }
    if !dead.is_empty() {
        for &i in dead.iter().rev() {
            candidates.remove(i);
        }
        if candidates.is_empty() && stats.kernel_state != KernelState::On {
            stats.kernel_state = KernelState::NoNode;
        }
        return (None, true);
    }
    (None, false)
}

/// Whether `src` may auto-lock the probe: ignore XTEST whenever at least one enabled non-virtual
/// pointer exists (preserving Xvfb XTEST-only test compatibility where `Xvfb mouse` is also listed).
pub(crate) fn should_autolock(pointers: &[XiPointer], src: u16) -> bool {
    let is_virtual = |name: &str| name.contains("XTEST") || name.starts_with("Xvfb ");
    let has_physical = pointers.iter().any(|p| p.enabled && !is_virtual(&p.name));
    if !has_physical {
        return true;
    }
    pointers.iter().find(|p| p.id == src).is_some_and(|p| !p.name.contains("XTEST"))
}

fn open_path(stats: &mut InputStats, root: &std::path::Path, node: &str) -> Option<EvdevNode> {
    let path = root.join(node.trim_start_matches('/'));
    match EvdevNode::open(&path) {
        Ok(n) => {
            stats.kernel_state = KernelState::On;
            Some(n)
        }
        Err(OpenError::NoAccess) => {
            stats.kernel_state = KernelState::NoAccess;
            None
        }
        Err(OpenError::NotPointer) => {
            stats.kernel_state = KernelState::NoNode;
            None
        }
        Err(OpenError::Other(e)) => {
            stats.kernel_state = KernelState::Error(e);
            None
        }
    }
}

/// Whether `id` is still listed as an enabled XI2 pointer.
fn source_present(pointers: &[XiPointer], id: u16) -> bool {
    pointers.iter().any(|p| p.id == id && p.enabled)
}

/// Drop an unplugged pointer (`ENODEV` or `XI_HierarchyChanged`) so auto-follow re-attaches to
/// the next pointer that moves instead of sticking on `No such device`.
fn detach_unplugged_source(
    st: &mut InputStats,
    follow: &mut Option<u16>,
    node: &mut Option<EvdevNode>,
    candidates: &mut Vec<EvdevNode>,
    parser: &mut FrameParser,
) {
    *node = None;
    candidates.clear();
    *parser = FrameParser::new();
    if follow.is_some() && *follow == st.source_id {
        *follow = None;
    }
    st.source_id = None;
    st.node = None;
    st.kernel_state = KernelState::NoNode;
    st.reset_counters();
    st.bench.restart();
}

fn run(shared: &Shared, root: &std::path::Path) -> Result<(), String> {
    let (conn, screen) = RustConnection::connect(None).map_err(|e| format!("X11 connection failed: {e}"))?;
    let xroot = conn.setup().roots[screen].root;
    xi2::select_raw(&conn, xroot)?;
    let mut st = InputStats { pointers: xi2::list_pointers(&conn), ..InputStats::default() };
    st.xwayland = crate::display_stack::detect(&conn, screen) == crate::display_stack::DisplayStack::XWayland;
    let x_fd = conn.stream().as_raw_fd();
    let mut node: Option<EvdevNode> = None;
    // XWayland: readable pointers waiting for the first one that moves.
    let mut candidates: Vec<EvdevNode> = Vec::new();
    let mut parser = FrameParser::new();
    let mut buf = vec![0u8; evdev::EVENT_SIZE * 256];
    let mut packets: Vec<Packet> = Vec::with_capacity(256);
    let mut motions: Vec<(f64, f64)> = Vec::with_capacity(256);
    let mut vals: Vec<f64> = Vec::with_capacity(8);
    let mut follow: Option<u16> = None;
    // Keyboards: every readable node, until one of them types (then only that one).
    let mut kbds = Keyboards::default();
    kbds.reconcile(root, &mut st, true);
    let mut kitems: Vec<KeyItem> = Vec::with_capacity(64);
    let mut armed = false;
    let mut dirty = true;
    let mut published = 0u64;
    // Publish now, not at the next 100 ms (a run locked, a command was applied).
    let mut force = false;
    let mut done_seq = 0u64;
    let publish = |st: &InputStats, done_seq: u64| {
        *shared.lock() = st.clone();
        shared.control.bench_done.store(done_seq, Ordering::Release);
        shared.generation.fetch_add(1, Ordering::Release);
        shared.notify();
    };
    loop {
        if shared.control.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let now = mono_ns();
        // The countdown and the 30 s cap end on the clock alone; a running benchmark repaints its
        // progress at the snapshot rate (and only then: idle, the thread sleeps without timeout).
        if st.bench_tick(now) != Effect::None {
            force = true;
        }
        if st.bench.running() {
            dirty = true;
        }
        if (dirty || force) && (force || now.saturating_sub(published) >= PUBLISH_NS) {
            publish(&st, done_seq);
            published = now;
            dirty = false;
            force = false;
        }
        let mut timeout = dirty.then(|| PUBLISH_NS.saturating_sub(now.saturating_sub(published)));
        if let Some(d) = st.bench.next_deadline_ns(now) {
            timeout = Some(timeout.unwrap_or(u64::MAX).min(d.saturating_sub(now)));
        }
        let timeout = timeout.map(Duration::from_nanos);
        let mut fds = vec![
            libc::pollfd { fd: shared.wake_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: x_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: node.as_ref().map_or(-1, EvdevNode::raw_fd), events: libc::POLLIN, revents: 0 },
        ];
        fds.extend(candidates.iter().map(|c| libc::pollfd { fd: c.raw_fd(), events: libc::POLLIN, revents: 0 }));
        let kb0 = fds.len();
        let kbd_gen_polled = kbds.generation;
        fds.extend(kbds.nodes.iter().map(|(k, _)| libc::pollfd { fd: k.raw_fd(), events: libc::POLLIN, revents: 0 }));
        // Pending X events must not wait for the socket.
        let queued = conn.poll_for_event().map_err(|e| format!("X11 connection lost: {e}"))?;
        if queued.is_none() {
            ppoll_ns(&mut fds, timeout).map_err(|e| e.to_string())?;
        }
        let t_recv = mono_ns();
        if fds[0].revents != 0 {
            let mut v = 0u64;
            // SAFETY: eventfd read of 8 bytes.
            unsafe { libc::read(shared.wake_fd.as_raw_fd(), (&mut v as *mut u64).cast(), 8) };
        }
        if shared.control.reset.swap(false, Ordering::SeqCst) {
            // `Reset`: new numbers, back to live (a validation of the old ones is void).
            st.reset_counters();
            st.bench.restart();
            parser = FrameParser::new();
            // Refresh pointer list and recover from an unplugged / errored device.
            st.pointers = xi2::list_pointers(&conn);
            if st.source_id.is_some_and(|id| !source_present(&st.pointers, id)) {
                detach_unplugged_source(&mut st, &mut follow, &mut node, &mut candidates, &mut parser);
            } else if st.source_id.is_some() && node.is_none() {
                (node, candidates) = open_node(&mut st, root);
            }
            // A keyboard plugged in since: look again, and start the key numbers over.
            kbds.reconcile(root, &mut st, true);
            force = true;
            dirty = true;
        }
        let now_armed = shared.control.kbd_armed.load(Ordering::SeqCst);
        if now_armed != armed {
            armed = now_armed;
            st.kbd_armed = armed;
            // Nothing is measured across the time the window had no focus.
            st.keys.discontinuity();
            dirty = true;
        }
        // Kernel key stamps. A read only happens on readiness, and only for the list that was
        // polled: a replaced list (even one of the same length) waits for the next poll.
        let mut gone: Vec<usize> = Vec::new();
        if kbds.generation == kbd_gen_polled {
            let active = &mut kbds.active;
            for (i, (node, kp)) in kbds.nodes.iter_mut().enumerate() {
                if fds[kb0 + i].revents == 0 {
                    continue;
                }
                loop {
                    match node.read_into(&mut buf) {
                        Ok(0) => break,
                        Ok(len) => {
                            kitems.clear();
                            kp.push_bytes(&buf[..len], &mut kitems);
                            // Unarmed, or another keyboard is the source: drained, never measured.
                            let typed = kitems.iter().any(|k| matches!(k, KeyItem::Key { .. }));
                            if armed && typed && active.is_none() {
                                *active = Some(i);
                                st.kbd_node = node.path.file_name().map(|n| n.to_string_lossy().into_owned());
                            }
                            if armed && *active == Some(i) {
                                feed_keys(&mut st.keys, &kitems, Some(t_recv));
                                dirty = true;
                            }
                        }
                        Err(_) => {
                            gone.push(i);
                            break;
                        }
                    }
                }
            }
        }
        if !gone.is_empty() {
            // An unplugged keyboard: close its dead fds. The measured one gone means new numbers
            // (another keyboard, maybe another clock); `reconcile` sees that it vanished.
            for &i in gone.iter().rev() {
                kbds.nodes.remove(i);
            }
            if kbds.active.is_some_and(|a| gone.contains(&a)) {
                let src = st.kbd;
                kbds.restart(&mut st, src);
            } else if let Some(a) = kbds.active {
                kbds.active = Some(a - gone.iter().filter(|&&g| g < a).count());
            }
            kbds.generation += 1;
            kbds.reconcile(root, &mut st, false);
            force = true;
            dirty = true;
        }
        let cmds = std::mem::take(&mut *shared.control.bench.lock().unwrap_or_else(|e| e.into_inner()));
        if !cmds.is_empty() {
            let was_frozen_before_cmd = st.bench.frozen();
            for (seq, cmd) in cmds {
                st.bench_command(cmd, t_recv);
                done_seq = done_seq.max(seq);
            }
            // Leaving a locked run (Live / Start): if the mouse was swapped while frozen, refresh
            // the device list and drop the dead source so the new mouse attaches right away.
            if was_frozen_before_cmd && !st.bench.frozen() {
                st.pointers = xi2::list_pointers(&conn);
                if st.source_id.is_some_and(|id| !source_present(&st.pointers, id)) {
                    node = None;
                    candidates.clear();
                    parser = FrameParser::new();
                    if follow.is_some() && follow == st.source_id {
                        follow = None;
                    }
                    st.source_id = None;
                    st.node = None;
                    st.kernel_state = KernelState::NoNode;
                } else if st.source_id.is_some() && node.is_none() {
                    (node, candidates) = open_node(&mut st, root);
                }
            }
            // The caller waits for exactly this snapshot.
            publish(&st, done_seq);
            published = t_recv;
            dirty = false;
        }
        let was_frozen = st.bench.frozen();
        if let Some(choice) = shared.control.choose.lock().unwrap_or_else(|e| e.into_inner()).take() {
            follow = choice;
            st.pointers = xi2::list_pointers(&conn);
            st.source_id = choice;
            st.reset_counters();
            // Another mouse: a run of the old one means nothing any more.
            st.bench.restart();
            (node, candidates) = open_node(&mut st, root);
            parser = FrameParser::new();
            dirty = true;
        }
        // 0. XWayland: the first candidate that moves is the measured mouse; drop dead fds on unplug.
        if !candidates.is_empty() {
            let revents: Vec<libc::c_short> = fds[3..kb0.min(fds.len())].iter().map(|f| f.revents).collect();
            if revents.len() == candidates.len() && revents.iter().any(|&r| r != 0) {
                let (adopted, changed) = adopt_candidate(&mut st, &mut candidates, &mut buf, &revents);
                if let Some(n) = adopted {
                    node = Some(n);
                    parser = FrameParser::new();
                    force = true;
                }
                dirty |= changed;
            }
        }
        // 1. Kernel packets first.
        if let Some(n) = &node {
            let overflow_before = parser.overflow;
            loop {
                match n.read_into(&mut buf) {
                    Ok(0) => break,
                    Ok(len) => {
                        packets.clear();
                        parser.push_bytes(&buf[..len], &mut packets);
                        // Packets behind a SYN_DROPPED carry `resync`; `on_kernel` resets the
                        // matcher before counting them.
                        for p in &packets {
                            dirty |= st.on_kernel_gated(p);
                        }
                        if parser.resync_pending() && st.bench.records() {
                            // A drop with no packet behind it yet: X events read below must not
                            // pair with packets from before the hole either.
                            st.kernel_discontinuity();
                            dirty = true;
                        }
                    }
                    Err(e) => {
                        if e.raw_os_error() == Some(libc::ENODEV) {
                            // Unplugged mouse/dongle: close the dead fd cleanly. Keep a locked
                            // proof card untouched; otherwise detach so the replacement mouse
                            // re-locks automatically on first movement.
                            if st.bench.frozen() {
                                node = None;
                            } else {
                                st.pointers = xi2::list_pointers(&conn);
                                detach_unplugged_source(&mut st, &mut follow, &mut node, &mut candidates, &mut parser);
                            }
                            force = true;
                        } else {
                            st.kernel_state = KernelState::Error(e.to_string());
                            node = None;
                        }
                        dirty = true;
                        break;
                    }
                }
            }
            // Overflows count like reports: not in the countdown, not into a locked run.
            if st.bench.records() {
                st.overflow += parser.overflow.saturating_sub(overflow_before);
            }
        }
        // 2. Then the X queue.
        motions.clear();
        let mut next = queued;
        loop {
            let ev = match next.take() {
                Some(ev) => ev,
                None => match conn.poll_for_event().map_err(|e| format!("X11 connection lost: {e}"))? {
                    Some(ev) => ev,
                    None => break,
                },
            };
            let Some(raw) = xi2::decode(&ev, &mut vals) else { continue };
            let src = match raw {
                Raw::Motion { source, .. } | Raw::Button { source } => source,
                Raw::Hierarchy => {
                    // Pointer/keyboard plugged or unplugged: refresh device list immediately and
                    // release any vanished source so hot-swapping wireless <-> wired just works.
                    // A locked mouse run keeps its pointer state untouched.
                    if !st.bench.frozen() {
                        st.pointers = xi2::list_pointers(&conn);
                        if st.source_id.is_some_and(|id| !source_present(&st.pointers, id)) {
                            detach_unplugged_source(&mut st, &mut follow, &mut node, &mut candidates, &mut parser);
                        }
                    }
                    // The keyboard is no part of the mouse run: it follows the hierarchy always.
                    kbds.reconcile(root, &mut st, false);
                    kbds.x_hierarchy(&mut st, &xi2::list_keyboards(&conn));
                    force = true;
                    dirty = true;
                    continue;
                }
                Raw::Key { source, keycode, down } => {
                    // The X server's keys only without a kernel keyboard, only while armed, and
                    // only from the first keyboard that types.
                    if armed && kbds.nodes.is_empty() && kbds.x_active.is_none_or(|a| a == source) {
                        kbds.x_active = Some(source);
                        let code = u16::try_from(keycode.saturating_sub(8)).unwrap_or(u16::MAX);
                        st.keys.on_key(KeyEvent { t_ns: t_recv, code, class: KeyClass::of_linux(code), down, recv_ns: None });
                        dirty = true;
                    }
                    continue;
                }
            };
            if follow.is_none() && st.source_id.is_none() && matches!(raw, Raw::Motion { .. }) {
                // B16: Auto-lock only on Raw::Motion, skipping XTEST when physical pointers exist.
                let pointers = xi2::list_pointers(&conn);
                if should_autolock(&pointers, src) {
                    st.pointers = pointers;
                    st.source_id = Some(src);
                    (node, candidates) = open_node(&mut st, root);
                    force = true;
                    dirty = true;
                }
            }
            if st.source_id != Some(src) {
                continue;
            }
            if let Raw::Motion { dx, dy, .. } = raw {
                motions.push((dx, dy));
            }
        }
        if !motions.is_empty() {
            dirty |= st.on_xi2_batch_gated(t_recv, &motions);
        }
        // A run that just locked shows at once.
        force |= st.bench.frozen() && !was_frozen;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evdev::{InputEvent, EV_REL, EV_SYN, REL_X, REL_Y, SYN_REPORT};

    /// A synthetic 8 kHz circle: `secs` seconds, reports cut out at `cut`.
    fn circle(secs: u64, cut: &dyn Fn(u64) -> bool) -> Vec<u8> {
        let mut out = Vec::new();
        let n = secs * 8000;
        for i in 0..n {
            if cut(i) {
                continue;
            }
            let t = 1_000_000_000 + i * 125_000;
            let a = i as f64 / 400.0;
            let dx = (a.cos() * 6.0).round() as i32;
            let dy = (a.sin() * 6.0).round() as i32;
            let (dx, dy) = if dx == 0 && dy == 0 { (1, 0) } else { (dx, dy) };
            for e in [
                InputEvent { t_ns: t, kind: EV_REL, code: REL_X, value: dx },
                InputEvent { t_ns: t, kind: EV_REL, code: REL_Y, value: dy },
                InputEvent { t_ns: t, kind: EV_SYN, code: SYN_REPORT, value: 0 },
            ] {
                out.extend_from_slice(&e.encode());
            }
        }
        out
    }

    #[test]
    fn keyboards_reconcile_resets_on_clock_or_device_change() {
        // No keyboard node under an empty root: X delivery. A kernel clock left over from a
        // keyboard that vanished is reset, never mixed with delivery stamps.
        let root = std::env::temp_dir().join(format!("nfua-kbd-root-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut st = InputStats { keys: KeyStats::new(KeyClock::Kernel), kbd: KbdSource::Kernel(1), kbd_node: Some("event3".into()), ..InputStats::default() };
        st.keys.on_key(KeyEvent { t_ns: 1_000_000_000, code: 30, class: KeyClass::Key, down: true, recv_ns: None });
        let mut k = Keyboards::default();
        assert!(!k.reconcile(&root, &mut st, false), "nothing was open, nothing changed");
        assert_eq!(st.kbd, KbdSource::NoNode);
        assert_eq!((st.keys.clock, st.keys.events, st.kbd_node.as_deref()), (KeyClock::Delivery, 0, None));
        // Same clock and no lost device: the numbers stay.
        st.keys.on_key(KeyEvent { t_ns: 2_000_000_000, code: 30, class: KeyClass::Key, down: true, recv_ns: None });
        k.x_active = Some(11);
        k.reconcile(&root, &mut st, false);
        assert_eq!(st.keys.events, 1);
        // The X keyboard being measured left the hierarchy: new numbers, next source.
        k.x_hierarchy(&mut st, &[11, 12]);
        assert_eq!((st.keys.events, k.x_active), (1, Some(11)));
        k.x_hierarchy(&mut st, &[12]);
        assert_eq!((st.keys.events, k.x_active), (0, None));
        // `Reset` always starts over.
        st.keys.on_key(KeyEvent { t_ns: 3_000_000_000, code: 30, class: KeyClass::Key, down: true, recv_ns: None });
        k.reconcile(&root, &mut st, true);
        assert_eq!(st.keys.events, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn replay_of_a_clean_8k_circle_is_exact() {
        let s = replay(&circle(3, &|_| false));
        assert_eq!(s.kernel.packets, 24_000);
        assert_eq!(s.kernel.poll.tier(), Some(8000));
        assert_eq!(s.kernel.missing.missing, 0);
        assert_eq!(s.kernel.intervals.percentile(0.5), Some(125));
        assert_eq!(s.kernel.intervals.percentile(0.999), Some(125));
        assert_eq!(s.kernel.stability(), Some(1.0));
        assert_eq!(s.source(), Source::Kernel);
        let j = s.to_json(4_000_000_000);
        assert_eq!(j["kernel"]["tier"], 8000);
        assert_eq!(j["kernel"]["missing"], 0);
    }

    #[test]
    fn replay_with_reports_cut_out_counts_them_exactly() {
        // Every 1000th report missing, never two in a row, never the first 2000.
        let s = replay(&circle(3, &|i| i >= 2000 && i % 1000 == 0));
        assert_eq!(s.kernel.missing.missing, 22);
        assert_eq!(s.kernel.poll.tier(), Some(8000));
    }

    const T0: u64 = 10_000_000_000;

    fn kpacket(t_ns: u64, i: u64) -> Packet {
        Packet { t_ns, dx: if i.is_multiple_of(2) { 3 } else { -3 }, dy: 2, ..Packet::default() }
    }

    #[test]
    fn a_kernel_benchmark_locks_at_20_s_and_never_measures_the_tail() {
        use nfua_probe_core::bench::{BenchCmd, BenchState};
        let mut s = InputStats { kernel_state: KernelState::On, ..InputStats::default() };
        // Live: 1 s of a 4 kHz stream, then the run starts and clears it.
        for i in 0..4000 {
            assert!(s.on_kernel_gated(&kpacket(T0 - 1_000_000_000 + i * 250_000, i)));
        }
        assert_eq!(s.kernel.packets, 4000);
        assert_eq!(s.bench_command(BenchCmd::Start, T0), Effect::Reset);
        assert_eq!(s.kernel.packets, 0);
        // 8 kHz from the countdown to 30 s: 3 s ignored, 20 s measured, the rest ignored.
        let mut measured = 0u64;
        for i in 0..(33 * 8000u64) {
            let t = T0 + i * 125_000;
            if s.on_kernel_gated(&kpacket(t, i)) {
                measured += 1;
            }
            // X events of the same reports follow the kernel's lead.
            s.on_xi2_batch_gated(t + 400_000, &[(3.0, 2.0)]);
        }
        assert_eq!(measured, 160_000, "exactly 20 s of 8 kHz");
        assert_eq!(s.kernel.packets, 160_000);
        assert!(s.xi2.packets <= 160_000);
        assert!(s.bench.complete());
        // Locked by the first event at or after 20 s (here an X event 25 µs past it).
        assert!(matches!(s.bench.state(0), BenchState::Locked { run: true, elapsed_s } if (20.0..20.001).contains(&elapsed_s)));
        assert_eq!(s.kernel.missing.missing, 0, "taking the hand off adds nothing");
        assert_eq!(s.kernel.sustained_hz(), 8000.0);
        // A locked run stays exactly as it was, whatever the mouse does.
        let before = s.to_json(T0 + 40_000_000_000);
        for i in 0..1000 {
            s.on_kernel_gated(&kpacket(T0 + 40_000_000_000 + i * 9_000_000, i));
            s.on_xi2_batch_gated(T0 + 40_000_000_000 + i * 9_000_000, &[(0.0, 1.0)]);
        }
        assert_eq!(s.to_json(T0 + 40_000_000_000), before);
        assert_eq!(before["bench"]["state"], "locked");
        assert_eq!(before["bench"]["packets"], 160_000);
        assert_eq!(before["kernel"]["sustained_hz"], 8000.0);
        // Space: back to live, measuring again.
        s.bench_command(BenchCmd::Toggle, T0 + 41_000_000_000);
        assert!(s.on_kernel_gated(&kpacket(T0 + 41_000_000_000, 0)));
    }

    #[test]
    fn a_delivery_benchmark_ends_at_its_20_000th_report_inside_a_batch() {
        use nfua_probe_core::bench::{BenchCmd, COUNTDOWN_NS, TARGET_NS};
        let mut s = InputStats::default();
        s.bench_command(BenchCmd::Start, T0);
        let start = T0 + COUNTDOWN_NS;
        // Countdown: nothing.
        assert!(!s.on_xi2_batch_gated(T0 + 1_000_000_000, &[(4.0, 3.0); 4]));
        assert_eq!(s.xi2.packets, 0);
        // 1 kHz in batches of 4 every 4 ms with a hand reversal (an empty 4 ms) every 80 ms.
        let mut t = start;
        while t < start + TARGET_NS {
            if !(t - start).is_multiple_of(80_000_000) {
                s.on_xi2_batch_gated(t, &[(4.0, 3.0); 4]);
            }
            t += 4_000_000;
        }
        assert_eq!(s.xi2.packets, 19_000, "20 s with reversals: short");
        assert!(s.bench.running());
        // Past 20 s it records on, report by report, to exactly 20 000.
        while !s.bench.frozen() {
            s.on_xi2_batch_gated(t, &[(4.0, 3.0); 4]);
            t += 4_000_000;
        }
        assert_eq!(s.xi2.packets, 20_000);
        assert!(s.bench.complete());
        assert_eq!(s.wakeups, 5000);
        assert_eq!(bench_json(&s.bench, t, s.xi2.packets)["state"], "locked");
        // Delivered in fours is not lost: only the 249 empty 4 ms stretches in the middle of
        // the steady swipe read as four missing reports each (the first one is the start).
        assert_eq!(s.xi2.missing.missing, 249 * 4, "every complete batch of four counts nothing");
        // No batch-mate became a 0 µs interval.
        assert_eq!(s.xi2.intervals.min(), Some(4000), "the real 4 ms delivery gap, never 0 µs");
        assert!(s.xi2.intervals.count() < s.wakeups, "one interval per wakeup");
        assert_eq!(s.xi2.poll.tier(), Some(1000));
        // It needed 21 s for 20 000 reports: that is the run's length, and what is submitted.
        assert_eq!(s.bench.run_elapsed_s().map(|v| (v * 10.0).round() / 10.0), Some(21.0));
    }

    #[test]
    fn a_lone_delivery_after_four_slots_is_three_missing() {
        let mut s = InputStats::default();
        let mut t = T0;
        for _ in 0..500 {
            t += 4_000_000;
            s.on_xi2_batch(t, &[(4.0, 3.0); 4]);
        }
        assert_eq!(s.xi2.missing.missing, 0);
        t += 4_000_000;
        s.on_xi2_batch(t, &[(16.0, 12.0)]);
        assert_eq!(s.xi2.missing.missing, 3);
        let n = crate::card::input_numbers(&s);
        assert_eq!(n.missing, 3);
        assert!((n.miss_rate - 3.0 / (2_001.0 + 3.0)).abs() < 1e-12, "missing / (packets + missing)");
    }

    #[test]
    fn xwayland_looks_for_readable_pointers_and_says_when_none_is() {
        let root = std::env::temp_dir().join(format!("nfua-probe-xw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dev = root.join("sys/class/input/event5/device");
        std::fs::create_dir_all(dev.join("capabilities")).unwrap();
        std::fs::write(dev.join("capabilities/rel"), "3\n").unwrap();
        std::fs::write(dev.join("name"), "Pulsar X2\n").unwrap();
        std::fs::create_dir_all(root.join("dev/input")).unwrap();
        let node = root.join("dev/input/event5");
        std::fs::write(&node, b"").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut st = InputStats {
            xwayland: true,
            source_id: Some(11),
            pointers: vec![XiPointer { id: 11, name: "xwayland-relative-pointer:11".into(), node: None, enabled: true }],
            ..InputStats::default()
        };
        // Unreadable (no rule): said so, not "virtual or remote".
        let (n, c) = open_node(&mut st, &root);
        assert!(n.is_none() && c.is_empty());
        // SAFETY: plain geteuid.
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(st.kernel_state, KernelState::NoAccess);
        }
        // Readable but not an event device: no candidate, no node.
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o644)).unwrap();
        st.kernel_state = KernelState::NoNode;
        let (n, c) = open_node(&mut st, &root);
        assert!(n.is_none() && c.is_empty());
        assert_eq!(st.kernel_state, KernelState::NoNode);
        // On native X11 a pointer without a node is XTEST / virtual: nothing is scanned.
        st.xwayland = false;
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (n, c) = open_node(&mut st, &root);
        assert!(n.is_none() && c.is_empty());
        assert_eq!(st.kernel_state, KernelState::NoNode);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn delivery_batches_build_the_burst_histogram() {
        let mut s = InputStats::default();
        s.on_xi2_batch(1_000_000, &[(1.0, 0.0), (2.0, 0.0), (3.0, 0.0)]);
        s.on_xi2_batch(2_000_000, &[(1.0, 1.0)]);
        s.on_xi2_batch(3_000_000, &[]);
        assert_eq!(s.wakeups, 2);
        assert_eq!(s.bursts[3], 1);
        assert_eq!(s.bursts[1], 1);
        assert_eq!(s.events_per_wakeup(), Some(2.0));
        assert_eq!(s.source(), Source::Delivery);
        assert_eq!(s.xi2.packets, 4);
        assert_eq!(s.matcher.matched, 0, "no kernel stamps, no pairing");
        s.reset_counters();
        assert_eq!(s.xi2.packets, 0);
    }

    #[test]
    fn kernel_and_delivery_pair_into_latency() {
        let mut s = InputStats { kernel_state: KernelState::On, ..InputStats::default() };
        s.on_kernel(&Packet { t_ns: 10_000_000, dx: 3, dy: 1, ..Packet::default() });
        s.on_kernel(&Packet { t_ns: 10_125_000, dx: 4, dy: 1, ..Packet::default() });
        s.on_xi2_batch(10_900_000, &[(3.0, 1.0), (4.0, 1.0)]);
        assert_eq!(s.matcher.matched, 2);
        assert_eq!(s.matcher.latency.percentile(0.5), Some(775));
        assert_eq!(s.matcher.latency.percentile(1.0), Some(900));
    }

    #[test]
    fn syn_dropped_resets_the_matcher_before_later_packets() {
        let ev = |t: u64, kind: u16, code: u16, value: i32| InputEvent { t_ns: t, kind, code, value }.encode();
        let mut bytes = Vec::new();
        let mut t = 1_000_000_000u64;
        // A clean 8 kHz stretch with sustained motion…
        for _ in 0..800 {
            bytes.extend_from_slice(&ev(t, EV_REL, REL_X, 3));
            bytes.extend_from_slice(&ev(t, EV_REL, REL_Y, 1));
            bytes.extend_from_slice(&ev(t, EV_SYN, SYN_REPORT, 0));
            t += 125_000;
        }
        // …then the reader falls behind: 40 reports vanish, the kernel says so.
        t += 40 * 125_000;
        bytes.extend_from_slice(&ev(t, EV_SYN, crate::evdev::SYN_DROPPED, 0));
        bytes.extend_from_slice(&ev(t, EV_SYN, SYN_REPORT, 0));
        for _ in 0..800 {
            t += 125_000;
            bytes.extend_from_slice(&ev(t, EV_REL, REL_X, 3));
            bytes.extend_from_slice(&ev(t, EV_REL, REL_Y, 1));
            bytes.extend_from_slice(&ev(t, EV_SYN, SYN_REPORT, 0));
        }
        let s = replay(&bytes);
        assert_eq!(s.overflow, 1);
        assert_eq!(s.kernel.missing.missing, 0, "a reader overflow is not a missing report");
        assert_eq!(s.kernel.intervals.percentile(1.0), Some(125), "no interval spans the hole");

        // Live: packets in the matcher before the drop are gone before the first one behind it.
        let mut live = InputStats { kernel_state: KernelState::On, ..InputStats::default() };
        live.on_kernel(&Packet { t_ns: 10_000_000, dx: 3, dy: 1, ..Packet::default() });
        live.on_kernel(&Packet { t_ns: 30_000_000, dx: 3, dy: 1, resync: true, ..Packet::default() });
        assert_eq!(live.matcher.pending(), 0, "nothing from either side of the hole waits for a partner");
        live.on_xi2_batch(30_500_000, &[(3.0, 1.0), (3.0, 1.0)]);
        assert_eq!(live.matcher.matched, 0, "stale X events never pair across the hole");
    }

    #[test]
    fn unplug_detaches_vanished_source_so_replacement_mouse_reattaches() {
        let mut st = InputStats {
            source_id: Some(9),
            node: Some("/dev/input/event3".into()),
            kernel_state: KernelState::On,
            pointers: vec![XiPointer { id: 9, name: "HS Dongle".into(), node: Some("/dev/input/event3".into()), enabled: true }],
            ..InputStats::default()
        };
        st.on_kernel(&Packet { t_ns: 1_000_000, dx: 2, dy: 0, ..Packet::default() });
        assert_eq!(st.kernel.packets, 1);

        let new_pointers = vec![XiPointer { id: 12, name: "OP1w 4k v2".into(), node: Some("/dev/input/event3".into()), enabled: true }];
        assert!(!source_present(&new_pointers, 9));
        assert!(source_present(&new_pointers, 12));

        let mut follow = Some(9);
        let mut node = None;
        let mut candidates = Vec::new();
        let mut parser = FrameParser::new();
        st.pointers = new_pointers;
        detach_unplugged_source(&mut st, &mut follow, &mut node, &mut candidates, &mut parser);

        assert_eq!(st.source_id, None, "auto-follow unlocked for the replacement mouse");
        assert_eq!(follow, None, "manual pin on vanished mouse cleared");
        assert_eq!(st.node, None);
        assert_eq!(st.kernel_state, KernelState::NoNode);
        assert_eq!(st.kernel.packets, 0, "old mouse counts cleared");
    }

    #[test]
    fn autolock_skips_xtest_when_physical_pointer_exists_and_frozen_returns_false() {
        // B16: skip XTEST when physical pointers exist, allow XTEST on Xvfb (XTEST + Xvfb mouse only).
        let xtest_only = vec![
            XiPointer { id: 4, name: "Virtual core XTEST pointer".into(), node: None, enabled: true },
            XiPointer { id: 6, name: "Xvfb mouse".into(), node: None, enabled: true },
        ];
        assert!(should_autolock(&xtest_only, 4));
        let with_mouse = vec![
            XiPointer { id: 4, name: "Virtual core XTEST pointer".into(), node: None, enabled: true },
            XiPointer { id: 9, name: "Pulsar X2".into(), node: Some("/dev/input/event3".into()), enabled: true },
        ];
        assert!(!should_autolock(&with_mouse, 4));
        assert!(should_autolock(&with_mouse, 9));

        // B13: frozen benchmark returns false from gated handlers so dirty stays false.
        let mut s = InputStats { kernel_state: KernelState::On, ..InputStats::default() };
        s.bench_command(BenchCmd::Freeze, T0);
        assert!(s.bench.frozen());
        assert!(!s.on_kernel_gated(&kpacket(T0 + 1_000_000, 1)));
        assert!(!s.on_xi2_batch_gated(T0 + 1_000_000, &[(3.0, 2.0)]));

        // B11: 10000 Hz tier detected cleanly by PollingTracker in SourceStats.
        let mut s10k = InputStats { kernel_state: KernelState::On, ..InputStats::default() };
        for i in 0..5000u64 {
            s10k.on_kernel(&kpacket(T0 + i * 100_000, i));
        }
        assert_eq!(s10k.kernel.poll.tier(), Some(10000));
    }

    #[test]
    fn adopt_candidate_prunes_dead_pollhup_fds() {
        // B08: POLLERR/POLLHUP candidate must be removed instead of spinning forever.
        let mut fds = [-1i32; 2];
        // SAFETY: valid 2-element fd array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // Close write end so read end is hung up, wrap read end in EvdevNode via temp test helper.
        // SAFETY: valid fds from pipe().
        unsafe { libc::close(fds[1]) };
        let node = EvdevNode::from_raw_for_test(fds[0], PathBuf::from("/dev/input/event99"));
        let mut candidates = vec![node];
        let mut st = InputStats { xwayland: true, kernel_state: KernelState::NoAccess, ..InputStats::default() };
        let mut buf = [0u8; 64];
        let (adopted, changed) = adopt_candidate(&mut st, &mut candidates, &mut buf, &[libc::POLLHUP]);
        assert!(adopted.is_none());
        assert!(changed);
        assert!(candidates.is_empty(), "dead candidate removed");
        assert_eq!(st.kernel_state, KernelState::NoNode);
    }
}
