//! Hardware GPU priority for detected games through `/proc/driver/nvidia/gpu-prio`.
//!
//! The file only exists with the NFUA NVIDIA kernel driver. Its write side takes exactly one
//! command per `write()`:
//!
//! - `pid <PID> <nice>` sets a per-process GPU nice override (`-20..=19`). Nice `-1..=-14` maps
//!   to class `desktop` with `HIGH` runlist interleave (nice `-10` = 5000 us timeslice, graphics
//!   contexts stay `GFXP`/`CILP` preemptible). Nice `<= -15` is class `rt` with `WFI` preemption
//!   (never preempted), which could starve the X server, so games get [`GAME_GPU_NICE`] = `-10`.
//! - `pid <PID> auto` drops the override and returns the process to the automatic policy.
//!
//! Lifecycle: a PID is boosted once when it joins the esports game set and reset once when it
//! leaves (game exit or esports end) and on daemon shutdown. Nothing is written while the set is
//! unchanged, and without the file (stock driver, other GPU vendors) every call is a silent no-op.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Driver interface path.
pub const GPU_PRIO_PATH: &str = "/proc/driver/nvidia/gpu-prio";

/// GPU nice override for games: `HIGH` interleave, 5000 us timeslice, still preemptible.
pub const GAME_GPU_NICE: i32 = -10;

/// Self-expiring `perf_boost` lease (seconds) written to `/proc/driver/nvidia/gpu-prio`.
/// Short 60 s lease ensures even an ungraceful `SIGKILL` cannot leave GSP-RM stuck boosted.
pub const PERF_BOOST_LEASE_SECS: u32 = 60;

/// Renewal period for an active `perf_boost` lease (must stay well below `PERF_BOOST_LEASE_SECS`).
pub const PERF_BOOST_RENEW_INTERVAL: Duration = Duration::from_secs(20);

/// Grace period after `games == 0` before releasing `perf_boost 0 0` (avoids launcher/reload flap).
pub const PERF_BOOST_EXIT_GRACE: Duration = Duration::from_millis(1500);

/// Backoff after an existing `gpu-prio` endpoint rejects `perf_boost` (older driver), avoiding 1 Hz write retries.
const PERF_BOOST_UNSUPPORTED_BACKOFF: Duration = Duration::from_secs(30);

const O_NOFOLLOW: i32 = 0x20000;
const O_CLOEXEC: i32 = 0x80000;
const ESRCH: i32 = 3;

/// Outcome of one [`GpuPrioBooster::sync`] that actually did something.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncStats {
    pub boosted: Vec<u32>,
    pub cleared: Vec<u32>,
    pub failed: Vec<u32>,
}

impl SyncStats {
    pub fn is_empty(&self) -> bool {
        self.boosted.is_empty() && self.cleared.is_empty() && self.failed.is_empty()
    }
}

pub struct GpuPrioBooster {
    path: PathBuf,
    enabled: bool,
    /// Last wanted PID set; a sync with the same set does nothing at all (no syscalls).
    wanted: BTreeSet<u32>,
    /// PIDs whose `HIGH` override the driver accepted (and that we therefore own and must reset).
    boosted: BTreeSet<u32>,
    /// One-time note for a present but unusable interface (permissions, driver state).
    noted_unusable: bool,
    /// Last requested GSP-RM `perf_boost` state (avoids repeated writes on unchanged ticks).
    perf_boost_wanted: bool,
    /// Whether the driver accepted `perf_boost 1` (and we therefore owe `perf_boost 0 0`).
    perf_boost_active: bool,
    /// Monotonic timestamp of the last successful `perf_boost 1 <lease>` write.
    perf_boost_last_sent: Option<Instant>,
    /// Monotonic timestamp when active demand dropped to `false` (for 1500 ms exit grace).
    perf_boost_exit_since: Option<Instant>,
    /// Next time to retry `perf_boost` if an existing driver endpoint rejected it.
    perf_boost_retry_after: Option<Instant>,
}

/// Read-only status parsed from `/proc/driver/nvidia/gpu-prio` header comments.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GpuPrioDriverInfo {
    pub auto: Option<bool>,
    pub game_p0_active: Option<bool>,
    pub external: Option<bool>,
    pub thermal_throttled: Option<bool>,
    pub temp_c: Option<u32>,
    pub cap_mw: Option<u32>,
    pub pstate: Option<u32>,
    pub gpc_mhz: Option<u32>,
    pub mem_mhz: Option<u32>,
}

/// Parse read-only telemetry/policy headers (`# policy:`, `# game_p0:`) from `/proc/driver/nvidia/gpu-prio`.
pub fn read_driver_info(path: &Path) -> Option<GpuPrioDriverInfo> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_CLOEXEC | 0x00800)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > 65_536 {
        return None;
    }
    let mut text = String::new();
    use std::io::Read;
    if file.take(65_537).read_to_string(&mut text).is_err() || text.len() > 65_536 {
        return None;
    }
    let mut info = GpuPrioDriverInfo::default();
    for line in text.lines() {
        let rest = line.trim_start();
        if let Some(kv_str) = rest.strip_prefix("# policy:") {
            for tok in kv_str.split_whitespace() {
                if let Some((k, v)) = tok.split_once('=') {
                    if k == "auto" {
                        info.auto = Some(v == "1");
                    }
                }
            }
        } else if let Some(kv_str) = rest.strip_prefix("# game_p0:") {
            for tok in kv_str.split_whitespace() {
                let Some((k, v)) = tok.split_once('=') else {
                    continue;
                };
                match k {
                    "active" => info.game_p0_active = Some(v == "1"),
                    "external" => info.external = Some(v == "1"),
                    "thermal_throttled" => info.thermal_throttled = Some(v == "1"),
                    "temp_c" => info.temp_c = v.parse().ok(),
                    "cap_mw" => info.cap_mw = v.parse().ok(),
                    "pstate" => info.pstate = v.parse().ok(),
                    "gpc_mhz" => info.gpc_mhz = v.parse().ok(),
                    "mem_mhz" => info.mem_mhz = v.parse().ok(),
                    _ => {}
                }
            }
        }
    }
    Some(info)
}

impl GpuPrioBooster {
    pub fn new(enabled: bool) -> Self {
        Self::with_path(Path::new(GPU_PRIO_PATH), enabled)
    }

    /// [`Self::new`] over another file (a fake tree in tests).
    pub fn with_path(path: &Path, enabled: bool) -> Self {
        Self {
            path: path.to_path_buf(),
            enabled,
            wanted: BTreeSet::new(),
            boosted: BTreeSet::new(),
            noted_unusable: false,
            perf_boost_wanted: false,
            perf_boost_active: false,
            perf_boost_last_sent: None,
            perf_boost_exit_since: None,
            perf_boost_retry_after: None,
        }
    }

    #[cfg(test)]
    pub fn boosted(&self) -> &BTreeSet<u32> {
        &self.boosted
    }

    /// Whether GSP-RM `PERF_BOOST` is currently engaged via `gpu-prio`.
    pub fn perf_boost_active(&self) -> bool {
        self.perf_boost_active
    }

    /// Next monotonic wakeup needed to either renew an active lease (`20 s`) or release after the
    /// `1500 ms` exit grace. Returns `None` when idle so `nfua-sched` incurs zero idle wakeups.
    pub fn next_perf_boost_deadline(&self) -> Option<Instant> {
        if !self.perf_boost_active {
            return None;
        }
        if let Some(since) = self.perf_boost_exit_since {
            return Some(since + PERF_BOOST_EXIT_GRACE);
        }
        self.perf_boost_last_sent
            .map(|t| t + PERF_BOOST_RENEW_INTERVAL)
    }

    /// Engage or renew zero-fork GSP-RM `PERF_BOOST` via `/proc/driver/nvidia/gpu-prio`.
    /// - Engages immediately (`perf_boost 1 60`) when `active` transitions `false -> true`.
    /// - Renews every `20 s` while `active` stays `true` (eliminates the 3600 s expiry cliff).
    /// - Holds for `1500 ms` grace after `active` becomes `false`, then releases (`perf_boost 0 0`).
    /// - Silent no-op when disabled, absent (`ENOENT`), symlink, or unsupported by an older driver.
    pub fn sync_perf_boost_at(&mut self, active: bool, now: Instant) -> bool {
        let want = active && self.enabled;
        if want {
            self.perf_boost_exit_since = None;
            self.perf_boost_wanted = true;
            let renew_due = !self.perf_boost_active
                || self.perf_boost_last_sent.is_none_or(|last| {
                    now.saturating_duration_since(last) >= PERF_BOOST_RENEW_INTERVAL
                });
            if !renew_due {
                return false;
            }
            if !self.perf_boost_active
                && self.perf_boost_retry_after.is_some_and(|until| now < until)
            {
                return false;
            }
            let mut file = match self.open() {
                Ok(f) => f,
                Err(_) => {
                    self.perf_boost_active = false;
                    self.perf_boost_last_sent = None;
                    self.perf_boost_retry_after = None;
                    return false;
                }
            };
            let cmd = format!("perf_boost 1 {PERF_BOOST_LEASE_SECS}\n");
            return match write_cmd(&mut file, &cmd) {
                Ok(()) => {
                    self.perf_boost_active = true;
                    self.perf_boost_last_sent = Some(now);
                    self.perf_boost_retry_after = None;
                    true
                }
                Err(_) => {
                    // Older driver without `perf_boost` support or refused: stay non-fatal and back off.
                    self.perf_boost_active = false;
                    self.perf_boost_last_sent = None;
                    self.perf_boost_retry_after = Some(now + PERF_BOOST_UNSUPPORTED_BACKOFF);
                    false
                }
            };
        }

        self.perf_boost_wanted = false;
        self.perf_boost_retry_after = None;
        if !self.perf_boost_active {
            self.perf_boost_exit_since = None;
            return false;
        }
        if self.enabled {
            let since = *self.perf_boost_exit_since.get_or_insert(now);
            if now.saturating_duration_since(since) < PERF_BOOST_EXIT_GRACE {
                return false;
            }
        }
        self.write_perf_boost_off()
    }

    /// Convenience wrapper over [`Self::sync_perf_boost_at`] using `Instant::now()`.
    #[cfg(test)]
    pub fn set_perf_boost(&mut self, active: bool) -> bool {
        self.sync_perf_boost_at(active, Instant::now())
    }

    fn write_perf_boost_off(&mut self) -> bool {
        self.perf_boost_wanted = false;
        self.perf_boost_exit_since = None;
        self.perf_boost_last_sent = None;
        if !self.perf_boost_active {
            return false;
        }
        self.perf_boost_active = false;
        let Ok(mut file) = self.open() else {
            return false;
        };
        write_cmd(&mut file, "perf_boost 0 0\n").is_ok()
    }

    /// Observable state for `STATUS` IPC: `disabled`, `active` (boosting games), `ready` (driver
    /// interface present and usable, no games boosted), or `unavailable` (absent/symlink/refused).
    pub fn status(&self) -> &'static str {
        if !self.enabled {
            return "disabled";
        }
        if !self.boosted.is_empty() || self.perf_boost_active {
            return "active";
        }
        if self.noted_unusable {
            return "unavailable";
        }
        match std::fs::symlink_metadata(&self.path) {
            Ok(meta) if !meta.file_type().is_symlink() => "ready",
            _ => "unavailable",
        }
    }

    /// Boost every game PID while `esports` is on; reset PIDs that left the set.
    pub fn sync(&mut self, esports: bool, games: &BTreeMap<u32, String>) -> SyncStats {
        let unchanged = if esports && self.enabled {
            self.wanted.iter().eq(games.keys())
        } else {
            self.wanted.is_empty()
        };
        if unchanged {
            return SyncStats::default();
        }
        let wanted: BTreeSet<u32> = if esports && self.enabled {
            games.keys().copied().collect()
        } else {
            BTreeSet::new()
        };
        let stats = self.apply(&wanted);
        self.wanted = wanted;
        stats
    }

    /// Reset every PID we boosted and immediately release `perf_boost` (daemon shutdown / `Drop`).
    pub fn clear_all(&mut self) -> SyncStats {
        let stats = self.apply(&BTreeSet::new());
        self.wanted.clear();
        let _ = self.write_perf_boost_off();
        stats
    }

    fn apply(&mut self, wanted: &BTreeSet<u32>) -> SyncStats {
        let mut stats = SyncStats::default();
        let to_clear: Vec<u32> = self.boosted.difference(wanted).copied().collect();
        let to_boost: Vec<u32> = wanted.difference(&self.boosted).copied().collect();
        if to_clear.is_empty() && to_boost.is_empty() {
            return stats;
        }
        let mut file = match self.open() {
            Ok(f) => f,
            Err(e) => {
                // Absent interface: silent no-op. The driver drops overrides of exited
                // processes itself, so forgetting our list cannot leave stale entries behind.
                if e.kind() != io::ErrorKind::NotFound && !self.noted_unusable {
                    self.noted_unusable = true;
                    eprintln!(
                        "nfua-sched: gpu-prio unavailable ({e}); GPU priority left automatic"
                    );
                }
                self.boosted.clear();
                return stats;
            }
        };
        for pid in to_clear {
            // Whatever the answer, the PID is no longer ours: an exited process is already gone
            // from the driver (`ESRCH`), and a refused reset cannot be retried usefully.
            self.boosted.remove(&pid);
            match write_cmd(&mut file, &format!("pid {pid} auto\n")) {
                Ok(()) => stats.cleared.push(pid),
                Err(e) if e.raw_os_error() == Some(ESRCH) => stats.cleared.push(pid),
                Err(_) => stats.failed.push(pid),
            }
        }
        for pid in to_boost {
            match write_cmd(&mut file, &format!("pid {pid} {GAME_GPU_NICE}\n")) {
                Ok(()) => {
                    self.boosted.insert(pid);
                    stats.boosted.push(pid);
                }
                // The game exited between detection and now: nothing to boost.
                Err(e) if e.raw_os_error() == Some(ESRCH) => {}
                Err(e) => {
                    stats.failed.push(pid);
                    if !self.noted_unusable {
                        self.noted_unusable = true;
                        eprintln!("nfua-sched: gpu-prio refused pid {pid} ({e})");
                    }
                }
            }
        }
        stats
    }

    /// Open the existing interface for writing: never creates it, never follows a symlink.
    fn open(&self) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .custom_flags(O_NOFOLLOW | O_CLOEXEC)
            .open(&self.path)
    }
}

impl Drop for GpuPrioBooster {
    fn drop(&mut self) {
        let _ = self.clear_all();
    }
}

/// One command, one `write()`: the driver parses each write as a whole command.
fn write_cmd(file: &mut File, cmd: &str) -> io::Result<()> {
    let n = file.write(cmd.as_bytes())?;
    if n != cmd.len() {
        return Err(io::Error::from(io::ErrorKind::WriteZero));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfs::FakeRoot;
    use std::os::unix::fs::symlink;

    const REL: &str = "proc/driver/nvidia/gpu-prio";

    fn games(pids: &[u32]) -> BTreeMap<u32, String> {
        pids.iter().map(|&p| (p, format!("game{p}"))).collect()
    }

    /// Fake driver file; returns the booster and lets the test read and reset the command log.
    fn setup(tag: &str) -> (FakeRoot, GpuPrioBooster) {
        let root = FakeRoot::new(tag);
        root.write(REL, "");
        let b = GpuPrioBooster::with_path(&root.path(REL), true);
        (root, b)
    }

    fn take_log(root: &FakeRoot) -> String {
        let s = root.read(REL);
        root.write(REL, "");
        s
    }

    #[test]
    fn absent_interface_is_a_silent_no_op() {
        let root = FakeRoot::new("gpu-prio-absent");
        let mut b = GpuPrioBooster::with_path(&root.path(REL), true);
        assert_eq!(b.sync(true, &games(&[4242])), SyncStats::default());
        assert!(b.boosted().is_empty());
        assert!(!b.noted_unusable, "a missing file is not worth a note");
        assert_eq!(b.sync(true, &games(&[4242])), SyncStats::default());
        assert_eq!(b.sync(false, &games(&[])), SyncStats::default());
        assert_eq!(b.clear_all(), SyncStats::default());
        assert!(!root.exists(REL), "never creates the file");
        assert!(!root.exists("proc/driver"), "never creates the folder");
    }

    #[test]
    fn symlink_is_never_followed() {
        let root = FakeRoot::new("gpu-prio-link");
        root.write("victim", "keep\n");
        root.write("proc/driver/nvidia/.keep", "");
        symlink(root.path("victim"), root.path(REL)).unwrap();
        let mut b = GpuPrioBooster::with_path(&root.path(REL), true);
        b.sync(true, &games(&[4242]));
        assert!(b.boosted().is_empty());
        assert_eq!(root.read("victim"), "keep\n");
    }

    #[test]
    fn game_is_boosted_once_and_repeat_ticks_write_nothing() {
        let (root, mut b) = setup("gpu-prio-once");
        let st = b.sync(true, &games(&[4242]));
        assert_eq!(st.boosted, vec![4242]);
        assert_eq!(take_log(&root), "pid 4242 -10\n");
        for _ in 0..5 {
            assert!(b.sync(true, &games(&[4242])).is_empty());
        }
        assert_eq!(take_log(&root), "", "no repeated writes on unchanged ticks");
        // Same PIDs under a different comm are still the same set.
        let mut renamed = games(&[4242]);
        renamed.insert(4242, "cs2".into());
        assert!(b.sync(true, &renamed).is_empty());
        assert_eq!(take_log(&root), "");
    }

    #[test]
    fn second_game_writes_only_the_new_pid() {
        let (root, mut b) = setup("gpu-prio-second");
        b.sync(true, &games(&[4242]));
        take_log(&root);
        let st = b.sync(true, &games(&[4242, 100_003]));
        assert_eq!(st.boosted, vec![100_003]);
        assert!(st.cleared.is_empty());
        assert_eq!(take_log(&root), "pid 100003 -10\n");
        assert_eq!(
            b.boosted().iter().copied().collect::<Vec<_>>(),
            vec![4242, 100_003]
        );
    }

    #[test]
    fn exited_game_is_reset_once() {
        let (root, mut b) = setup("gpu-prio-exit");
        b.sync(true, &games(&[4242, 100_003]));
        take_log(&root);
        let st = b.sync(true, &games(&[100_003]));
        assert_eq!(st.cleared, vec![4242]);
        assert_eq!(take_log(&root), "pid 4242 auto\n");
        assert!(b.sync(true, &games(&[100_003])).is_empty());
        assert_eq!(take_log(&root), "");
        // A game that comes back is boosted again.
        b.sync(true, &games(&[4242, 100_003]));
        assert_eq!(take_log(&root), "pid 4242 -10\n");
    }

    #[test]
    fn esports_end_resets_every_boosted_pid() {
        let (root, mut b) = setup("gpu-prio-end");
        b.sync(true, &games(&[77, 4242]));
        take_log(&root);
        // Esports off while the games still run (exit hold over, manual mode switch).
        let st = b.sync(false, &games(&[77, 4242]));
        assert_eq!(st.cleared, vec![77, 4242]);
        assert_eq!(take_log(&root), "pid 77 auto\npid 4242 auto\n");
        assert!(b.boosted().is_empty());
        assert!(b.sync(false, &games(&[77, 4242])).is_empty());
        assert_eq!(take_log(&root), "");
        // Back in esports: boosted again.
        b.sync(true, &games(&[77, 4242]));
        assert_eq!(take_log(&root), "pid 77 -10\npid 4242 -10\n");
    }

    #[test]
    fn shutdown_clears_all_and_is_idempotent() {
        let (root, mut b) = setup("gpu-prio-shutdown");
        b.sync(true, &games(&[4242, 100_003]));
        take_log(&root);
        let st = b.clear_all();
        assert_eq!(st.cleared, vec![4242, 100_003]);
        assert_eq!(take_log(&root), "pid 4242 auto\npid 100003 auto\n");
        assert!(b.clear_all().is_empty());
        assert_eq!(take_log(&root), "");
    }

    #[test]
    fn mixed_change_clears_and_boosts_in_one_pass() {
        let (root, mut b) = setup("gpu-prio-mixed");
        b.sync(true, &games(&[10, 20]));
        take_log(&root);
        let st = b.sync(true, &games(&[20, 30]));
        assert_eq!(st.cleared, vec![10]);
        assert_eq!(st.boosted, vec![30]);
        assert_eq!(take_log(&root), "pid 10 auto\npid 30 -10\n");
    }

    #[test]
    fn disabled_never_writes() {
        let (root, mut b) = {
            let root = FakeRoot::new("gpu-prio-off");
            root.write(REL, "");
            let b = GpuPrioBooster::with_path(&root.path(REL), false);
            (root, b)
        };
        assert!(b.sync(true, &games(&[4242])).is_empty());
        assert!(b.clear_all().is_empty());
        assert_eq!(take_log(&root), "");
    }

    #[test]
    fn interface_appearing_later_is_picked_up_on_the_next_change() {
        let root = FakeRoot::new("gpu-prio-late");
        let mut b = GpuPrioBooster::with_path(&root.path(REL), true);
        b.sync(true, &games(&[4242]));
        assert!(b.boosted().is_empty());
        root.write(REL, "");
        b.sync(true, &games(&[4242, 5000]));
        assert_eq!(take_log(&root), "pid 4242 -10\npid 5000 -10\n");
    }

    #[test]
    fn status_reports_disabled_unavailable_ready_and_active() {
        let root = FakeRoot::new("gpu-prio-status");
        let off = GpuPrioBooster::with_path(&root.path(REL), false);
        assert_eq!(off.status(), "disabled");

        let mut b = GpuPrioBooster::with_path(&root.path(REL), true);
        assert_eq!(b.status(), "unavailable");

        root.write(REL, "");
        assert_eq!(b.status(), "ready");

        b.sync(true, &games(&[4242]));
        assert_eq!(b.status(), "active");

        b.sync(false, &games(&[]));
        assert_eq!(b.status(), "ready");
    }

    #[test]
    fn perf_boost_engages_renews_past_60min_and_clears_after_grace_and_on_drop() {
        let (root, mut b) = setup("gpu-prio-perf-boost");
        let t0 = Instant::now();
        assert!(!b.perf_boost_active());
        assert_eq!(b.next_perf_boost_deadline(), None);

        // Instant engage on 0 -> 1 transition.
        assert!(b.sync_perf_boost_at(true, t0));
        assert!(b.perf_boost_active());
        assert_eq!(take_log(&root), "perf_boost 1 60\n");
        assert_eq!(
            b.next_perf_boost_deadline(),
            Some(t0 + PERF_BOOST_RENEW_INTERVAL)
        );

        // Repeat ticks before 20s write nothing.
        assert!(!b.sync_perf_boost_at(true, t0 + Duration::from_secs(19)));
        assert_eq!(take_log(&root), "");

        // Simulate > 60 minutes (3700s) in 1s steps: must renew every 20s cleanly without lapsing.
        let mut renewals = 0u32;
        for sec in 20..=3700 {
            if b.sync_perf_boost_at(true, t0 + Duration::from_secs(sec)) {
                assert_eq!(take_log(&root), "perf_boost 1 60\n");
                renewals += 1;
            }
        }
        // 20, 40, ..., 3700 -> 185 renewals across >60min!
        assert_eq!(renewals, 185);
        assert!(b.perf_boost_active());

        // Dropping games == 0 holds 1500ms grace before writing `perf_boost 0 0`.
        let t_exit = t0 + Duration::from_secs(3701);
        assert!(!b.sync_perf_boost_at(false, t_exit));
        assert!(b.perf_boost_active());
        assert_eq!(take_log(&root), "");
        assert_eq!(
            b.next_perf_boost_deadline(),
            Some(t_exit + PERF_BOOST_EXIT_GRACE)
        );

        // Still inside 1500ms grace at +1499ms -> still active, zero writes.
        assert!(!b.sync_perf_boost_at(false, t_exit + Duration::from_millis(1499)));
        assert!(b.perf_boost_active());
        assert_eq!(take_log(&root), "");

        // Re-entering game at +1000ms cancels exit grace cleanly without flapping off/on.
        assert!(!b.sync_perf_boost_at(false, t_exit + Duration::from_millis(1000)));
        assert!(!b.sync_perf_boost_at(true, t_exit + Duration::from_millis(1100)));
        assert!(b.perf_boost_active());
        assert_eq!(take_log(&root), "");

        // Exit again and pass full 1500ms grace -> releases cleanly with `perf_boost 0 0`.
        let t_exit2 = t_exit + Duration::from_secs(2);
        assert!(!b.sync_perf_boost_at(false, t_exit2));
        assert!(b.sync_perf_boost_at(false, t_exit2 + Duration::from_millis(1500)));
        assert!(!b.perf_boost_active());
        assert_eq!(b.next_perf_boost_deadline(), None);
        assert_eq!(take_log(&root), "perf_boost 0 0\n");

        // Subsequent idle calls emit zero syscalls.
        assert!(!b.sync_perf_boost_at(false, t_exit2 + Duration::from_secs(10)));
        assert_eq!(take_log(&root), "");

        // Shutdown clear_all bypasses grace and drops an active perf_boost immediately.
        assert!(b.sync_perf_boost_at(true, t_exit2 + Duration::from_secs(11)));
        take_log(&root);
        let _ = b.clear_all();
        assert!(!b.perf_boost_active());
        assert_eq!(take_log(&root), "perf_boost 0 0\n");

        // Drop also releases immediately even if dropped mid-session or mid-grace.
        assert!(b.sync_perf_boost_at(true, t_exit2 + Duration::from_secs(12)));
        take_log(&root);
        drop(b);
        assert_eq!(take_log(&root), "perf_boost 0 0\n");
    }

    #[test]
    fn perf_boost_is_silent_no_op_when_absent_or_symlink() {
        let root = FakeRoot::new("gpu-prio-perf-absent");
        let mut b = GpuPrioBooster::with_path(&root.path(REL), true);
        assert!(!b.set_perf_boost(true));
        assert!(!b.perf_boost_active());
        assert!(!root.exists(REL));

        root.write("victim", "stay\n");
        root.write("proc/driver/nvidia/.keep", "");
        symlink(root.path("victim"), root.path(REL)).unwrap();
        let mut s = GpuPrioBooster::with_path(&root.path(REL), true);
        assert!(!s.set_perf_boost(true));
        assert_eq!(root.read("victim"), "stay\n");
    }

    #[test]
    fn read_driver_info_parses_policy_and_game_p0_summary() {
        let root = FakeRoot::new("gpu-prio-info");
        root.write(
            REL,
            "# policy: auto=1 desktop_boost=1 preempt=1 tracked_pids=1 active_tsgs=2\n\
             # game_p0: auto=1 active=1 fd_refs=0 game_pids=1 external=1 thermal_throttled=0 grace=0 temp_c=52 trip_c=76 resume_c=70 cap_mw=240000 pstate=0 gpc_mhz=2600 mem_mhz=10501\n",
        );
        let info = read_driver_info(&root.path(REL)).unwrap();
        assert_eq!(info.auto, Some(true));
        assert_eq!(info.game_p0_active, Some(true));
        assert_eq!(info.external, Some(true));
        assert_eq!(info.thermal_throttled, Some(false));
        assert_eq!(info.temp_c, Some(52));
        assert_eq!(info.cap_mw, Some(240_000));
        assert_eq!(info.pstate, Some(0));
        assert_eq!(info.gpc_mhz, Some(2600));
        assert_eq!(info.mem_mhz, Some(10501));
    }
}
