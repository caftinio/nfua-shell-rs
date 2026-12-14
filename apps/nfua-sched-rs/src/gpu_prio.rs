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

/// Driver interface path.
pub const GPU_PRIO_PATH: &str = "/proc/driver/nvidia/gpu-prio";

/// GPU nice override for games: `HIGH` interleave, 5000 us timeslice, still preemptible.
pub const GAME_GPU_NICE: i32 = -10;

/// Default `perf_boost` duration (seconds) requested on Esports entry.
pub const PERF_BOOST_DURATION_SECS: u32 = 3600;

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
    /// Whether the driver accepted `perf_boost 1` (and we therefore owe `perf_boost 0`).
    perf_boost_active: bool,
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
        }
    }

    #[cfg(test)]
    pub fn boosted(&self) -> &BTreeSet<u32> {
        &self.boosted
    }

    /// Whether GSP-RM `PERF_BOOST` is currently engaged via `gpu-prio`.
    #[cfg(test)]
    pub fn perf_boost_active(&self) -> bool {
        self.perf_boost_active
    }

    /// Engage or clear zero-fork GSP-RM `PERF_BOOST` via `/proc/driver/nvidia/gpu-prio`.
    /// Silent no-op when disabled, absent (`ENOENT`), symlink, or unsupported by an older driver.
    pub fn set_perf_boost(&mut self, active: bool) -> bool {
        let want = active && self.enabled;
        if want == self.perf_boost_wanted && (!want || self.perf_boost_active) {
            return false;
        }
        self.perf_boost_wanted = want;
        if !want && !self.perf_boost_active {
            return false;
        }
        let mut file = match self.open() {
            Ok(f) => f,
            Err(_) => {
                self.perf_boost_active = false;
                return false;
            }
        };
        let cmd = if want {
            format!("perf_boost 1 {PERF_BOOST_DURATION_SECS}\n")
        } else {
            "perf_boost 0\n".to_string()
        };
        match write_cmd(&mut file, &cmd) {
            Ok(()) => {
                self.perf_boost_active = want;
                true
            }
            Err(_) => {
                // Older driver without `perf_boost` support or refused: stay non-fatal.
                self.perf_boost_active = false;
                false
            }
        }
    }

    /// Observable state for `STATUS` IPC: `disabled`, `active` (boosting games), `ready` (driver
    /// interface present and usable, no games boosted), or `unavailable` (absent/symlink/refused).
    pub fn status(&self) -> &'static str {
        if !self.enabled {
            return "disabled";
        }
        if !self.boosted.is_empty() {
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

    /// Reset every PID we boosted and clear `perf_boost` (daemon shutdown).
    pub fn clear_all(&mut self) -> SyncStats {
        let stats = self.apply(&BTreeSet::new());
        self.wanted.clear();
        self.set_perf_boost(false);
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
    fn perf_boost_writes_once_on_transition_and_clears_on_shutdown() {
        let (root, mut b) = setup("gpu-prio-perf-boost");
        assert!(!b.perf_boost_active());
        assert!(b.set_perf_boost(true));
        assert!(b.perf_boost_active());
        assert_eq!(take_log(&root), "perf_boost 1 3600\n");

        // Repeat calls while already active write nothing.
        assert!(!b.set_perf_boost(true));
        assert_eq!(take_log(&root), "");

        // Turning off clears once.
        assert!(b.set_perf_boost(false));
        assert!(!b.perf_boost_active());
        assert_eq!(take_log(&root), "perf_boost 0\n");
        assert!(!b.set_perf_boost(false));
        assert_eq!(take_log(&root), "");

        // Shutdown clear_all also drops an active perf_boost.
        assert!(b.set_perf_boost(true));
        take_log(&root);
        let _ = b.clear_all();
        assert!(!b.perf_boost_active());
        assert_eq!(take_log(&root), "perf_boost 0\n");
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
}
