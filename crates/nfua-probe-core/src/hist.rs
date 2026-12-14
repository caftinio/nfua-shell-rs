//! Fixed-size interval / latency histogram.
//!
//! 32768 one-microsecond buckets cover `0..32767 µs` exactly (every USB rate from 125 Hz — including
//! its full `0..4·T` = `0..32000 µs` histogram and `±T/8` stability band — up to 16 kHz and every
//! sane delivery latency), then 48 fifth-octave buckets reach past 20 s for pauses and stalls.
//! Percentiles inside the linear part are exact to 1 µs; the log part reports the lower edge of its
//! bucket. Mean and σ come from a running Welford sum, so they are exact everywhere.
//!
//! A snapshot is a plain `Clone` of about 131 KB; the input thread copies one at most 10 times a
//! second, and only when new packets arrived.

/// Linear buckets, one per microsecond (covers 0..32 767 µs, full 4·T for 125 Hz).
pub const LINEAR: usize = 32768;
/// Logarithmic buckets above the linear part.
pub const LOG: usize = 48;
/// Log buckets per doubling.
const LOG_PER_OCTAVE: f64 = 5.0;

/// Lower edge (µs) of log bucket `i`.
pub fn log_edge(i: usize) -> u64 {
    (LINEAR as f64 * 2f64.powf(i as f64 / LOG_PER_OCTAVE)).round() as u64
}

/// The same histogram under the name the shared engine uses.
pub type IntervalHistogram = FixedHist;

/// Bins of the compact histogram a proof card and the validation payload carry.
pub const COMPACT_BINS: usize = 64;

#[derive(Clone)]
pub struct FixedHist {
    lin: Box<[u32; LINEAR]>,
    log: [u32; LOG],
    n: u64,
    mean: f64,
    m2: f64,
    min: u64,
    max: u64,
}

impl Default for FixedHist {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for FixedHist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FixedHist").field("n", &self.n).field("min", &self.min).field("max", &self.max).finish()
    }
}

impl FixedHist {
    pub fn new() -> Self {
        Self { lin: Box::new([0; LINEAR]), log: [0; LOG], n: 0, mean: 0.0, m2: 0.0, min: u64::MAX, max: 0 }
    }

    pub fn reset(&mut self) {
        self.lin.fill(0);
        self.log = [0; LOG];
        self.n = 0;
        self.mean = 0.0;
        self.m2 = 0.0;
        self.min = u64::MAX;
        self.max = 0;
    }

    fn log_index(us: u64) -> usize {
        let r = us as f64 / LINEAR as f64;
        ((r.log2() * LOG_PER_OCTAVE).floor().max(0.0) as usize).min(LOG - 1)
    }

    /// Record one value in microseconds.
    pub fn record(&mut self, us: u64) {
        if (us as usize) < LINEAR {
            self.lin[us as usize] = self.lin[us as usize].saturating_add(1);
        } else {
            let i = Self::log_index(us);
            self.log[i] = self.log[i].saturating_add(1);
        }
        self.n += 1;
        let x = us as f64;
        let d = x - self.mean;
        self.mean += d / self.n as f64;
        self.m2 += d * (x - self.mean);
        self.min = self.min.min(us);
        self.max = self.max.max(us);
    }

    pub fn count(&self) -> u64 {
        self.n
    }

    pub fn min(&self) -> Option<u64> {
        (self.n > 0).then_some(self.min)
    }

    pub fn max(&self) -> Option<u64> {
        (self.n > 0).then_some(self.max)
    }

    pub fn mean(&self) -> Option<f64> {
        (self.n > 0).then_some(self.mean)
    }

    /// Population standard deviation (Welford).
    pub fn stddev(&self) -> Option<f64> {
        (self.n > 1).then(|| (self.m2 / self.n as f64).sqrt())
    }

    /// Count in the linear bucket for `us` (0 above the linear range).
    pub fn bucket(&self, us: usize) -> u32 {
        self.lin.get(us).copied().unwrap_or(0)
    }

    /// Values at or above the linear range.
    pub fn overflow(&self) -> u64 {
        self.log.iter().map(|&c| u64::from(c)).sum()
    }

    /// Values in `[lo, hi)` µs (linear part only).
    pub fn count_range(&self, lo: usize, hi: usize) -> u64 {
        let hi = hi.min(LINEAR);
        if lo >= hi {
            return 0;
        }
        self.lin[lo..hi].iter().map(|&c| u64::from(c)).sum()
    }

    /// `p_q` = the smallest bucket `b` with `cum(b) ≥ ⌈q·N⌉`.
    pub fn percentile(&self, q: f64) -> Option<u64> {
        if self.n == 0 || !q.is_finite() {
            return None;
        }
        let rank = ((q.clamp(0.0, 1.0) * self.n as f64).ceil() as u64).max(1);
        let mut cum = 0u64;
        for (b, &c) in self.lin.iter().enumerate() {
            cum += u64::from(c);
            if cum >= rank {
                return Some(b as u64);
            }
        }
        for (i, &c) in self.log.iter().enumerate() {
            cum += u64::from(c);
            if cum >= rank {
                return Some(log_edge(i).max(LINEAR as u64));
            }
        }
        Some(self.max)
    }

    /// [`COMPACT_BINS`] counts over `0..4·target_us`, each bin centred on its value: with
    /// `w = 4·target_us / 64`, bin `i` holds `[(i − ½)·w, (i + ½)·w)` µs, so `T` is the exact
    /// centre of bin 16 and the grid lines `k·T/2` are bin centres. The last bin also holds
    /// everything above the range.
    pub fn compact(&self, target_us: u64) -> Vec<u32> {
        let range = (target_us.max(1) * 4) as usize;
        let n = COMPACT_BINS;
        // Lower edge of bin `i` in µs, rounded up to whole microseconds: `⌈(2i − 1)·r / 2n⌉`.
        let edge = |i: usize| -> usize { if i == 0 { 0 } else { ((2 * i - 1) * range).div_ceil(2 * n) } };
        let mut out = vec![0u32; n];
        for (i, slot) in out.iter_mut().enumerate() {
            let a = edge(i);
            let z = if i + 1 == n { LINEAR } else { edge(i + 1) };
            *slot = self.count_range(a, z).min(u64::from(u32::MAX)) as u32;
        }
        out[n - 1] = out[n - 1].saturating_add(self.overflow().min(u64::from(u32::MAX)) as u32);
        out
    }

    /// Share of values with `|v − target| ≤ tol` (both µs).
    pub fn share_within(&self, target: u64, tol: u64) -> Option<f64> {
        if self.n == 0 {
            return None;
        }
        let lo = target.saturating_sub(tol) as usize;
        let hi = (target + tol + 1) as usize;
        Some(self.count_range(lo, hi) as f64 / self.n as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_percentiles_at_every_rate() {
        for hz in [1000u64, 4000, 8000, 16000] {
            let target = 1_000_000 / hz;
            let mut h = FixedHist::new();
            // 1000 samples: 989 on target, 10 one µs late, 1 a whole report late.
            for _ in 0..989 {
                h.record(target);
            }
            for _ in 0..10 {
                h.record(target + 1);
            }
            h.record(target * 2);
            assert_eq!(h.percentile(0.5), Some(target), "{hz}");
            assert_eq!(h.percentile(0.99), Some(target + 1), "{hz}");
            assert_eq!(h.percentile(0.999), Some(target + 1), "{hz}");
            assert_eq!(h.percentile(1.0), Some(target * 2), "{hz}");
            assert_eq!(h.count(), 1000);
            assert_eq!(h.min(), Some(target));
            assert_eq!(h.max(), Some(target * 2));
            let within = h.share_within(target, target / 8).unwrap();
            assert!((within - 0.999).abs() < 1e-9 || target / 8 == 0, "{hz}: {within}");
        }
    }

    #[test]
    fn welford_matches_the_textbook_formula() {
        let mut h = FixedHist::new();
        let vals = [120u64, 125, 125, 130, 118, 125, 250, 124];
        for &v in &vals {
            h.record(v);
        }
        let mean = vals.iter().sum::<u64>() as f64 / vals.len() as f64;
        let var = vals.iter().map(|&v| (v as f64 - mean).powi(2)).sum::<f64>() / vals.len() as f64;
        assert!((h.mean().unwrap() - mean).abs() < 1e-9);
        assert!((h.stddev().unwrap() - var.sqrt()).abs() < 1e-9);
        assert!(FixedHist::new().stddev().is_none());
        assert!(FixedHist::new().percentile(0.5).is_none());
    }

    #[test]
    fn the_compact_histogram_covers_four_periods_and_keeps_every_value() {
        let mut h = FixedHist::new();
        for _ in 0..990 {
            h.record(1000);
        }
        for _ in 0..8 {
            h.record(999);
        }
        h.record(2999);
        h.record(9_000_000);
        let c = h.compact(1000);
        assert_eq!(c.len(), COMPACT_BINS);
        assert_eq!(c.iter().map(|&v| u64::from(v)).sum::<u64>(), h.count(), "nothing is lost");
        // 4000 µs over 64 bins of 62.5 µs; bin 16 is centred on 1000 µs and holds 969..1031.
        assert_eq!(c[16], 998);
        assert_eq!(c[15], 0);
        assert_eq!(c[48], 1, "2999 µs is closest to 3000");
        assert_eq!(c[63], 1, "the tail lands in the last bin");
        // 125 µs (8 kHz): bins of 7.8 µs, T at bin 16 again.
        let mut h = FixedHist::new();
        for v in [125, 121, 129, 250, 499, 500, 900] {
            h.record(v);
        }
        let c = h.compact(125);
        assert_eq!((c[15], c[16], c[17], c[32], c[63]), (1, 1, 1, 1, 3));
    }

    #[test]
    fn the_log_part_reaches_past_four_seconds() {
        assert_eq!(log_edge(0), LINEAR as u64);
        assert!(log_edge(LOG - 1) >= 4_000_000, "{}", log_edge(LOG - 1));
        let mut h = FixedHist::new();
        h.record(40_000);
        h.record(4_500_000);
        h.record(60_000_000);
        assert_eq!(h.overflow(), 3);
        assert_eq!(h.count_range(0, LINEAR), 0);
        let p = h.percentile(0.3).unwrap();
        assert!((LINEAR as u64..=40_000).contains(&p), "{p}");
        // Edges never go backwards.
        for i in 1..LOG {
            assert!(log_edge(i) > log_edge(i - 1));
        }
        h.reset();
        assert_eq!(h.count(), 0);
        assert_eq!(h.overflow(), 0);
    }

    #[test]
    fn linear_range_covers_125hz_stability_and_4t_histogram() {
        // B05: 125 Hz has T = 8000 µs, ±T/8 = [7000, 9000] µs, and 4·T = 32000 µs.
        let mut h = FixedHist::new();
        for _ in 0..500 {
            h.record(7_800);
        }
        for _ in 0..500 {
            h.record(8_300);
        }
        assert_eq!(h.overflow(), 0);
        assert_eq!(h.share_within(8000, 1000), Some(1.0));
        let c = h.compact(8000);
        assert_eq!(c[16], 500, "7800 µs sits in bin 16 (centred on 8000 µs)");
        assert_eq!(c[17], 500, "8300 µs sits in bin 17 (8250..8750 µs), never the tail");
        assert_eq!(c[63], 0);
        // 2T (16000 µs) and 3T (24000 µs) land in bins 32 and 48, not bin 63.
        h.record(16_000);
        h.record(24_000);
        h.record(40_000);
        let c = h.compact(8000);
        assert_eq!((c[32], c[48], c[63]), (1, 1, 1));
        assert_eq!(c.iter().map(|&v| u64::from(v)).sum::<u64>(), h.count());
    }
}
