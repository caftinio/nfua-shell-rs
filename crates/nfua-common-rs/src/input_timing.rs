//! Shared input-timing math: polling-rate tiers, interval classes, the live
//! [`PollingTracker`], USB `bInterval` → configured rate, and the sustained-motion
//! [`MissingCounter`] that turns report gaps into an exact missing-report count.
//!
//! Every function here is pure (timestamps in nanoseconds on any monotonic clock), so the
//! Settings tester (XI2 receipt times) and `nfua-latency-probe` (kernel evdev µs stamps) share
//! one implementation.

use std::collections::VecDeque;

/// Standard USB mouse report rates the tier detector snaps to (125 Hz up to 16 kHz, incl. 10 kHz).
pub use nfua_probe_core::stats::{detect_tier, POLL_TIERS};
/// Intervals kept for the average / P99 / sparkline.
pub const INTERVAL_RING: usize = 512;
/// Rolling window used for the live rate.
pub const RATE_WINDOW_NS: u64 = 250_000_000;
/// After this long without a packet the live rate reads 0 Hz.
pub const IDLE_NS: u64 = 400_000_000;
/// The live rate starts fading this long after the last packet.
pub const FADE_START_NS: u64 = 100_000_000;
/// Gaps longer than this are the user pausing, not a dropped report.
pub const PAUSE_NS: u64 = 100_000_000;
/// The peak only counts rate spans with this many packets ...
pub const PEAK_MIN_PACKETS: usize = 16;
/// ... spread over at least this long (a burst delivered at once must not fake 8000 Hz).
pub const PEAK_MIN_SPAN_NS: u64 = 50_000_000;

/// How one interval compares with the detected tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntervalClass {
    /// Within 1.5x of the target interval.
    Tight,
    /// Early or late, but not a whole missed report.
    Jitter,
    /// Longer than 2.5x the target: at least one report went missing.
    Drop,
}

/// Classify an interval against the target interval of the detected tier.
pub fn classify_interval(interval_ns: u64, target_ns: u64) -> IntervalClass {
    if target_ns == 0 {
        return IntervalClass::Tight;
    }
    let r = interval_ns as f64 / target_ns as f64;
    if r > 2.5 {
        IntervalClass::Drop
    } else if !(0.5..=1.5).contains(&r) {
        IntervalClass::Jitter
    } else {
        IntervalClass::Tight
    }
}

/// Live polling-rate statistics from packet timestamps (nanoseconds on any monotonic clock).
#[derive(Debug, Clone)]
pub struct PollingTracker {
    ring: Vec<u64>,
    head: usize,
    len: usize,
    window: VecDeque<u64>,
    last: Option<u64>,
    peak_hz: f64,
    packets: u64,
}

impl Default for PollingTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PollingTracker {
    pub fn new() -> Self {
        Self {
            ring: vec![0; INTERVAL_RING],
            head: 0,
            len: 0,
            window: VecDeque::with_capacity(2048),
            last: None,
            peak_hz: 0.0,
            packets: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Reports were lost in front of the next packet (a reader overflow, not the device): the
    /// interval across the hole is not recorded and the rate window starts again behind it.
    pub fn discontinuity(&mut self) {
        self.last = None;
        self.window.clear();
    }

    /// Record one packet received at `t_ns`.
    pub fn on_packet(&mut self, t_ns: u64) {
        let t = match self.last {
            Some(prev) if t_ns < prev => prev,
            _ => t_ns,
        };
        if let Some(prev) = self.last {
            let iv = t - prev;
            if iv <= PAUSE_NS {
                self.ring[self.head] = iv;
                self.head = (self.head + 1) % INTERVAL_RING;
                self.len = (self.len + 1).min(INTERVAL_RING);
            }
        }
        self.last = Some(t);
        self.packets += 1;
        self.window.push_back(t);
        let cutoff = t.saturating_sub(RATE_WINDOW_NS);
        while self.window.front().is_some_and(|&f| f < cutoff) {
            self.window.pop_front();
        }
        let n = self.window.len();
        if n >= PEAK_MIN_PACKETS {
            let span = t - self.window.front().copied().unwrap_or(t);
            if span >= PEAK_MIN_SPAN_NS {
                self.peak_hz = self.peak_hz.max(self.window_rate());
            }
        }
    }

    /// Packets after the window's first stamp over the span they cover: a batch delivered under
    /// one receipt stamp at the front of the window starts the span, it is not part of the rate.
    fn window_rate(&self) -> f64 {
        let (Some(&front), Some(&back)) = (self.window.front(), self.window.back()) else {
            return 0.0;
        };
        let span = back.saturating_sub(front);
        if span == 0 {
            return 0.0;
        }
        let at_front = self.window.iter().take_while(|&&t| t == front).count();
        (self.window.len() - at_front) as f64 * 1e9 / span as f64
    }

    /// Rate over the last 250 ms of packets, fading to 0 Hz between 100 ms and 400 ms idle.
    pub fn live_hz(&self, now_ns: u64) -> f64 {
        let Some(last) = self.last else {
            return 0.0;
        };
        let idle = now_ns.saturating_sub(last);
        if idle >= IDLE_NS {
            return 0.0;
        }
        let base = self.window_rate();
        if idle <= FADE_START_NS {
            base
        } else {
            base * (1.0 - (idle - FADE_START_NS) as f64 / (IDLE_NS - FADE_START_NS) as f64)
        }
    }

    pub fn peak_hz(&self) -> f64 {
        self.peak_hz
    }

    pub fn tier(&self) -> Option<u32> {
        detect_tier(self.peak_hz)
    }

    /// Target interval of the detected tier in nanoseconds.
    pub fn target_ns(&self) -> Option<u64> {
        self.tier().map(|t| 1_000_000_000 / t as u64)
    }

    pub fn packets(&self) -> u64 {
        self.packets
    }

    pub fn last_packet_ns(&self) -> Option<u64> {
        self.last
    }

    pub fn interval_count(&self) -> usize {
        self.len
    }

    /// The last `n` recorded intervals, oldest first.
    pub fn recent(&self, n: usize) -> Vec<u64> {
        let take = n.min(self.len);
        let mut out = Vec::with_capacity(take);
        for i in 0..take {
            let idx = (self.head + INTERVAL_RING - take + i) % INTERVAL_RING;
            out.push(self.ring[idx]);
        }
        out
    }

    /// Mean of the recorded intervals in milliseconds.
    pub fn avg_interval_ms(&self) -> Option<f64> {
        if self.len == 0 {
            return None;
        }
        let sum: u64 = self.recent(self.len).iter().sum();
        Some(sum as f64 / self.len as f64 / 1e6)
    }

    /// 99th percentile interval (the worst regular spike) in milliseconds; needs 20 intervals.
    pub fn p99_ms(&self) -> Option<f64> {
        if self.len < 20 {
            return None;
        }
        let mut v = self.recent(self.len);
        v.sort_unstable();
        let idx = ((v.len() as f64 * 0.99).ceil() as usize).clamp(1, v.len()) - 1;
        Some(v[idx] as f64 / 1e6)
    }
}

// ---------------------------------------------------------------------------
// XInput2 valuators
// ---------------------------------------------------------------------------

/// Axis 0 / 1 values of an XInput2 valuator list (`mask` bit i set = axis i present, values packed
/// in axis order).
pub fn raw_xy_from_mask(mask: &[u32], values: &[f64]) -> (f64, f64) {
    let mut out = (0.0, 0.0);
    let mut vi = 0usize;
    for (word_idx, word) in mask.iter().enumerate() {
        for bit in 0..32 {
            if word & (1 << bit) == 0 {
                continue;
            }
            let axis = word_idx * 32 + bit;
            let Some(&v) = values.get(vi) else {
                return out;
            };
            match axis {
                0 => out.0 = v,
                1 => out.1 = v,
                _ => return out,
            }
            vi += 1;
        }
    }
    out
}

/// An XInput2 `FP3232` fixed-point value.
pub fn fp3232(integral: i32, frac: u32) -> f64 {
    f64::from(integral) + f64::from(frac) / 4_294_967_296.0
}

// ---------------------------------------------------------------------------
// USB interrupt endpoint → configured report rate
// ---------------------------------------------------------------------------

/// Parse a sysfs `bInterval` (two hex digits, e.g. `0a`) or a plain decimal.
pub fn parse_b_interval(raw: &str) -> Option<u8> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    u8::from_str_radix(t, 16).ok().or_else(|| t.parse().ok())
}

/// Highest report rate an interrupt endpoint can reach.
///
/// * Low / Full-Speed (≤ 12 Mbps): the period is `bInterval` frames of 1 ms → `1000 / bInterval`.
/// * High-Speed and faster (≥ 480 Mbps): the period is `2^(bInterval-1)` micro-frames of 125 µs
///   → `8000 / 2^(bInterval-1)` (`1` = 8000 Hz, `2` = 4000 Hz, `4` = 1000 Hz).
pub fn poll_hz(speed_mbps: f64, b_interval: u8) -> u32 {
    if speed_mbps >= 480.0 {
        let exp = u32::from(b_interval.clamp(1, 16)) - 1;
        (8000u32 >> exp.min(13)).max(1)
    } else {
        1000 / u32::from(b_interval.max(1))
    }
}

// ---------------------------------------------------------------------------
// Missing reports during sustained motion
// ---------------------------------------------------------------------------

/// The sustained-motion missing-report counter is the latency probe's own, one implementation
/// for every tool: per **wakeup**, a batch of `k` reports fills `k` report slots, so reports
/// delivered together are never counted as lost (see [`nfua_probe_core::stats::MissCounter`]).
/// [`MissingCounter::on_report`] is a wakeup of one report with its own (kernel) timestamp,
/// [`MissingCounter::on_batch`] a wakeup of several under one receipt stamp.
pub use nfua_probe_core::stats::{missing_share, MissCounter as MissingCounter, MOTION_MIN_COUNTS, MOTION_WINDOW_NS, MOVING_COUNTS};

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    fn feed(t: &mut PollingTracker, start: u64, hz: u64, count: u64) -> u64 {
        let step = 1_000_000_000 / hz;
        let mut now = start;
        for _ in 0..count {
            t.on_packet(now);
            now += step;
        }
        now - step
    }

    #[test]
    fn polling_tracker_detects_every_tier() {
        for &tier in &POLL_TIERS {
            let mut t = PollingTracker::new();
            let count = (tier as u64 / 2).max(40); // 0.5 s of motion
            let last = feed(&mut t, 0, tier as u64, count);
            assert_eq!(t.tier(), Some(tier), "tier {tier}");
            let live = t.live_hz(last);
            assert!((live - tier as f64).abs() / (tier as f64) < 0.01, "{tier}: live {live}");
            let avg = t.avg_interval_ms().unwrap();
            assert!((avg - 1000.0 / tier as f64).abs() < 0.01, "{tier}: avg {avg}");
        }
        let mut t = PollingTracker::new();
        feed(&mut t, 0, 4000, 2000);
        assert_eq!(format!("{:.2}", t.avg_interval_ms().unwrap()), "0.25");
        let mut t = PollingTracker::new();
        feed(&mut t, 0, 1000, 500);
        assert_eq!(format!("{:.2}", t.avg_interval_ms().unwrap()), "1.00");
    }

    #[test]
    fn live_rate_fades_to_zero_after_idle() {
        let mut t = PollingTracker::new();
        let last = feed(&mut t, 0, 1000, 400);
        assert!(t.live_hz(last + 50 * MS) > 990.0);
        let mid = t.live_hz(last + 250 * MS);
        assert!(mid > 0.0 && mid < 1000.0, "fading: {mid}");
        assert_eq!(t.live_hz(last + 400 * MS), 0.0);
        assert_eq!(t.live_hz(last + 5_000 * MS), 0.0);
        assert_eq!(PollingTracker::new().live_hz(123), 0.0);
        // Peak and tier survive the idle period.
        assert_eq!(t.tier(), Some(1000));
    }

    #[test]
    fn p99_spots_drops_and_pauses_are_ignored() {
        let mut t = PollingTracker::new();
        let mut now = 0;
        for i in 0..500u64 {
            now += if i % 50 == 49 { 8 * MS } else { MS };
            t.on_packet(now);
        }
        let p99 = t.p99_ms().unwrap();
        assert!(p99 >= 7.9, "p99 {p99}");
        assert_eq!(classify_interval(8 * MS, MS), IntervalClass::Drop);
        assert_eq!(classify_interval(MS, MS), IntervalClass::Tight);
        assert_eq!(classify_interval(2 * MS, MS), IntervalClass::Jitter);
        assert_eq!(classify_interval(MS / 10, MS), IntervalClass::Jitter);

        // A 2 s pause between two strokes is not an interval.
        let mut t = PollingTracker::new();
        let last = feed(&mut t, 0, 1000, 100);
        feed(&mut t, last + 2_000 * MS, 1000, 100);
        assert!(t.recent(INTERVAL_RING).iter().all(|&iv| iv <= PAUSE_NS));
        assert_eq!(t.interval_count(), 198);
        assert!(PollingTracker::new().p99_ms().is_none());
    }

    #[test]
    fn burst_delivery_cannot_fake_a_higher_tier() {
        let mut t = PollingTracker::new();
        // 64 packets delivered within 1 ms: too short a span to count as a peak.
        for i in 0..64 {
            t.on_packet(i * 10_000);
        }
        assert_eq!(t.tier(), None);
        assert_eq!(detect_tier(60.0), None);
        assert_eq!(detect_tier(740.0), Some(1000));
        assert_eq!(detect_tier(20_000.0), Some(16000));
        assert_eq!(detect_tier(8_600.0), Some(8000));
        assert_eq!(detect_tier(10_000.0), Some(10000));
        assert_eq!(detect_tier(9_900.0), Some(10000));
        assert_eq!(detect_tier(1e9), Some(16000));
        assert_eq!(detect_tier(f64::NAN), None);
        assert_eq!(detect_tier(130.0), Some(125));
    }

    #[test]
    fn ring_keeps_last_512_intervals_in_order() {
        let mut t = PollingTracker::new();
        for i in 0..1000u64 {
            t.on_packet(i * MS + (i % 3) * 1000);
        }
        assert_eq!(t.interval_count(), INTERVAL_RING);
        let r = t.recent(3);
        assert_eq!(r.len(), 3);
        let all = t.recent(10_000);
        assert_eq!(all.len(), INTERVAL_RING);
        assert_eq!(&all[all.len() - 3..], &r[..]);
    }

    #[test]
    fn xi2_valuators_unpack() {
        assert_eq!(raw_xy_from_mask(&[0b11], &[3.0, -4.0]), (3.0, -4.0));
        assert_eq!(raw_xy_from_mask(&[0b10], &[7.0]), (0.0, 7.0));
        assert_eq!(raw_xy_from_mask(&[0b101], &[1.0, 9.0]), (1.0, 0.0));
        assert_eq!(raw_xy_from_mask(&[0b11], &[1.0]), (1.0, 0.0));
        assert_eq!(fp3232(-2, 1 << 31), -1.5);
        assert_eq!(fp3232(5, 0), 5.0);
    }

    #[test]
    fn usb_polling_math_matches_the_spec() {
        assert_eq!(poll_hz(480.0, 1), 8000);
        assert_eq!(poll_hz(480.0, 4), 1000);
        assert_eq!(poll_hz(480.0, 16), 1);
        assert_eq!(poll_hz(480.0, 0), 8000);
        assert_eq!(poll_hz(12.0, 1), 1000);
        assert_eq!(poll_hz(12.0, 0), 1000);
        assert_eq!(poll_hz(1.5, 10), 100);
        assert_eq!(parse_b_interval("0a"), Some(10));
        assert_eq!(parse_b_interval(" 01\n"), Some(1));
        assert_eq!(parse_b_interval(""), None);
        assert_eq!(parse_b_interval("zz"), None);
    }

    /// Feed `n` reports at `hz` moving `step` counts each, skipping every `skip_every`-th one.
    fn circle(m: &mut MissingCounter, start: u64, hz: u64, n: u64, step: i32, skip_every: u64) -> u64 {
        let target = 1_000_000_000 / hz;
        let mut t = start;
        for i in 1..=n {
            t = start + i * target;
            if skip_every > 0 && i % skip_every == 0 {
                continue;
            }
            m.on_report(t, step, -step, Some(target));
        }
        t
    }

    #[test]
    fn a_drop_every_1000th_report_at_8k_is_counted_exactly() {
        let mut m = MissingCounter::new();
        circle(&mut m, 0, 8000, 400_001, 3, 1000);
        assert_eq!(m.missing, 400, "one report cut out of every thousand");
        let rate = m.drop_rate();
        assert!((rate - 0.001).abs() < 1e-5, "rate {rate}");
        assert!(m.sustained_ns > 49 * 1_000_000_000 && m.sustained_ns <= 50 * 1_000_000_000);
    }

    #[test]
    fn clean_streams_at_every_tier_have_zero_missing() {
        for &hz in &POLL_TIERS {
            let mut m = MissingCounter::new();
            circle(&mut m, 5, u64::from(hz), u64::from(hz) * 2, 2, 0);
            assert_eq!(m.missing, 0, "{hz} Hz");
            assert!(m.sustained_reports > 0);
        }
    }

    #[test]
    fn pauses_and_slow_motion_are_not_counted() {
        let mut m = MissingCounter::new();
        // Slow drift: 1 count per report (below 2), with gaps.
        let mut t = 0;
        for i in 0..2000u64 {
            t += if i % 10 == 0 { 3_000_000 } else { 125_000 };
            m.on_report(t, 1, 0, Some(125_000));
        }
        assert_eq!(m.missing, 0, "low motion never counts");
        // A 150 ms pause between fast strokes is a pause.
        let mut m = MissingCounter::new();
        let end = circle(&mut m, 0, 1000, 500, 4, 0);
        circle(&mut m, end + 150_000_000, 1000, 500, 4, 0);
        assert_eq!(m.missing, 0);
        // Without a tier nothing can be missing.
        let mut m = MissingCounter::new();
        m.on_report(0, 9, 9, None);
        m.on_report(10_000_000, 9, 9, None);
        assert_eq!(m.missing, 0);
        assert_eq!(MissingCounter::new().drop_rate(), 0.0);
    }

    #[test]
    fn a_double_gap_counts_two_missing() {
        let mut m = MissingCounter::new();
        let t = circle(&mut m, 0, 1000, 100, 5, 0);
        assert_eq!(m.on_report(t + 3_000_000, 5, 5, Some(1_000_000)), 2);
        assert_eq!(m.missing, 2);
        m.reset();
        assert_eq!(m.missing, 0);
    }

    #[test]
    fn slowing_down_to_click_is_not_a_drop_but_a_real_drop_still_is() {
        // Mid-swipe drops arrive late with the lost slots' motion: counted exactly.
        let mut m = MissingCounter::new();
        let t = circle(&mut m, 0, 1000, 300, 2, 0);
        // `circle` returns its last report's time: the next slot is 1 ms later.
        assert_eq!(m.on_report(t + 2_000_000, 4, 4, Some(1_000_000)), 1);
        let t = circle(&mut m, t + 2_000_000, 1000, 100, 2, 0);
        assert_eq!(m.on_report(t + 3_000_000, 6, 6, Some(1_000_000)), 2);
        assert_eq!(m.missing, 3);
        // The hand stops to click: a 1-count nudge 25 ms after the swipe is not 24 lost reports.
        let mut m = MissingCounter::new();
        let t = circle(&mut m, 0, 1000, 500, 3, 0);
        let sustained = m.sustained_ns;
        assert_eq!(m.on_report(t + 25_000_000, 0, 1, Some(1_000_000)), 0);
        assert!(!m.sustained());
        assert_eq!(m.on_report(t + 40_000_000, 1, 0, Some(1_000_000)), 0);
        assert_eq!(m.on_report(t + 75_000_000, 0, 0, Some(1_000_000)), 0);
        assert_eq!((m.missing, m.sustained_ns), (0, sustained));
    }

    #[test]
    fn a_reader_overflow_gap_is_never_counted() {
        let target = 125_000;
        let mut m = MissingCounter::new();
        let mut p = PollingTracker::new();
        let mut t = 0;
        for _ in 0..800 {
            m.on_report(t, 4, 3, Some(target));
            p.on_packet(t);
            t += target;
        }
        let before = (m.missing, p.interval_count());
        // 20 reports lost by the reader (SYN_DROPPED), then the stream goes on.
        t += 20 * target;
        m.discontinuity();
        p.discontinuity();
        m.on_report(t, 4, 3, Some(target));
        p.on_packet(t);
        assert_eq!(m.missing, before.0, "the hole is the reader's, not the mouse's");
        assert_eq!(p.interval_count(), before.1, "no interval across the hole");
        for _ in 0..800 {
            t += target;
            m.on_report(t, 4, 3, Some(target));
        }
        assert_eq!(m.missing, 0);
        assert!(m.sustained(), "counting restarts after the gap");
    }

    #[test]
    fn batches_of_receipt_stamped_reports_are_not_losses() {
        // XI2 delivery: four 1 kHz reports per wakeup every 4 ms.
        let mut m = MissingCounter::new();
        let mut p = PollingTracker::new();
        let mut t = 0;
        for _ in 0..2_000 {
            t += 4 * MS;
            m.on_batch(t, &[(3, 2); 4], Some(MS));
            for _ in 0..4 {
                p.on_packet(t);
            }
        }
        assert_eq!(m.missing, 0);
        assert_eq!(p.tier(), Some(1000), "the front batch of the window is not part of the rate");
        // One report where four were due: three missing.
        t += 4 * MS;
        assert_eq!(m.on_batch(t, &[(12, 8)], Some(MS)), 3);
        assert!((missing_share(3, 7_997) - 3.0 / 8_000.0).abs() < 1e-12);
        // An overflow clears the rate window too.
        p.discontinuity();
        assert_eq!(p.live_hz(t), 0.0);
    }
}
