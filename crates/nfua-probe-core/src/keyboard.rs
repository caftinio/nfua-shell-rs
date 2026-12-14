//! Keyboard polling, Rapid Trigger taps and switch chatter, from key event stamps.
//!
//! Every number comes from the stamps a platform hands in ([`KeyEvent`]): the kernel's evdev
//! µs stamps on Linux, the X server's delivery as a fallback, the raw input QPC time on Windows.
//!
//! * **Report intervals**: key events of one USB report share one stamp, so the interval is taken
//!   between distinct stamps only. Gaps of [`KEY_PAUSE_NS`] and more are pauses, not polling.
//! * **Min event delta** is the shortest interval. On kernel stamps the rate is **at least**
//!   `1 / min delta`; rolling two keys (or mashing) brings it down to one poll period. On a
//!   receipt clock (X delivery, Windows raw input) queued dispatch can squeeze two reports
//!   together, so no USB rate is derived at all: only the **delivery cadence** (`1 / median
//!   interval`) is shown, and events sharing one receipt stamp are **ambiguous** (one report or
//!   one batch: the stamp cannot tell).
//! * **Timestamp regression**: a stamp older than the previous one (clock change, a reader
//!   handing in a stale event) breaks the pairing; nothing is measured across it.
//! * **Poll tier** (kernel stamps only): a USB keyboard reports on its poll grid, so every
//!   interval is a whole number of periods. The tier is the slowest standard rate whose grid holds
//!   at least 90 % of [`TIER_MIN_INTERVALS`] or more intervals. A faster keyboard puts only about a
//!   quarter of its intervals on a slower grid by chance, so the tier is never guessed from the
//!   minimum alone.
//! * **Tap**: press → release of one key. A re-press of the same key within [`CHATTER_NS`] of its
//!   release is **chatter** (switch bounce), one incident per bounce. A tap shorter than
//!   [`CHATTER_NS`] without such a re-press is still a measurement (Rapid Trigger switches do
//!   tap that fast) but is labelled **suspected chatter**: its duration alone cannot tell a fast
//!   finger from a bounce. A re-press that confirms the bounce takes the short tap back out of
//!   the tap numbers.
//! * **Delivery**: application receipt − kernel stamp, both on `CLOCK_MONOTONIC`.
//!
//! Privacy: key codes live only in the per-key press table (to pair a release with its press)
//! and are never exported, logged or shown. The event log and the JSON carry a coarse
//! [`KeyClass`] and timings only.

use std::collections::{BTreeMap, VecDeque};

use crate::hist::FixedHist;

/// Standard USB keyboard poll rates (Hz).
pub const KEY_TIERS: [u32; 7] = [125, 250, 500, 1000, 2000, 4000, 8000];
/// Same-key bounce window.
pub const CHATTER_NS: u64 = 5_000_000;
/// Intervals at or above this are pauses between bursts, not polling evidence.
pub const KEY_PAUSE_NS: u64 = 250_000_000;
/// Intervals needed before a poll tier is named.
pub const TIER_MIN_INTERVALS: u64 = 20;
/// Share of intervals that must sit on a tier's grid.
pub const TIER_ON_GRID: f64 = 0.9;
/// Entries of the recent event log.
pub const LOG_LEN: usize = 12;
/// Intervals kept for the rolling histogram.
pub const ROLLING_LEN: usize = 256;
/// Key codes tracked for taps and chatter (Linux `KEY_MAX` is 0x2ff).
pub const KEY_CODES: usize = 0x300;
/// Range of the rolling histogram's logarithmic x axis: 62.5 µs … 128 ms (11 octaves).
pub const ROLLING_LO_NS: f64 = 62_500.0;
pub const ROLLING_OCTAVES: f64 = 11.0;

/// What a key is, and all the log ever says about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyClass {
    /// Letters, digits, symbols, space, enter: everything that types.
    Key,
    Modifier,
    Function,
    Navigation,
}

impl KeyClass {
    pub fn label(self) -> &'static str {
        match self {
            KeyClass::Key => "KEY",
            KeyClass::Modifier => "MOD",
            KeyClass::Function => "FN",
            KeyClass::Navigation => "NAV",
        }
    }

    /// The class of a Linux `KEY_*` code.
    pub fn of_linux(code: u16) -> Self {
        match code {
            29 | 42 | 54 | 56 | 58 | 97 | 100 | 125..=127 => KeyClass::Modifier,
            59..=68 | 87 | 88 | 183..=194 => KeyClass::Function,
            102..=111 => KeyClass::Navigation,
            _ => KeyClass::Key,
        }
    }

    /// The class of a Windows virtual-key code.
    pub fn of_vk(vk: u16) -> Self {
        match vk {
            0x10..=0x12 | 0x14 | 0x5b..=0x5d | 0xa0..=0xa5 => KeyClass::Modifier,
            0x70..=0x87 => KeyClass::Function,
            0x21..=0x28 | 0x2d | 0x2e => KeyClass::Navigation,
            _ => KeyClass::Key,
        }
    }
}

/// Which clock the key stamps come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyClock {
    /// Kernel evdev µs stamps (USB report time).
    Kernel,
    /// X server delivery (the application's receipt).
    #[default]
    Delivery,
    /// Windows raw input, stamped with QPC on receipt.
    RawInputQpc,
}

impl KeyClock {
    pub fn key(self) -> &'static str {
        match self {
            KeyClock::Kernel => "kernel",
            KeyClock::Delivery => "delivery",
            KeyClock::RawInputQpc => "raw-input-qpc",
        }
    }
}

/// One key transition. Auto-repeat is not a transition: platforms drop it (a press of a key that
/// is already down is ignored here as well).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    /// Stamp of the report (ns, monotonic).
    pub t_ns: u64,
    /// Platform key code: pairs a release with its press, never leaves [`KeyStats`].
    pub code: u16,
    pub class: KeyClass,
    pub down: bool,
    /// When the application received it (same clock), if the stamp is the device's own.
    pub recv_ns: Option<u64>,
}

/// One line of the recent event log: no key code, only its class and timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyLogEntry {
    pub class: KeyClass,
    pub down: bool,
    /// Since the previous report, if it was not a pause.
    pub delta_ns: Option<u64>,
    /// The tap this release ended (press → release), for releases.
    pub tap_ns: Option<u64>,
    /// It came in the same report (one kernel stamp) as the event before it.
    pub same_report: bool,
    /// It shares a receipt stamp with the event before it: same report or same delivery batch,
    /// the stamp cannot tell (receipt clocks only).
    pub ambiguous: bool,
    /// Confirmed bounce (re-press within [`CHATTER_NS`] of the release).
    pub chatter: bool,
    /// A release ending a tap shorter than [`CHATTER_NS`]: measured, suspected chatter.
    pub suspect: bool,
}

/// Keyboard statistics of one run.
#[derive(Clone)]
pub struct KeyStats {
    pub clock: KeyClock,
    /// Key transitions counted (presses and releases).
    pub events: u64,
    pub presses: u64,
    /// Distinct report stamps.
    pub reports: u64,
    /// Report intervals below [`KEY_PAUSE_NS`], µs.
    pub intervals: FixedHist,
    /// Shortest report interval (ns).
    pub min_delta_ns: Option<u64>,
    /// Intervals on each tier's grid, by [`KEY_TIERS`] index.
    on_grid: [u64; KEY_TIERS.len()],
    /// Completed taps (press → release, confirmed bounces excluded).
    pub taps: u64,
    /// Shortest tap of at least [`CHATTER_NS`].
    fastest_long_ns: Option<u64>,
    /// Taps shorter than [`CHATTER_NS`] still standing (suspected chatter), by duration.
    short_taps: BTreeMap<u64, u32>,
    tap_sum_ns: u128,
    /// Confirmed bounce incidents on the same key within [`CHATTER_NS`].
    pub chatter: u64,
    /// Shortest confirmed bounce seen (ns).
    pub chatter_min_ns: Option<u64>,
    /// Events sharing a receipt stamp with the event before (receipt clocks only).
    pub ambiguous: u64,
    /// Stamps older than the previous one: the pairing was broken there.
    pub regressions: u64,
    /// Receipt − kernel stamp, µs (kernel stamps only).
    pub delivery: FixedHist,
    /// The last [`ROLLING_LEN`] report intervals (ns), oldest first.
    pub rolling: VecDeque<u64>,
    pub log: VecDeque<KeyLogEntry>,
    pub last_ns: Option<u64>,
    /// Press stamp of each key that is down (0 = up).
    down_at: Box<[u64; KEY_CODES]>,
    /// Release stamp of each key, and the duration of the short tap that release ended (`None` =
    /// the tap was not short, or was already settled).
    up_at: Box<[u64; KEY_CODES]>,
    up_short: Box<[Option<u64>; KEY_CODES]>,
}

impl Default for KeyStats {
    fn default() -> Self {
        Self::new(KeyClock::Delivery)
    }
}

impl std::fmt::Debug for KeyStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyStats")
            .field("clock", &self.clock)
            .field("events", &self.events)
            .field("min_delta_ns", &self.min_delta_ns)
            .field("fastest_tap_ns", &self.fastest_tap_ns())
            .field("chatter", &self.chatter)
            .finish()
    }
}

/// Period of a tier in ns (exact for every tier: 8 000 000 … 125 000).
pub fn tier_period_ns(hz: u32) -> u64 {
    1_000_000_000 / u64::from(hz.max(1))
}

/// Whether `iv` lies on the grid of period `p` (a whole number ≥ 1 of periods, within `p/8` or
/// 20 µs, whichever is larger).
pub fn on_grid(iv: u64, p: u64) -> bool {
    if p == 0 {
        return false;
    }
    let tol = (p / 8).max(20_000);
    let k = (iv + p / 2) / p;
    k >= 1 && iv.abs_diff(k * p) <= tol
}

impl KeyStats {
    pub fn new(clock: KeyClock) -> Self {
        Self {
            clock,
            events: 0,
            presses: 0,
            reports: 0,
            intervals: FixedHist::new(),
            min_delta_ns: None,
            on_grid: [0; KEY_TIERS.len()],
            taps: 0,
            fastest_long_ns: None,
            short_taps: BTreeMap::new(),
            tap_sum_ns: 0,
            chatter: 0,
            chatter_min_ns: None,
            ambiguous: 0,
            regressions: 0,
            delivery: FixedHist::new(),
            rolling: VecDeque::with_capacity(ROLLING_LEN),
            log: VecDeque::with_capacity(LOG_LEN),
            last_ns: None,
            down_at: Box::new([0; KEY_CODES]),
            up_at: Box::new([0; KEY_CODES]),
            up_short: Box::new([None; KEY_CODES]),
        }
    }

    /// Start over on another clock.
    pub fn reset(&mut self, clock: KeyClock) {
        *self = Self::new(clock);
    }

    /// Events were lost (`SYN_DROPPED`, a reader overflow): nothing is measured across the hole.
    pub fn discontinuity(&mut self) {
        self.last_ns = None;
        self.break_pairing();
    }

    fn break_pairing(&mut self) {
        self.down_at.fill(0);
        self.up_at.fill(0);
        self.up_short.fill(None);
    }

    fn note_chatter(&mut self, gap_ns: u64) {
        self.chatter += 1;
        self.chatter_min_ns = Some(self.chatter_min_ns.map_or(gap_ns, |m| m.min(gap_ns)));
    }

    fn add_tap(&mut self, d: u64) {
        self.taps += 1;
        self.tap_sum_ns += u128::from(d);
        if d < CHATTER_NS {
            *self.short_taps.entry(d).or_insert(0) += 1;
        } else {
            self.fastest_long_ns = Some(self.fastest_long_ns.map_or(d, |m| m.min(d)));
        }
    }

    /// A bounce confirmed the short tap `d` as chatter: it is no tap any more.
    fn retract_short_tap(&mut self, d: u64) {
        if let Some(n) = self.short_taps.get_mut(&d) {
            *n -= 1;
            if *n == 0 {
                self.short_taps.remove(&d);
            }
            self.taps -= 1;
            self.tap_sum_ns -= u128::from(d);
        }
    }

    /// Whether the stamps are the application's receipt, not the device's report.
    pub fn receipt_clock(&self) -> bool {
        self.clock != KeyClock::Kernel
    }

    pub fn on_key(&mut self, e: KeyEvent) {
        let slot = usize::from(e.code);
        let tracked = slot < KEY_CODES;
        // A press of a key that is already down is auto-repeat: no transition.
        if e.down && tracked && self.down_at[slot] != 0 && self.last_ns.is_none_or(|l| e.t_ns >= l) {
            return;
        }
        self.events += 1;
        // The report interval, once per distinct stamp.
        let mut delta = None;
        let shared = self.last_ns == Some(e.t_ns);
        let same_report = shared && !self.receipt_clock();
        let ambiguous = shared && self.receipt_clock();
        if ambiguous {
            self.ambiguous += 1;
        }
        match self.last_ns {
            Some(prev) if e.t_ns > prev => {
                self.reports += 1;
                let iv = e.t_ns - prev;
                if iv < KEY_PAUSE_NS {
                    delta = Some(iv);
                    self.intervals.record(iv / 1000);
                    self.min_delta_ns = Some(self.min_delta_ns.map_or(iv, |m| m.min(iv)));
                    for (i, &hz) in KEY_TIERS.iter().enumerate() {
                        if on_grid(iv, tier_period_ns(hz)) {
                            self.on_grid[i] += 1;
                        }
                    }
                    if self.rolling.len() == ROLLING_LEN {
                        self.rolling.pop_front();
                    }
                    self.rolling.push_back(iv);
                }
                self.last_ns = Some(e.t_ns);
            }
            Some(prev) if e.t_ns < prev => {
                // Time ran backwards: no interval, and no tap or bounce pairs across it.
                self.regressions += 1;
                self.reports += 1;
                self.break_pairing();
                self.last_ns = Some(e.t_ns);
            }
            Some(_) => {}
            None => {
                self.reports += 1;
                self.last_ns = Some(e.t_ns);
            }
        }
        if let Some(r) = e.recv_ns {
            if r >= e.t_ns {
                self.delivery.record((r - e.t_ns) / 1000);
            }
        }
        let mut chatter = false;
        let mut suspect = false;
        let mut tap = None;
        if tracked {
            if e.down {
                self.presses += 1;
                let up = self.up_at[slot];
                if up != 0 && e.t_ns >= up && e.t_ns - up < CHATTER_NS {
                    chatter = true;
                    self.note_chatter(e.t_ns - up);
                    // The short tap in front of this bounce was the bounce too.
                    if let Some(short) = self.up_short[slot] {
                        self.retract_short_tap(short);
                    }
                }
                self.up_at[slot] = 0;
                self.up_short[slot] = None;
                self.down_at[slot] = e.t_ns.max(1);
            } else {
                let down = self.down_at[slot];
                let mut short = None;
                if down != 0 && e.t_ns >= down {
                    let d = e.t_ns - down;
                    if d == 0 && self.receipt_clock() {
                        // Press and release under one receipt stamp: no duration at all.
                    } else {
                        tap = Some(d);
                        self.add_tap(d);
                        if d < CHATTER_NS {
                            suspect = true;
                            short = Some(d);
                        }
                    }
                }
                self.down_at[slot] = 0;
                self.up_at[slot] = e.t_ns.max(1);
                self.up_short[slot] = short;
            }
        } else if e.down {
            self.presses += 1;
        }
        if self.log.len() == LOG_LEN {
            self.log.pop_front();
        }
        self.log.push_back(KeyLogEntry { class: e.class, down: e.down, delta_ns: delta, tap_ns: tap, same_report, ambiguous, chatter, suspect });
    }

    /// Intervals recorded (pauses excluded).
    pub fn interval_count(&self) -> u64 {
        self.intervals.count()
    }

    /// The rate the keyboard reports at least at: `1 / min delta`, on kernel stamps only. A
    /// receipt clock gives no USB rate bound (queued dispatch squeezes intervals).
    pub fn floor_hz(&self) -> Option<f64> {
        if self.receipt_clock() {
            return None;
        }
        self.min_delta_ns.filter(|&d| d > 0).map(|d| 1e9 / d as f64)
    }

    /// How often events reached the application: `1 / median interval` (receipt clocks). A
    /// delivery cadence, never a USB rate.
    pub fn cadence_hz(&self) -> Option<f64> {
        self.intervals.percentile(0.5).filter(|&us| us > 0).map(|us| 1e6 / us as f64)
    }

    /// Shortest tap measured (suspected chatter included: it is still a measurement).
    pub fn fastest_tap_ns(&self) -> Option<u64> {
        let short = self.short_taps.keys().next().copied();
        match (short, self.fastest_long_ns) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Taps shorter than [`CHATTER_NS`] that no bounce confirmed: suspected chatter.
    pub fn suspected_chatter(&self) -> u64 {
        self.short_taps.values().map(|&n| u64::from(n)).sum()
    }

    /// Shortest suspected-chatter tap.
    pub fn suspected_min_ns(&self) -> Option<u64> {
        self.short_taps.keys().next().copied()
    }

    /// The poll tier, from the grid of at least [`TIER_MIN_INTERVALS`] kernel-stamped intervals:
    /// the slowest tier holding [`TIER_ON_GRID`] of them. `None` on a delivery clock (the X
    /// server's dispatch has no USB grid) or without enough evidence.
    pub fn tier(&self) -> Option<u32> {
        if self.clock != KeyClock::Kernel {
            return None;
        }
        let n = self.interval_count();
        if n < TIER_MIN_INTERVALS {
            return None;
        }
        let min = self.min_delta_ns?;
        KEY_TIERS
            .iter()
            .zip(self.on_grid)
            .find(|(&hz, hits)| *hits as f64 >= TIER_ON_GRID * n as f64 && min >= tier_period_ns(hz) - (tier_period_ns(hz) / 8).max(20_000))
            .map(|(&hz, _)| hz)
    }

    /// Mean tap (confirmed bounces excluded).
    pub fn mean_tap_ns(&self) -> Option<u64> {
        (self.taps > 0).then(|| (self.tap_sum_ns / u128::from(self.taps)) as u64)
    }

    /// Counts of the rolling intervals in `bins` logarithmic bins over 62.5 µs … 128 ms; shorter
    /// ones go in the first bin, longer ones in the last.
    pub fn rolling_bins(&self, bins: usize) -> Vec<u32> {
        let mut out = vec![0u32; bins];
        if bins == 0 {
            return out;
        }
        for &iv in &self.rolling {
            out[rolling_bin(iv, bins)] += 1;
        }
        out
    }

    /// Aggregates only: never a key code.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "clock": self.clock.key(),
            "events": self.events,
            "presses": self.presses,
            "reports": self.reports,
            "intervals": self.interval_count(),
            "min_delta_us": self.min_delta_ns.map(|d| d as f64 / 1000.0),
            "timing": if self.receipt_clock() { "receipt" } else { "report" },
            "floor_hz": self.floor_hz().map(|h| (h * 10.0).round() / 10.0),
            "cadence_hz": self.receipt_clock().then(|| self.cadence_hz()).flatten().map(|h| (h * 10.0).round() / 10.0),
            "tier_hz": self.tier(),
            "p50_us": self.intervals.percentile(0.5),
            "ambiguous": self.ambiguous,
            "regressions": self.regressions,
            "taps": self.taps,
            "fastest_tap_us": self.fastest_tap_ns().map(|d| d / 1000),
            "mean_tap_us": self.mean_tap_ns().map(|d| d / 1000),
            "chatter": self.chatter,
            "chatter_min_us": self.chatter_min_ns.map(|d| d / 1000),
            "chatter_suspected": self.suspected_chatter(),
            "chatter_suspected_min_us": self.suspected_min_ns().map(|d| d / 1000),
            "delivery_p50_us": self.delivery.percentile(0.5),
            "delivery_p99_us": self.delivery.percentile(0.99),
        })
    }
}

/// The rolling-histogram bin of an interval.
pub fn rolling_bin(iv_ns: u64, bins: usize) -> usize {
    if bins == 0 {
        return 0;
    }
    let x = (iv_ns.max(1) as f64 / ROLLING_LO_NS).log2() * bins as f64 / ROLLING_OCTAVES;
    (x.floor().max(0.0) as usize).min(bins - 1)
}

/// The x position (0 … 1) of an interval on the rolling histogram's axis.
pub fn rolling_x(iv_ns: f64) -> f64 {
    ((iv_ns.max(1.0) / ROLLING_LO_NS).log2() / ROLLING_OCTAVES).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u16 = 30;
    const S: u16 = 31;
    const D: u16 = 32;
    const T0: u64 = 5_000_000_000;

    fn ev(t: u64, code: u16, down: bool) -> KeyEvent {
        KeyEvent { t_ns: t, code, class: KeyClass::of_linux(code), down, recv_ns: None }
    }

    /// Two keys rolled on a `period`-ns grid: press A, press S one period later, release A and
    /// then S a few periods later, `n` times, each burst a whole number of periods apart.
    fn rolled(period: u64, n: u64) -> KeyStats {
        let mut s = KeyStats::new(KeyClock::Kernel);
        let mut t = T0;
        for i in 0..n {
            let up_a = t + period * (3 + i % 4);
            s.on_key(ev(t, A, true));
            s.on_key(ev(t + period, S, true));
            s.on_key(ev(up_a, A, false));
            s.on_key(ev(up_a + period * (1 + i % 3), S, false));
            t += period * 40;
        }
        s
    }

    #[test]
    fn min_delta_and_tier_separate_125_1000_and_8000_hz() {
        for (hz, period) in [(125u32, 8_000_000u64), (1000, 1_000_000), (8000, 125_000)] {
            let s = rolled(period, 12);
            assert_eq!(s.min_delta_ns, Some(period), "{hz}");
            assert_eq!(s.tier(), Some(hz), "{hz}");
            let floor = s.floor_hz().unwrap();
            assert!((floor - f64::from(hz)).abs() < 1e-6, "{hz}: {floor}");
        }
        // 0.125 ms, 1.0 ms, 8.0 ms exactly.
        assert_eq!(tier_period_ns(8000), 125_000);
        assert_eq!(tier_period_ns(1000), 1_000_000);
        assert_eq!(tier_period_ns(125), 8_000_000);
    }

    #[test]
    fn a_fast_keyboard_typed_slowly_is_never_called_slow() {
        // An 8 kHz keyboard whose shortest gap happens to be 8.125 ms: the floor only says
        // ≥ 123 Hz, and the grid (multiples of 125 µs, not of 8 ms) names the real tier.
        let mut s = KeyStats::new(KeyClock::Kernel);
        let mut t = T0;
        for i in 0..30u64 {
            s.on_key(ev(t, A, i % 2 == 0));
            t += 8_125_000 + (i % 7) * 1_375_000;
        }
        assert_eq!(s.min_delta_ns, Some(8_125_000));
        assert_eq!(s.tier(), Some(8000));
        assert!((s.floor_hz().unwrap() - 123.0769).abs() < 1e-3);
    }

    #[test]
    fn delivery_stamps_never_name_a_tier() {
        let mut s = rolled(1_000_000, 12);
        s.clock = KeyClock::Delivery;
        assert_eq!(s.tier(), None);
        assert_eq!(s.min_delta_ns, Some(1_000_000));
    }

    #[test]
    fn too_few_intervals_name_no_tier() {
        let s = rolled(1_000_000, 4);
        assert!(s.interval_count() < TIER_MIN_INTERVALS);
        assert_eq!(s.tier(), None);
    }

    #[test]
    fn one_report_is_one_stamp() {
        // Two keys in one USB report share one stamp: one interval, never a 0 µs one.
        let mut s = KeyStats::new(KeyClock::Kernel);
        s.on_key(ev(T0, A, true));
        s.on_key(ev(T0, S, true));
        s.on_key(ev(T0 + 1_000_000, A, false));
        assert_eq!(s.reports, 2);
        assert!(s.log[1].same_report && !s.log[2].same_report);
        assert_eq!(s.interval_count(), 1);
        assert_eq!(s.min_delta_ns, Some(1_000_000));
    }

    #[test]
    fn rapid_trigger_taps_are_exact() {
        let mut s = KeyStats::new(KeyClock::Kernel);
        // 42.0 ms, 11.375 ms and 18.5 ms taps on three keys.
        s.on_key(ev(T0, A, true));
        s.on_key(ev(T0 + 42_000_000, A, false));
        s.on_key(ev(T0 + 100_000_000, S, true));
        s.on_key(ev(T0 + 111_375_000, S, false));
        s.on_key(ev(T0 + 200_000_000, D, true));
        s.on_key(ev(T0 + 218_500_000, D, false));
        assert_eq!(s.taps, 3);
        assert_eq!(s.fastest_tap_ns(), Some(11_375_000));
        assert_eq!(s.mean_tap_ns(), Some((42_000_000 + 11_375_000 + 18_500_000) / 3));
        assert_eq!(s.chatter, 0);
    }

    #[test]
    fn auto_repeat_is_not_a_transition() {
        let mut s = KeyStats::new(KeyClock::Kernel);
        s.on_key(ev(T0, A, true));
        for i in 1..10 {
            s.on_key(ev(T0 + 250_000_000 + i * 25_000_000, A, true));
        }
        s.on_key(ev(T0 + 600_000_000, A, false));
        assert_eq!(s.events, 2);
        assert_eq!(s.presses, 1);
        assert_eq!(s.taps, 1);
        assert_eq!(s.fastest_tap_ns(), Some(600_000_000));
    }

    #[test]
    fn a_bounce_is_chatter_once_and_never_a_tap() {
        let mut s = KeyStats::new(KeyClock::Kernel);
        // A clean 30 ms tap.
        s.on_key(ev(T0, A, true));
        s.on_key(ev(T0 + 30_000_000, A, false));
        // Re-press 3.2 ms after the release: bounce.
        s.on_key(ev(T0 + 33_200_000, A, true));
        s.on_key(ev(T0 + 90_000_000, A, false));
        assert_eq!(s.chatter, 1);
        assert_eq!(s.chatter_min_ns, Some(3_200_000));
        assert_eq!(s.suspected_chatter(), 0);
        // A 1 ms tap, then a re-press 0.5 ms after it: the bounce confirms the short tap as
        // chatter, so it leaves the tap numbers again.
        s.on_key(ev(T0 + 200_000_000, S, true));
        s.on_key(ev(T0 + 201_000_000, S, false));
        assert_eq!(s.suspected_chatter(), 1);
        assert_eq!(s.fastest_tap_ns(), Some(1_000_000));
        s.on_key(ev(T0 + 201_500_000, S, true));
        s.on_key(ev(T0 + 260_000_000, S, false));
        assert_eq!(s.chatter, 2);
        assert_eq!(s.chatter_min_ns, Some(500_000));
        assert_eq!(s.suspected_chatter(), 0);
        assert_eq!(s.taps, 3);
        assert_eq!(s.fastest_tap_ns(), Some(30_000_000));
        assert_eq!(s.mean_tap_ns(), Some((30_000_000 + 56_800_000 + 58_500_000) / 3));
        // Re-pressing another key quickly, or the same one after 5 ms, is no chatter.
        s.on_key(ev(T0 + 261_000_000, D, true));
        s.on_key(ev(T0 + 300_000_000, D, false));
        s.on_key(ev(T0 + 305_000_000, D, true));
        assert_eq!(s.chatter, 2);
        assert!(s.log.iter().filter(|l| l.chatter).count() >= 2);
    }

    #[test]
    fn zero_ns_short_tap_is_retracted_on_kernel_bounce() {
        // B12: a 0 ns press->release followed by a bounce within CHATTER_NS must retract cleanly.
        let mut s = KeyStats::new(KeyClock::Kernel);
        s.on_key(ev(T0, A, true));
        s.on_key(ev(T0, A, false));
        assert_eq!(s.suspected_chatter(), 1);
        assert_eq!(s.fastest_tap_ns(), Some(0));
        s.on_key(ev(T0 + 1_000_000, A, true));
        assert_eq!(s.chatter, 1);
        assert_eq!(s.suspected_chatter(), 0);
        assert_eq!(s.taps, 0);
        assert_eq!(s.fastest_tap_ns(), None);
        s.on_key(ev(T0 + 40_000_000, A, false));
        assert_eq!(s.taps, 1);
        assert_eq!(s.fastest_tap_ns(), Some(39_000_000));
    }

    #[test]
    fn a_fast_tap_is_measured_and_only_suspected() {
        // Rapid Trigger: a 3.4 ms tap with no bounce behind it is a real measurement.
        let mut s = KeyStats::new(KeyClock::Kernel);
        s.on_key(ev(T0, A, true));
        s.on_key(ev(T0 + 3_400_000, A, false));
        s.on_key(ev(T0 + 40_000_000, A, true));
        s.on_key(ev(T0 + 80_000_000, A, false));
        assert_eq!(s.taps, 2);
        assert_eq!(s.fastest_tap_ns(), Some(3_400_000));
        assert_eq!(s.chatter, 0);
        assert_eq!(s.suspected_chatter(), 1);
        assert_eq!(s.suspected_min_ns(), Some(3_400_000));
        assert!(s.log[1].suspect && !s.log[1].chatter);
        let j = s.to_json();
        assert_eq!(j["chatter_suspected"], 1);
        assert_eq!(j["fastest_tap_us"], 3400);
    }

    #[test]
    fn a_stamp_that_runs_backwards_breaks_the_pairing() {
        let mut s = KeyStats::new(KeyClock::Kernel);
        s.on_key(ev(T0 + 50_000_000, A, true));
        // Older than the press: no 0 µs or negative tap, no interval.
        s.on_key(ev(T0, A, false));
        assert_eq!(s.regressions, 1);
        assert_eq!(s.taps, 0);
        assert_eq!(s.interval_count(), 0);
        // A press of A again after the regression is a fresh press, not auto-repeat.
        s.on_key(ev(T0 + 8_000_000, A, true));
        s.on_key(ev(T0 + 20_000_000, A, false));
        assert_eq!(s.taps, 1);
        assert_eq!(s.fastest_tap_ns(), Some(12_000_000));
        assert_eq!(s.chatter, 0);
        // A bounce window never spans a regression either.
        s.on_key(ev(T0 + 10_000_000, S, true));
        s.on_key(ev(T0 + 21_000_000, A, true));
        assert_eq!(s.chatter, 0);
        assert_eq!(s.regressions, 2);
    }

    #[test]
    fn receipt_stamps_give_a_cadence_never_a_usb_rate() {
        let mut s = KeyStats::new(KeyClock::RawInputQpc);
        let mut t = T0;
        for i in 0..20u64 {
            s.on_key(ev(t, A, i % 2 == 0));
            // Queued dispatch: 8 ms cadence with one 40 µs squeeze.
            t += if i == 5 { 40_000 } else { 8_000_000 };
        }
        assert_eq!(s.min_delta_ns, Some(40_000));
        assert_eq!(s.floor_hz(), None);
        assert_eq!(s.tier(), None);
        let c = s.cadence_hz().unwrap();
        assert!((c - 125.0).abs() < 1.0, "{c}");
        let j = s.to_json();
        assert_eq!(j["timing"], "receipt");
        assert!(j["floor_hz"].is_null());
        assert_eq!(j["cadence_hz"], 125.0);
    }

    #[test]
    fn one_receipt_stamp_for_two_keys_is_ambiguous() {
        // XI2: a whole drain shares one receipt stamp. It may be one report or one batch.
        let mut s = KeyStats::new(KeyClock::Delivery);
        s.on_key(ev(T0, A, true));
        s.on_key(ev(T0, S, true));
        s.on_key(ev(T0, A, false));
        s.on_key(ev(T0 + 9_000_000, S, false));
        assert_eq!(s.ambiguous, 2);
        assert!(s.log[1].ambiguous && !s.log[1].same_report);
        // A press and release under one stamp has no duration: no tap, no suspected chatter.
        assert_eq!(s.taps, 1);
        assert_eq!(s.suspected_chatter(), 0);
        assert_eq!(s.fastest_tap_ns(), Some(9_000_000));
        // Kernel stamps say "same report" instead.
        let mut k = KeyStats::new(KeyClock::Kernel);
        k.on_key(ev(T0, A, true));
        k.on_key(ev(T0, S, true));
        assert!(k.log[1].same_report && !k.log[1].ambiguous);
        assert_eq!(k.ambiguous, 0);
    }

    #[test]
    fn delivery_is_receipt_minus_stamp() {
        let mut s = KeyStats::new(KeyClock::Kernel);
        for (i, lat) in [180u64, 220, 950].iter().enumerate() {
            let t = T0 + i as u64 * 50_000_000;
            s.on_key(KeyEvent { recv_ns: Some(t + lat * 1000), ..ev(t, A, i % 2 == 0) });
        }
        assert_eq!(s.delivery.count(), 3);
        assert_eq!(s.delivery.percentile(0.5), Some(220));
        assert_eq!(s.delivery.min(), Some(180));
    }

    #[test]
    fn a_dropped_stream_measures_nothing_across_the_hole() {
        let mut s = KeyStats::new(KeyClock::Kernel);
        s.on_key(ev(T0, A, true));
        s.discontinuity();
        s.on_key(ev(T0 + 2_000_000, A, false));
        assert_eq!(s.interval_count(), 0);
        assert_eq!(s.taps, 0);
    }

    #[test]
    fn the_log_and_json_carry_no_key_code() {
        let s = rolled(1_000_000, 30);
        assert_eq!(s.log.len(), LOG_LEN);
        let j = s.to_json().to_string();
        assert!(!j.contains("code"), "{j}");
        assert_eq!(s.to_json()["tier_hz"], 1000);
        assert_eq!(KeyClass::of_linux(30), KeyClass::Key);
        assert_eq!(KeyClass::of_linux(42), KeyClass::Modifier);
        assert_eq!(KeyClass::of_linux(59), KeyClass::Function);
        assert_eq!(KeyClass::of_linux(103), KeyClass::Navigation);
        assert_eq!(KeyClass::of_vk(0x41), KeyClass::Key);
        assert_eq!(KeyClass::of_vk(0xa0), KeyClass::Modifier);
        assert_eq!(KeyClass::of_vk(0x70), KeyClass::Function);
        assert_eq!(KeyClass::of_vk(0x25), KeyClass::Navigation);
    }

    #[test]
    fn rolling_bins_are_logarithmic() {
        assert_eq!(rolling_bin(62_500, 44), 0);
        assert_eq!(rolling_bin(1, 44), 0);
        // 125 µs is one octave up: 4 bins of 44 over 11 octaves.
        assert_eq!(rolling_bin(125_000, 44), 4);
        assert_eq!(rolling_bin(1_000_000, 44), 16);
        assert_eq!(rolling_bin(8_000_000, 44), 28);
        assert_eq!(rolling_bin(10_000_000_000, 44), 43);
        let s = rolled(125_000, 3);
        assert_eq!(s.rolling_bins(44).iter().sum::<u32>() as usize, s.rolling.len());
        assert!((rolling_x(1_000_000.0) - 4.0 / 11.0).abs() < 1e-9);
    }
}
