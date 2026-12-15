//! Zero-overhead background app freezing via Linux `cgroup v2` (`cgroup.freeze`).
//!
//! Freezes ONLY explicitly opted-in or classified non-essential background user scopes
//! inside `user.slice/user-<uid>.slice/user@<uid>.service/{app.slice,background.slice}`
//! while a game is actively running, cutting background wakeups/CPU usage to 0%.
//!
//! Safety guarantees:
//! - **Ironclad denylist:** never freezes `nfua-*`, `Xorg`, `dbus*`, `pipewire*`,
//!   `wireplumber`, `pulseaudio`, `systemd*`, `ssh*`, `polkit*`, `steam*`, `gamescope`,
//!   `gamemoded`, the active game PID + its entire ancestor/descendant/process-group tree,
//!   or the freezer's own PID/ancestors. Any unreadable PID in a scope fails closed (DENY).
//! - **Write-ahead persistent ledger (`frozen-cgroups.json`):** recorded with atomic
//!   fsync *before* writing `1` to `cgroup.freeze`, so even after `SIGKILL`/crash, startup
//!   reconciliation thaws every leftover frozen cgroup cleanly.
//! - **RAII `FreezeGuard`:** automatically thaws on drop (normal exit, early return, or
//!   unwind) and exposes signal-checked thaw hooks.

use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use crate::core;
use crate::sys;

/// Default setting value (opt-in: disabled by default).
pub const DEFAULT_ENABLED: bool = false;

/// Filename of the crash-safe persistent freeze ledger under `core::runtime_dir()`.
pub const LEDGER_FILENAME: &str = "frozen-cgroups.json";

/// Schema version for `frozen-cgroups.json`.
const LEDGER_VERSION: u32 = 1;

/// Maximum recursion depth when walking sub-cgroups or process ancestry.
const MAX_WALK_DEPTH: usize = 64;

/// Classification of a background user scope eligible for cgroup v2 freezing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BackgroundCategory {
    Browser,
    Electron,
    UpdaterIndexer,
    OptIn,
}

impl BackgroundCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Browser => "browser",
            Self::Electron => "electron",
            Self::UpdaterIndexer => "updater_indexer",
            Self::OptIn => "opt_in",
        }
    }
}

/// Exact lowercase binary/scope tokens that MUST NEVER be frozen.
const DENY_EXACT: &[&str] = &[
    "xorg",
    "x",
    "xwayland",
    "xvfb",
    "wireplumber",
    "pulseaudio",
    "gamescope",
    "gamemoded",
    "gamemoderun",
    "reaper",
    "pressure-vessel",
    "wineserver",
    "proton",
    "xsecurelock",
    "xss-lock",
    "init",
    "init.scope",
    "login",
    "sudo",
    "su",
];

/// Lowercase prefixes that MUST NEVER be frozen.
const DENY_PREFIXES: &[&str] = &[
    "nfua-",
    "nfua_",
    "dbus",
    "pipewire",
    "systemd",
    "ssh",
    "polkit",
    "lxpolkit",
    "steam",
    "srt-",
    "pv-",
    "xdg-desktop-portal",
    "xdg-document-portal",
    "xdg-permission-store",
    "at-spi",
    "gnome-keyring",
];

/// Classified browser tokens (lowercase).
const BROWSER_TOKENS: &[&str] = &[
    "chrome",
    "chromium",
    "google-chrome",
    "brave",
    "brave-browser",
    "firefox",
    "firefox-esr",
    "vivaldi",
    "vivaldi-bin",
    "opera",
    "librewolf",
    "floorp",
    "zen-browser",
    "msedge",
    "microsoft-edge",
    "waterfox",
    "epiphany",
];

/// Classified Electron / heavy desktop background app tokens (lowercase).
/// Note: voice/streaming apps (Discord, OBS, Mumble) are intentionally excluded
/// from auto-classification so voice comms never cut out mid-game unless explicitly opted in.
const ELECTRON_TOKENS: &[&str] = &[
    "electron",
    "code",
    "vscode",
    "codium",
    "vscodium",
    "slack",
    "notion",
    "spotify",
    "obsidian",
    "signal-desktop",
    "telegram-desktop",
    "element-desktop",
    "teams",
    "postman",
    "insomnia",
    "cursor",
    "mattermost",
    "zulip",
    "bitwarden",
    "1password",
];

/// Classified updater / indexer / sync background app tokens (lowercase).
const UPDATER_INDEXER_TOKENS: &[&str] = &[
    "tracker-miner",
    "tracker-extract",
    "localsearch",
    "baloo_file",
    "baloo",
    "update-notifier",
    "update-manager",
    "packagekit",
    "fwupd",
    "snap-store",
    "plasma-discover",
    "nextcloud",
    "dropbox",
    "syncthing",
    "onedrive",
    "rclone",
    "megasync",
    "qbittorrent",
    "transmission",
    "deluge",
];

/// Configuration for [`CgroupFreezer`], injectable for isolated fake-cgroupfs tests.
#[derive(Debug, Clone)]
pub struct CgroupFreezerConfig {
    pub cgroup_root: PathBuf,
    pub proc_root: PathBuf,
    pub ledger_path: PathBuf,
    pub uid: u32,
    pub own_pid: u32,
    pub extra_allowlist: Vec<String>,
    pub extra_denylist: Vec<String>,
}

impl CgroupFreezerConfig {
    /// Production/runtime configuration using host `/sys/fs/cgroup` and `/proc`,
    /// or sandboxed overrides when running under test harness env vars.
    pub fn from_env(settings: &Value) -> Self {
        let cgroup_root = resolve_cgroup_root();
        let proc_root = resolve_proc_root();
        let ledger_path = default_ledger_path();
        let mut extra_allowlist = Vec::new();
        for key in ["cgroup_freeze_allowlist", "custom_freeze_allowlist"] {
            if let Some(arr) = settings.get(key).and_then(Value::as_array) {
                for v in arr.iter().filter_map(Value::as_str) {
                    let t = v.trim();
                    if !t.is_empty() {
                        extra_allowlist.push(t.to_ascii_lowercase());
                    }
                }
            }
        }
        // Respect apps explicitly set to the "freeze" tier in settings.
        if let Some(tiers) = settings.get("tiers").and_then(Value::as_object) {
            for (k, v) in tiers {
                if v.as_str() == Some("freeze") {
                    let t = k.trim();
                    if !t.is_empty() {
                        extra_allowlist.push(t.to_ascii_lowercase());
                    }
                }
            }
        }
        let mut extra_denylist = Vec::new();
        for key in ["cgroup_freeze_denylist", "custom_freeze_denylist"] {
            if let Some(arr) = settings.get(key).and_then(Value::as_array) {
                for v in arr.iter().filter_map(Value::as_str) {
                    let t = v.trim();
                    if !t.is_empty() {
                        extra_denylist.push(t.to_ascii_lowercase());
                    }
                }
            }
        }
        Self {
            cgroup_root,
            proc_root,
            ledger_path,
            uid: sys::real_uid(),
            own_pid: std::process::id(),
            extra_allowlist,
            extra_denylist,
        }
    }
}

/// A background user scope inspected and approved for cgroup v2 freezing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreezeCandidate {
    /// Path relative to `cgroup_root` (never starts with `/`, never contains `..`).
    pub cgroup_rel_path: String,
    /// Leaf unit/scope directory name.
    pub scope_name: String,
    /// Matched background category.
    pub category: BackgroundCategory,
    /// PIDs observed inside this scope (and any sub-cgroups).
    pub pids: Vec<u32>,
}

/// Entry persisted in `frozen-cgroups.json`.
#[derive(Debug, Clone, PartialEq)]
pub struct FrozenEntry {
    pub cgroup_rel_path: String,
    pub scope_name: String,
    pub category: String,
    pub frozen_at: f64,
    pub pids: Vec<u32>,
}

impl FrozenEntry {
    fn to_json(&self) -> Value {
        json!({
            "cgroup_rel_path": self.cgroup_rel_path,
            "scope_name": self.scope_name,
            "category": self.category,
            "frozen_at": self.frozen_at,
            "pids": self.pids,
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        let rel = v.get("cgroup_rel_path")?.as_str()?.trim();
        if rel.is_empty() || !is_safe_rel_path(rel) {
            return None;
        }
        let scope_name = v
            .get("scope_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let category = v
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or("opt_in")
            .to_string();
        let frozen_at = v.get("frozen_at").and_then(Value::as_f64).unwrap_or(0.0);
        let pids = v
            .get("pids")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_u64)
                    .filter_map(|p| u32::try_from(p).ok())
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            cgroup_rel_path: rel.to_string(),
            scope_name,
            category,
            frozen_at,
            pids,
        })
    }
}

/// Persistent write-ahead ledger of frozen cgroup v2 scopes.
#[derive(Debug, Clone, Default)]
pub struct FreezeLedger {
    pub version: u32,
    pub owner_pid: u32,
    pub updated_at: f64,
    pub entries: Vec<FrozenEntry>,
}

impl FreezeLedger {
    fn to_json(&self) -> Value {
        json!({
            "version": self.version.max(LEDGER_VERSION),
            "owner_pid": self.owner_pid,
            "updated_at": self.updated_at,
            "entries": self.entries.iter().map(FrozenEntry::to_json).collect::<Vec<_>>(),
        })
    }

    fn from_json(v: &Value) -> Self {
        let version = v
            .get("version")
            .and_then(Value::as_u64)
            .map(|n| n as u32)
            .unwrap_or(LEDGER_VERSION);
        let owner_pid = v
            .get("owner_pid")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        let updated_at = v.get("updated_at").and_then(Value::as_f64).unwrap_or(0.0);
        let entries = v
            .get("entries")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(FrozenEntry::from_json).collect())
            .unwrap_or_default();
        Self {
            version,
            owner_pid,
            updated_at,
            entries,
        }
    }
}

/// Outcome of a freeze operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FreezeReport {
    pub frozen_cgroups: Vec<String>,
    pub frozen_pids: usize,
    pub skipped_denied: usize,
    pub failed_writes: usize,
}

/// Outcome of a thaw / reconciliation operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThawReport {
    pub thawed_cgroups: Vec<String>,
    pub gone_cgroups: Vec<String>,
    pub failed_cgroups: Vec<String>,
}

/// Snapshot of freezer status suitable for CLI `--status` and GUI display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreezeStatus {
    pub enabled: bool,
    pub available: bool,
    pub active: bool,
    pub frozen_count: usize,
    pub frozen_cgroups: Vec<String>,
    pub frozen_pids: usize,
}

impl FreezeStatus {
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "available": self.available,
            "active": self.active,
            "frozen_count": self.frozen_count,
            "frozen_cgroups": self.frozen_cgroups,
            "frozen_pids": self.frozen_pids,
        })
    }
}

/// Lightweight process metadata parsed from `<proc_root>/<pid>/...`.
#[derive(Debug, Clone)]
struct ProcMeta {
    pid: u32,
    ppid: u32,
    pgid: u32,
    comm: String,
    exe_base: String,
    argv0_base: String,
}

/// Safe `cgroup v2` freezer controller backed by a persistent WAL ledger.
#[derive(Debug, Clone)]
pub struct CgroupFreezer {
    cfg: CgroupFreezerConfig,
}

/// Fail-safe RAII guard that automatically thaws all frozen cgroups on `Drop`.
#[derive(Debug)]
pub struct FreezeGuard {
    freezer: CgroupFreezer,
    frozen_rel_paths: Vec<String>,
    active: bool,
}

impl FreezeGuard {
    /// Relative cgroup paths currently held frozen by this guard.
    pub fn frozen_cgroups(&self) -> &[String] {
        &self.frozen_rel_paths
    }

    /// True if this guard still holds frozen cgroups to thaw on drop.
    pub fn is_active(&self) -> bool {
        self.active && !self.frozen_rel_paths.is_empty()
    }

    /// Check whether a termination signal was caught and immediately thaw if so.
    pub fn check_signal_and_thaw(&mut self) -> bool {
        if sys::caught_signal() != 0 && self.active {
            let _ = self.thaw_now();
            return true;
        }
        false
    }

    /// Explicitly thaw every cgroup owned by this guard and mark it inactive.
    pub fn thaw_now(&mut self) -> ThawReport {
        if !self.active {
            return ThawReport::default();
        }
        self.active = false;
        let paths = std::mem::take(&mut self.frozen_rel_paths);
        self.freezer.thaw_paths(&paths)
    }
}

impl Drop for FreezeGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = self.thaw_now();
        }
    }
}

static FREEZER_OP_MUTEX: Mutex<()> = Mutex::new(());

struct FreezerLockGuard<'a> {
    _mem: MutexGuard<'a, ()>,
    _file: Option<sys::FileLock>,
}

impl CgroupFreezer {
    pub fn new(cfg: CgroupFreezerConfig) -> Self {
        Self { cfg }
    }

    pub fn config(&self) -> &CgroupFreezerConfig {
        &self.cfg
    }

    fn ledger_lock_path(&self) -> PathBuf {
        PathBuf::from(format!("{}.lock", self.cfg.ledger_path.display()))
    }

    fn acquire_op_lock_strict(&self) -> io::Result<FreezerLockGuard<'_>> {
        let mem = FREEZER_OP_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let file = sys::FileLock::lock_blocking(&self.ledger_lock_path())?;
        Ok(FreezerLockGuard {
            _mem: mem,
            _file: Some(file),
        })
    }

    fn acquire_op_lock_best_effort(&self) -> FreezerLockGuard<'_> {
        let mem = FREEZER_OP_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let file = sys::FileLock::lock_blocking(&self.ledger_lock_path()).ok();
        FreezerLockGuard {
            _mem: mem,
            _file: file,
        }
    }

    /// True when the configured cgroup v2 user slice exists on disk.
    pub fn is_available(&self) -> bool {
        if self.cfg.cgroup_root.as_os_str().is_empty() {
            return false;
        }
        let user_svc = self.user_service_dir();
        user_svc.is_dir() && (user_svc.join("app.slice").is_dir() || user_svc.join("background.slice").is_dir())
    }

    /// Path to `user.slice/user-<uid>.slice/user@<uid>.service`.
    pub fn user_service_dir(&self) -> PathBuf {
        let uid = self.cfg.uid;
        self.cfg
            .cgroup_root
            .join("user.slice")
            .join(format!("user-{uid}.slice"))
            .join(format!("user@{uid}.service"))
    }

    /// Read the persistent ledger from disk (returns empty ledger on missing/corrupt file).
    pub fn read_ledger(&self) -> FreezeLedger {
        fs::read_to_string(&self.cfg.ledger_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .map(|v| FreezeLedger::from_json(&v))
            .unwrap_or_else(|| FreezeLedger {
                version: LEDGER_VERSION,
                owner_pid: self.cfg.own_pid,
                updated_at: 0.0,
                entries: Vec::new(),
            })
    }

    /// Persist the ledger atomically with fsync; removes the file cleanly when empty.
    fn write_ledger(&self, ledger: &FreezeLedger) -> io::Result<()> {
        if ledger.entries.is_empty() {
            match fs::remove_file(&self.cfg.ledger_path) {
                Ok(()) => return sys::sync_parent_dir(&self.cfg.ledger_path),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        let payload = serde_json::to_string_pretty(&ledger.to_json()).map_err(io::Error::other)?;
        sys::write_atomic_fsync(&self.cfg.ledger_path, payload.as_bytes())
    }

    /// Discover and filter all eligible background scopes under `app.slice` and `background.slice`.
    ///
    /// Returns `(approved_candidates, skipped_denied_count)`.
    pub fn discover_candidates(&self, active_game_pids: &BTreeSet<u32>) -> (Vec<FreezeCandidate>, usize) {
        let mut approved = Vec::new();
        let mut skipped_denied = 0usize;
        if !self.is_available() {
            return (approved, skipped_denied);
        }

        let Ok(proc_map) = scan_proc_map(&self.cfg.proc_root) else {
            return (approved, 1);
        };
        let Ok(protected_pids) =
            build_protected_pid_set(self.cfg.own_pid, active_game_pids, &proc_map)
        else {
            return (approved, 1);
        };

        let user_svc = self.user_service_dir();
        let mut candidate_dirs: Vec<PathBuf> = Vec::new();
        for slice in ["app.slice", "background.slice"] {
            let slice_dir = user_svc.join(slice);
            match slice_dir.try_exists() {
                Ok(true) => {
                    if collect_scope_dirs(&slice_dir, 0, &mut candidate_dirs).is_err() {
                        skipped_denied += 1;
                    }
                }
                Ok(false) => {}
                Err(_) => {
                    skipped_denied += 1;
                }
            }
        }
        candidate_dirs.sort();
        candidate_dirs.dedup();

        for dir in candidate_dirs {
            let Some(rel_path) = relative_to_root(&self.cfg.cgroup_root, &dir) else {
                skipped_denied += 1;
                continue;
            };
            let scope_name = dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if scope_name.is_empty()
                || scope_name == "init.scope"
                || scope_name.starts_with("session-")
            {
                skipped_denied += 1;
                continue;
            }
            match dir.join("cgroup.freeze").try_exists() {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => {
                    skipped_denied += 1;
                    continue;
                }
            }

            // Collect all PIDs inside this scope and all sub-cgroups.
            let mut pids_set = BTreeSet::new();
            if collect_cgroup_pids(&dir, 0, &mut pids_set).is_err() {
                // Unreadable cgroup.procs / sub-cgroup -> fail closed.
                skipped_denied += 1;
                continue;
            }
            if pids_set.is_empty() {
                continue;
            }

            // 1. Ironclad safety denylist check on scope name AND every PID.
            if self.is_scope_denied(&scope_name, &pids_set, &protected_pids, &proc_map) {
                skipped_denied += 1;
                continue;
            }

            // 2. Must match an explicit opt-in or classified non-essential background category.
            let Some(category) = self.classify_scope(&scope_name, &pids_set, &proc_map) else {
                continue;
            };

            approved.push(FreezeCandidate {
                cgroup_rel_path: rel_path,
                scope_name,
                category,
                pids: pids_set.into_iter().collect(),
            });
        }

        (approved, skipped_denied)
    }

    /// Freeze all eligible non-essential background scopes for the given active game PIDs,
    /// returning a fail-safe RAII [`FreezeGuard`] alongside the [`FreezeReport`].
    pub fn freeze_with_guard(
        &self,
        active_game_pids: &BTreeSet<u32>,
    ) -> (FreezeGuard, FreezeReport) {
        let report = self.freeze_for_games(active_game_pids);
        let guard = FreezeGuard {
            freezer: self.clone(),
            frozen_rel_paths: report.frozen_cgroups.clone(),
            active: !report.frozen_cgroups.is_empty(),
        };
        (guard, report)
    }

    /// Freeze all eligible non-essential background scopes for the given active game PIDs.
    ///
    /// Writes the persistent ledger *before* writing `1` to `cgroup.freeze` so a crash
    /// mid-operation can always be reconciled cleanly on startup.
    pub fn freeze_for_games(&self, active_game_pids: &BTreeSet<u32>) -> FreezeReport {
        self.freeze_for_games_if(active_game_pids, || true)
    }

    /// Serialized freeze guarded by `should_proceed` re-checks under the freezer lock.
    pub fn freeze_for_games_if<F>(
        &self,
        active_game_pids: &BTreeSet<u32>,
        mut should_proceed: F,
    ) -> FreezeReport
    where
        F: FnMut() -> bool,
    {
        let Ok(_op_lock) = self.acquire_op_lock_strict() else {
            return FreezeReport {
                failed_writes: 1,
                ..FreezeReport::default()
            };
        };
        self.freeze_for_games_locked(active_game_pids, &mut should_proceed, None)
    }

    #[cfg(test)]
    pub fn freeze_for_games_with_post_write_hook(
        &self,
        active_game_pids: &BTreeSet<u32>,
        hook: &dyn Fn(&Path),
    ) -> FreezeReport {
        let Ok(_op_lock) = self.acquire_op_lock_strict() else {
            return FreezeReport {
                failed_writes: 1,
                ..FreezeReport::default()
            };
        };
        let mut proceed = || true;
        self.freeze_for_games_locked(active_game_pids, &mut proceed, Some(hook))
    }

    fn verify_scope_for_freeze(
        &self,
        scope_dir: &Path,
        scope_name: &str,
        active_game_pids: &BTreeSet<u32>,
    ) -> Result<BTreeSet<u32>, ()> {
        let proc_map = scan_proc_map(&self.cfg.proc_root).map_err(|_| ())?;
        let protected_pids =
            build_protected_pid_set(self.cfg.own_pid, active_game_pids, &proc_map)?;
        let mut pids_set = BTreeSet::new();
        collect_cgroup_pids(scope_dir, 0, &mut pids_set).map_err(|_| ())?;
        if self.is_scope_denied(scope_name, &pids_set, &protected_pids, &proc_map) {
            return Err(());
        }
        Ok(pids_set)
    }

    fn freeze_for_games_locked<F>(
        &self,
        active_game_pids: &BTreeSet<u32>,
        should_proceed: &mut F,
        post_write_hook: Option<&dyn Fn(&Path)>,
    ) -> FreezeReport
    where
        F: FnMut() -> bool,
    {
        let mut report = FreezeReport::default();
        if active_game_pids.is_empty() || !self.is_available() || !should_proceed() {
            return report;
        }
        let (candidates, skipped_denied) = self.discover_candidates(active_game_pids);
        report.skipped_denied = skipped_denied;
        if candidates.is_empty() {
            return report;
        }

        let mut ledger = self.read_ledger();
        ledger.version = LEDGER_VERSION;
        ledger.owner_pid = self.cfg.own_pid;
        let now = core::now_epoch();
        ledger.updated_at = now;

        for cand in candidates {
            if !should_proceed() {
                break;
            }
            // Re-verify safe path resolution right before write.
            let Some((freeze_file, scope_dir)) = self.safe_freeze_paths(&cand.cgroup_rel_path) else {
                report.skipped_denied += 1;
                continue;
            };
            let Ok(pre_pids) =
                self.verify_scope_for_freeze(&scope_dir, &cand.scope_name, active_game_pids)
            else {
                report.skipped_denied += 1;
                continue;
            };
            if pre_pids.is_empty() {
                continue;
            }

            // Phase 1 (WAL): persist candidate in ledger BEFORE writing cgroup.freeze = 1.
            let already_tracked = ledger
                .entries
                .iter()
                .any(|e| e.cgroup_rel_path == cand.cgroup_rel_path);
            if !already_tracked {
                ledger.entries.push(FrozenEntry {
                    cgroup_rel_path: cand.cgroup_rel_path.clone(),
                    scope_name: cand.scope_name.clone(),
                    category: cand.category.as_str().to_string(),
                    frozen_at: now,
                    pids: pre_pids.iter().copied().collect(),
                });
            }
            if self.write_ledger(&ledger).is_err() {
                // Never freeze if we cannot persist the fail-safe thaw ledger!
                if !already_tracked {
                    ledger
                        .entries
                        .retain(|e| e.cgroup_rel_path != cand.cgroup_rel_path);
                }
                report.failed_writes += 1;
                continue;
            }

            // Revalidate enabled/active state AND full scope membership immediately before write "1".
            let proceed_now = should_proceed();
            let recheck_ok = if proceed_now {
                self.verify_scope_for_freeze(&scope_dir, &cand.scope_name, active_game_pids)
            } else {
                Err(())
            };
            let Ok(_) = recheck_ok else {
                if !already_tracked {
                    ledger
                        .entries
                        .retain(|e| e.cgroup_rel_path != cand.cgroup_rel_path);
                    let _ = self.write_ledger(&ledger);
                }
                if !proceed_now {
                    break;
                }
                report.skipped_denied += 1;
                continue;
            };

            // Phase 2: write "1" to cgroup.freeze.
            if write_cgroup_freeze_value(&freeze_file, true).is_err() {
                // Roll back ledger entry if write failed and it wasn't previously frozen.
                if !already_tracked {
                    ledger
                        .entries
                        .retain(|e| e.cgroup_rel_path != cand.cgroup_rel_path);
                    let _ = self.write_ledger(&ledger);
                }
                report.failed_writes += 1;
                continue;
            }

            if let Some(hook) = post_write_hook {
                hook(&scope_dir);
            }

            // Phase 3: immediate post-freeze membership re-verify. If ANY protected PID
            // joined or verification fails closed, immediately rollback-thaw ("0") and abort.
            match self.verify_scope_for_freeze(&scope_dir, &cand.scope_name, active_game_pids) {
                Ok(post_pids) => {
                    report.frozen_pids += post_pids.len();
                    report.frozen_cgroups.push(cand.cgroup_rel_path);
                }
                Err(()) => {
                    let rollback_ok = write_cgroup_freeze_value(&freeze_file, false).is_ok();
                    if rollback_ok && !already_tracked {
                        ledger
                            .entries
                            .retain(|e| e.cgroup_rel_path != cand.cgroup_rel_path);
                        let _ = self.write_ledger(&ledger);
                    }
                    report.skipped_denied += 1;
                }
            }
        }

        report
    }

    /// Thaw a specific list of relative cgroup paths and remove thawed/gone ones from the ledger.
    pub fn thaw_paths(&self, rel_paths: &[String]) -> ThawReport {
        if rel_paths.is_empty() {
            return ThawReport::default();
        }
        let _op_lock = self.acquire_op_lock_best_effort();
        self.thaw_paths_locked(rel_paths)
    }

    fn thaw_paths_locked(&self, rel_paths: &[String]) -> ThawReport {
        let mut report = ThawReport::default();
        if rel_paths.is_empty() {
            return report;
        }
        let mut ledger = self.read_ledger();
        let target_set: BTreeSet<&str> = rel_paths.iter().map(String::as_str).collect();
        let mut remove_set: HashSet<String> = HashSet::new();

        for rel in target_set {
            match self.thaw_single(rel) {
                SingleThaw::Thawed => {
                    report.thawed_cgroups.push(rel.to_string());
                    remove_set.insert(rel.to_string());
                }
                SingleThaw::Gone => {
                    report.gone_cgroups.push(rel.to_string());
                    remove_set.insert(rel.to_string());
                }
                SingleThaw::Failed => {
                    report.failed_cgroups.push(rel.to_string());
                }
            }
        }

        if !remove_set.is_empty() {
            ledger
                .entries
                .retain(|e| !remove_set.contains(&e.cgroup_rel_path));
            ledger.updated_at = core::now_epoch();
            let _ = self.write_ledger(&ledger);
        }
        report
    }

    /// Thaw every entry currently recorded in `frozen-cgroups.json`.
    pub fn thaw_all(&self) -> ThawReport {
        let _op_lock = self.acquire_op_lock_best_effort();
        let ledger = self.read_ledger();
        if ledger.entries.is_empty() {
            return ThawReport::default();
        }
        let paths: Vec<String> = ledger
            .entries
            .into_iter()
            .map(|e| e.cgroup_rel_path)
            .collect();
        self.thaw_paths_locked(&paths)
    }

    /// Startup crash-recovery reconciliation: inspect `frozen-cgroups.json` and thaw
    /// every leftover entry (especially any where `cgroup.freeze == 1`).
    pub fn reconcile_stale_ledger(&self) -> ThawReport {
        self.thaw_all()
    }

    /// Build a live status snapshot from the ledger and cgroupfs availability.
    pub fn status(&self, enabled: bool) -> FreezeStatus {
        let _op_lock = self.acquire_op_lock_best_effort();
        let ledger = self.read_ledger();
        let frozen_cgroups: Vec<String> = ledger
            .entries
            .iter()
            .map(|e| e.cgroup_rel_path.clone())
            .collect();
        let frozen_pids: usize = ledger.entries.iter().map(|e| e.pids.len()).sum();
        let frozen_count = frozen_cgroups.len();
        FreezeStatus {
            enabled,
            available: self.is_available(),
            active: frozen_count > 0,
            frozen_count,
            frozen_cgroups,
            frozen_pids,
        }
    }

    fn thaw_single(&self, rel: &str) -> SingleThaw {
        if !is_safe_rel_path(rel) {
            return SingleThaw::Failed;
        }
        let candidate_dir = self.cfg.cgroup_root.join(rel);
        let freeze_path = candidate_dir.join("cgroup.freeze");
        match candidate_dir.try_exists() {
            Ok(true) => {}
            Ok(false) => return SingleThaw::Gone,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return SingleThaw::Gone,
            Err(_) => return SingleThaw::Failed,
        }
        match freeze_path.try_exists() {
            Ok(true) => {}
            Ok(false) => return SingleThaw::Gone,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return SingleThaw::Gone,
            Err(_) => return SingleThaw::Failed,
        }
        let Some((safe_file, _)) = self.safe_freeze_paths(rel) else {
            return SingleThaw::Failed;
        };
        match write_cgroup_freeze_value(&safe_file, false) {
            Ok(()) => SingleThaw::Thawed,
            Err(e) if e.kind() == io::ErrorKind::NotFound => SingleThaw::Gone,
            Err(_) => SingleThaw::Failed,
        }
    }

    fn safe_freeze_paths(&self, rel: &str) -> Option<(PathBuf, PathBuf)> {
        if !is_safe_rel_path(rel) {
            return None;
        }
        let root_canon = fs::canonicalize(&self.cfg.cgroup_root).ok()?;
        let user_svc_canon = fs::canonicalize(self.user_service_dir()).ok()?;
        let scope_dir = self.cfg.cgroup_root.join(rel);
        let scope_meta = fs::symlink_metadata(&scope_dir).ok()?;
        if scope_meta.file_type().is_symlink() || !scope_meta.file_type().is_dir() {
            return None;
        }
        let scope_canon = fs::canonicalize(&scope_dir).ok()?;
        if !scope_canon.starts_with(&root_canon) || !scope_canon.starts_with(&user_svc_canon) {
            return None;
        }
        let freeze_file = scope_canon.join("cgroup.freeze");
        let meta = fs::symlink_metadata(&freeze_file).ok()?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return None;
        }
        let canon = fs::canonicalize(&freeze_file).ok()?;
        if !canon.starts_with(&root_canon)
            || !canon.starts_with(&user_svc_canon)
            || canon.parent() != Some(scope_canon.as_path())
        {
            return None;
        }
        Some((canon, scope_canon))
    }

    fn is_scope_denied(
        &self,
        scope_name: &str,
        pids: &BTreeSet<u32>,
        protected_pids: &HashSet<u32>,
        proc_map: &HashMap<u32, ProcMeta>,
    ) -> bool {
        // Check unescaped scope name tokens against the ironclad denylist.
        let scope_tokens = extract_scope_tokens(scope_name);
        for tok in &scope_tokens {
            if is_denied_name(tok, &self.cfg.extra_denylist) {
                return true;
            }
        }

        // Check every PID inside the scope (and its sub-cgroups).
        for &pid in pids {
            if pid <= 2 || protected_pids.contains(&pid) {
                return true;
            }
            // Fail closed if we cannot inspect a PID in the scope.
            let Some(meta) = proc_map.get(&pid) else {
                return true;
            };
            if meta.ppid == 2 {
                return true;
            }
            for candidate_name in [&meta.comm, &meta.exe_base, &meta.argv0_base] {
                if !candidate_name.is_empty()
                    && is_denied_name(candidate_name, &self.cfg.extra_denylist)
                {
                    return true;
                }
            }
        }
        false
    }

    fn classify_scope(
        &self,
        scope_name: &str,
        pids: &BTreeSet<u32>,
        proc_map: &HashMap<u32, ProcMeta>,
    ) -> Option<BackgroundCategory> {
        let mut names: Vec<String> = extract_scope_tokens(scope_name);
        for &pid in pids {
            if let Some(m) = proc_map.get(&pid) {
                if !m.comm.is_empty() {
                    names.push(m.comm.to_ascii_lowercase());
                }
                if !m.exe_base.is_empty() {
                    names.push(m.exe_base.to_ascii_lowercase());
                }
                if !m.argv0_base.is_empty() {
                    names.push(m.argv0_base.to_ascii_lowercase());
                }
            }
        }

        // Explicit user opt-in takes priority.
        for allow in &self.cfg.extra_allowlist {
            let a = allow.trim().to_ascii_lowercase();
            if a.is_empty() {
                continue;
            }
            if scope_name.to_ascii_lowercase().contains(&a)
                || names.iter().any(|n| n == &a || n.starts_with(&format!("{a}-")))
            {
                return Some(BackgroundCategory::OptIn);
            }
        }

        for n in &names {
            if matches_token_list(n, BROWSER_TOKENS) {
                return Some(BackgroundCategory::Browser);
            }
        }
        for n in &names {
            if matches_token_list(n, ELECTRON_TOKENS) {
                return Some(BackgroundCategory::Electron);
            }
        }
        for n in &names {
            if matches_token_list(n, UPDATER_INDEXER_TOKENS) {
                return Some(BackgroundCategory::UpdaterIndexer);
            }
        }
        None
    }
}

enum SingleThaw {
    Thawed,
    Gone,
    Failed,
}

// ------------------------------------------------------------------ safety & naming helpers

/// Check whether a single process or unit token matches the ironclad safety denylist.
pub fn is_denied_name(raw: &str, extra_denylist: &[String]) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let stem = lower.strip_suffix(".service")
        .or_else(|| lower.strip_suffix(".scope"))
        .unwrap_or(&lower);
    if DENY_EXACT.contains(&lower.as_str()) || DENY_EXACT.contains(&stem) {
        return true;
    }
    if DENY_PREFIXES
        .iter()
        .any(|p| lower.starts_with(p) || stem.starts_with(p))
    {
        return true;
    }
    if core::KEEP_COMM
        .iter()
        .any(|k| k.eq_ignore_ascii_case(&lower) || k.eq_ignore_ascii_case(stem))
    {
        return true;
    }
    if extra_denylist
        .iter()
        .any(|d| !d.is_empty() && (lower == d.to_ascii_lowercase() || stem == d.to_ascii_lowercase()))
    {
        return true;
    }
    false
}

/// Unescape systemd `\xHH` sequences in unit/scope names (e.g. `app-nfua\x2dshell-1234.scope`).
pub fn unescape_systemd_unit(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1] == b'x'
        {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 2]), hex_nibble(bytes[i + 3])) {
                out.push((hi << 4) | lo);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Extract normalized lowercase candidate tokens from a systemd scope/service name.
fn extract_scope_tokens(scope_name: &str) -> Vec<String> {
    let unescaped = unescape_systemd_unit(scope_name).to_ascii_lowercase();
    let stripped = unescaped
        .strip_suffix(".scope")
        .or_else(|| unescaped.strip_suffix(".service"))
        .unwrap_or(&unescaped);
    let mut tokens = Vec::new();
    if !stripped.is_empty() {
        tokens.push(stripped.to_string());
    }
    // Strip common systemd desktop prefixes like `app-`, `app-gnome-`, `app-flatpak-`.
    let body = stripped
        .strip_prefix("app-gnome-")
        .or_else(|| stripped.strip_prefix("app-flatpak-"))
        .or_else(|| stripped.strip_prefix("app-"))
        .or_else(|| stripped.strip_prefix("background-"))
        .unwrap_or(stripped);
    if !body.is_empty() && body != stripped {
        tokens.push(body.to_string());
    }
    // Strip trailing `-<pid>` or `@<instance>` suffixes (e.g. `google-chrome-12345` -> `google-chrome`).
    let without_at = body.split('@').next().unwrap_or(body);
    if !without_at.is_empty() && !tokens.iter().any(|t| t == without_at) {
        tokens.push(without_at.to_string());
    }
    if let Some((head, tail)) = without_at.rsplit_once('-') {
        if !head.is_empty() && tail.bytes().all(|b| b.is_ascii_hexdigit()) {
            tokens.push(head.to_string());
        }
    }
    // Also check dot-separated reverse-DNS tail (e.g. `org.mozilla.firefox` -> `firefox`).
    if let Some(last_dot) = without_at.rsplit('.').next() {
        if !last_dot.is_empty() && !tokens.iter().any(|t| t == last_dot) {
            tokens.push(last_dot.to_string());
        }
    }
    tokens
}

fn matches_token_list(name: &str, list: &[&str]) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    list.iter().any(|&tok| {
        lower == tok
            || lower.starts_with(&format!("{tok}-"))
            || lower.starts_with(&format!("{tok}_"))
            || lower.ends_with(&format!("-{tok}"))
            || lower.ends_with(&format!(".{tok}"))
    })
}

fn is_safe_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\0') {
        return false;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return false;
    }
    for comp in p.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return false,
        }
    }
    true
}

fn relative_to_root(root: &Path, dir: &Path) -> Option<String> {
    let rel = dir.strip_prefix(root).ok()?;
    let s = rel.to_str()?;
    if is_safe_rel_path(s) {
        Some(s.to_string())
    } else {
        None
    }
}

/// Recursively collect `.scope` and `.service` directories under a user slice.
fn collect_scope_dirs(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> io::Result<()> {
    if depth >= MAX_WALK_DEPTH {
        return Err(io::Error::other("scope walk depth exceeded"));
    }
    for entry_res in fs::read_dir(dir)? {
        let entry = entry_res?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(String::from) else {
            continue;
        };
        if name.ends_with(".scope") || name.ends_with(".service") {
            out.push(path);
        } else if name.ends_with(".slice") {
            collect_scope_dirs(&path, depth + 1, out)?;
        }
    }
    Ok(())
}

/// Recursively read all PIDs from `cgroup.procs` in `dir` and all child cgroup directories.
/// Returns `Err` on ANY unreadable file, `read_dir` / entry / `file_type` error, or parse failure (fail-closed).
fn collect_cgroup_pids(dir: &Path, depth: usize, out: &mut BTreeSet<u32>) -> io::Result<()> {
    if depth >= MAX_WALK_DEPTH {
        return Err(io::Error::other("cgroup walk depth exceeded"));
    }
    let procs_file = dir.join("cgroup.procs");
    let text = fs::read_to_string(&procs_file)?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let pid = trimmed
            .parse::<u32>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid pid in cgroup.procs"))?;
        if pid > 0 {
            out.insert(pid);
        }
    }
    for entry_res in fs::read_dir(dir)? {
        let entry = entry_res?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            return Err(io::Error::other("unexpected symlink in cgroup directory"));
        }
        if ft.is_dir() {
            collect_cgroup_pids(&entry.path(), depth + 1, out)?;
        }
    }
    Ok(())
}

/// Write `"1\n"` (freeze) or `"0\n"` (thaw) to a `cgroup.freeze` file with `O_NOFOLLOW` and EINTR retry.
fn write_cgroup_freeze_value(path: &Path, freeze: bool) -> io::Result<()> {
    let payload: &[u8] = if freeze { b"1\n" } else { b"0\n" };
    let mut f = fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    loop {
        match f.write_all(payload) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

// ------------------------------------------------------------------ /proc inspection

fn scan_proc_map(proc_root: &Path) -> io::Result<HashMap<u32, ProcMeta>> {
    let mut out = HashMap::new();
    for entry_res in fs::read_dir(proc_root)? {
        let Ok(entry) = entry_res else { continue };
        let fname = entry.file_name();
        let Some(ns) = fname.to_str() else { continue };
        if !ns.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = ns.parse::<u32>() else { continue };
        let pdir = entry.path();
        if let Some(meta) = read_proc_meta(pid, &pdir) {
            out.insert(pid, meta);
        }
    }
    Ok(out)
}

fn read_proc_meta(pid: u32, pdir: &Path) -> Option<ProcMeta> {
    let stat = fs::read_to_string(pdir.join("stat")).ok()?;
    let (comm_from_stat, ppid, pgid) = parse_stat_comm_ppid_pgid(&stat)?;
    let comm = fs::read_to_string(pdir.join("comm"))
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or(comm_from_stat);
    let exe_base = fs::read_link(pdir.join("exe"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let argv0_base = fs::read(pdir.join("cmdline"))
        .ok()
        .and_then(|raw| {
            let first = raw.split(|&b| b == 0).next()?;
            if first.is_empty() {
                return None;
            }
            let s = String::from_utf8_lossy(first);
            let norm = s.replace('\\', "/");
            Path::new(&norm)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    Some(ProcMeta {
        pid,
        ppid,
        pgid,
        comm,
        exe_base,
        argv0_base,
    })
}

fn parse_stat_comm_ppid_pgid(stat: &str) -> Option<(String, u32, u32)> {
    let lp = stat.find('(')?;
    let rp = stat.rfind(')')?;
    if rp <= lp {
        return None;
    }
    let comm = stat[lp + 1..rp].to_string();
    let rest = stat.get(rp + 2..)?;
    let mut it = rest.split_whitespace();
    let _state = it.next()?;
    let ppid = it.next()?.parse::<u32>().ok()?;
    let pgid = it.next()?.parse::<u32>().ok()?;
    Some((comm, ppid, pgid))
}

/// Build the full set of PIDs that MUST NEVER be frozen:
/// - `own_pid` and all its ancestors
/// - every active game PID, all its ancestors, all its descendants, and all PIDs sharing its PGID
///
/// Fails closed (`Err(())`) if `own_pid` or any active game PID's metadata, PGID, or ancestor
/// chain cannot be read completely.
fn build_protected_pid_set(
    own_pid: u32,
    active_game_pids: &BTreeSet<u32>,
    proc_map: &HashMap<u32, ProcMeta>,
) -> Result<HashSet<u32>, ()> {
    if own_pid == 0 {
        return Err(());
    }
    let mut protected = HashSet::new();
    protected.insert(0);
    protected.insert(1);
    protected.insert(2);

    // 1. Own PID + complete ancestor chain.
    add_ancestors(own_pid, proc_map, &mut protected)?;

    // Build children adjacency list for descendant traversal.
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
    for m in proc_map.values() {
        if m.ppid != m.pid && m.ppid > 0 {
            children_by_ppid.entry(m.ppid).or_default().push(m.pid);
        }
    }

    // 2. Game PIDs + complete ancestor/descendant/PGID protection.
    let mut game_pgids: HashSet<u32> = HashSet::new();
    for &gpid in active_game_pids {
        let Some(m) = proc_map.get(&gpid) else {
            return Err(());
        };
        if m.pgid == 0 {
            return Err(());
        }
        add_ancestors(gpid, proc_map, &mut protected)?;
        add_descendants(gpid, &children_by_ppid, &mut protected)?;
        if m.pgid > 1 {
            game_pgids.insert(m.pgid);
        }
    }
    if !game_pgids.is_empty() {
        for m in proc_map.values() {
            if game_pgids.contains(&m.pgid) {
                protected.insert(m.pid);
                add_ancestors(m.pid, proc_map, &mut protected)?;
            }
        }
    }

    Ok(protected)
}

fn add_ancestors(
    start_pid: u32,
    proc_map: &HashMap<u32, ProcMeta>,
    out: &mut HashSet<u32>,
) -> Result<(), ()> {
    let mut cur = start_pid;
    let mut steps = 0usize;
    let mut seen: Vec<u32> = Vec::new();
    while cur > 0 && steps < MAX_WALK_DEPTH {
        if seen.contains(&cur) {
            return Err(());
        }
        seen.push(cur);
        let Some(meta) = proc_map.get(&cur) else {
            return Err(());
        };
        out.insert(cur);
        if meta.ppid == 0 || meta.ppid == cur {
            return Ok(());
        }
        cur = meta.ppid;
        steps += 1;
    }
    Err(())
}

fn add_descendants(
    root_pid: u32,
    children_by_ppid: &HashMap<u32, Vec<u32>>,
    out: &mut HashSet<u32>,
) -> Result<(), ()> {
    let mut stack = vec![root_pid];
    let mut visited = 0usize;
    while let Some(pid) = stack.pop() {
        if visited > 65_536 {
            return Err(());
        }
        visited += 1;
        out.insert(pid);
        if let Some(kids) = children_by_ppid.get(&pid) {
            for &k in kids {
                if !out.contains(&k) {
                    stack.push(k);
                }
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ runtime integration helpers

/// Path to the persistent `frozen-cgroups.json` ledger inside fenced runtime dir.
pub fn default_ledger_path() -> PathBuf {
    core::runtime_dir().join(LEDGER_FILENAME)
}

fn resolve_cgroup_root() -> PathBuf {
    if let Ok(over) = env::var("NFUA_GAMEMODE_CGROUP_ROOT") {
        let t = over.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    // Never touch real /sys/fs/cgroup inside test environments or automation sessions.
    if core::test_env() || !core::may_act() {
        return PathBuf::new();
    }
    PathBuf::from("/sys/fs/cgroup")
}

fn resolve_proc_root() -> PathBuf {
    if let Ok(over) = env::var("NFUA_GAMEMODE_PROC_ROOT") {
        let t = over.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    PathBuf::from("/proc")
}

/// True when `cgroup_freeze` is enabled in `settings.json` (defaults to `false`).
pub fn is_enabled_in(settings: &Value) -> bool {
    settings
        .get("cgroup_freeze")
        .and_then(Value::as_bool)
        .unwrap_or(DEFAULT_ENABLED)
}

/// Freeze eligible background cgroups for active games if `cgroup_freeze` is enabled.
pub fn freeze_for_active_games(
    active_game_pids: &BTreeSet<u32>,
    settings: &Value,
) -> FreezeReport {
    freeze_for_active_games_checked(active_game_pids, settings, || true)
}

/// Freeze eligible background cgroups while re-checking `should_proceed` under the freezer lock.
pub fn freeze_for_active_games_checked<F>(
    active_game_pids: &BTreeSet<u32>,
    settings: &Value,
    should_proceed: F,
) -> FreezeReport
where
    F: FnMut() -> bool,
{
    if !is_enabled_in(settings) || !core::may_act() || active_game_pids.is_empty() {
        return FreezeReport::default();
    }
    let freezer = CgroupFreezer::new(CgroupFreezerConfig::from_env(settings));
    freezer.freeze_for_games_if(active_game_pids, should_proceed)
}

/// Thaw all cgroups recorded in the default runtime ledger.
pub fn thaw_default_ledger() -> ThawReport {
    if !core::may_act() {
        return ThawReport::default();
    }
    let settings = core::read_settings();
    let freezer = CgroupFreezer::new(CgroupFreezerConfig::from_env(&settings));
    freezer.thaw_all()
}

/// Startup reconciliation for any stale frozen cgroups left behind after a crash.
pub fn reconcile_default_ledger() -> ThawReport {
    if !core::may_act() {
        return ThawReport::default();
    }
    let settings = core::read_settings();
    let freezer = CgroupFreezer::new(CgroupFreezerConfig::from_env(&settings));
    freezer.reconcile_stale_ledger()
}

/// JSON status object for `--status` and IPC queries.
pub fn status_json(settings: &Value) -> Value {
    let enabled = is_enabled_in(settings);
    let freezer = CgroupFreezer::new(CgroupFreezerConfig::from_env(settings));
    freezer.status(enabled).to_json()
}

/// Helper to build a map of frozen state per scope (used by tests & diagnostics).
#[cfg(test)]
pub fn read_freeze_file_state(path: &Path) -> Option<u8> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u8>().ok())
}

// ------------------------------------------------------------------ unit tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct FakeCgroupEnv {
        root: PathBuf,
        cgroup_root: PathBuf,
        proc_root: PathBuf,
        ledger_path: PathBuf,
        uid: u32,
    }

    impl FakeCgroupEnv {
        fn new(tag: &str) -> Self {
            let root = env::temp_dir().join(format!(
                "nfua-gm-freezer-{tag}-{}-{}",
                std::process::id(),
                TEST_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&root);
            let cgroup_root = root.join("cgroup");
            let proc_root = root.join("proc");
            let ledger_path = root.join("runtime").join(LEDGER_FILENAME);
            let uid = 1000;
            fs::create_dir_all(
                cgroup_root.join(format!("user.slice/user-{uid}.slice/user@{uid}.service/app.slice")),
            )
            .unwrap();
            fs::create_dir_all(
                cgroup_root
                    .join(format!("user.slice/user-{uid}.slice/user@{uid}.service/background.slice")),
            )
            .unwrap();
            fs::create_dir_all(&proc_root).unwrap();
            fs::create_dir_all(root.join("runtime")).unwrap();
            Self {
                root,
                cgroup_root,
                proc_root,
                ledger_path,
                uid,
            }
        }

        fn add_proc(&self, pid: u32, ppid: u32, pgid: u32, comm: &str, cmdline: &str) {
            let d = self.proc_root.join(pid.to_string());
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
            fs::write(
                d.join("stat"),
                format!("{pid} ({comm}) S {ppid} {pgid} {pgid} 0 -1 4194304 0 0 0 0 1 1 0 0 20 0 1 0 100 1000 100 0\n"),
            )
            .unwrap();
            fs::write(d.join("cmdline"), cmdline.replace(' ', "\0")).unwrap();
        }

        fn add_scope(&self, slice: &str, scope: &str, pids: &[u32]) -> PathBuf {
            let dir = self
                .cgroup_root
                .join(format!(
                    "user.slice/user-{}.slice/user@{}.service/{slice}/{scope}",
                    self.uid, self.uid
                ));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("cgroup.freeze"), "0\n").unwrap();
            let body: String = pids.iter().map(|p| format!("{p}\n")).collect();
            fs::write(dir.join("cgroup.procs"), body).unwrap();
            dir
        }

        fn freezer(&self, own_pid: u32, allow: Vec<String>, deny: Vec<String>) -> CgroupFreezer {
            CgroupFreezer::new(CgroupFreezerConfig {
                cgroup_root: self.cgroup_root.clone(),
                proc_root: self.proc_root.clone(),
                ledger_path: self.ledger_path.clone(),
                uid: self.uid,
                own_pid,
                extra_allowlist: allow,
                extra_denylist: deny,
            })
        }
    }

    impl Drop for FakeCgroupEnv {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn freezes_classified_background_scopes_and_raii_guard_thaws_on_drop() {
        let env = FakeCgroupEnv::new("raii");
        // System + own + game processes
        env.add_proc(1, 0, 1, "systemd", "/sbin/init");
        env.add_proc(100, 1, 100, "nfua-gamemode", "/usr/bin/nfua-gamemode --daemon");
        env.add_proc(200, 1, 200, "steam", "/usr/bin/steam");
        env.add_proc(201, 200, 201, "overwatch.exe", "overwatch.exe");
        // Eligible background apps
        env.add_proc(300, 1, 300, "chrome", "/opt/google/chrome/chrome");
        env.add_proc(301, 300, 300, "chrome", "/opt/google/chrome/chrome --type=renderer");
        env.add_proc(400, 1, 400, "electron", "/usr/lib/code/electron");
        env.add_proc(500, 1, 500, "tracker-miner", "/usr/libexec/tracker-miner-fs-3");
        // Unclassified custom app (should NOT be frozen unless opted in)
        env.add_proc(600, 1, 600, "my-custom-tool", "/usr/local/bin/my-custom-tool");

        let chrome_dir = env.add_scope("app.slice", "app-google\\x2dchrome-300.scope", &[300, 301]);
        let code_dir = env.add_scope("app.slice", "app-code-400.scope", &[400]);
        let idx_dir = env.add_scope("background.slice", "tracker-miner-fs.service", &[500]);
        let custom_dir = env.add_scope("app.slice", "app-my-custom-tool-600.scope", &[600]);

        let freezer = env.freezer(100, vec![], vec![]);
        assert!(freezer.is_available());

        let games: BTreeSet<u32> = [201].into_iter().collect();
        {
            let (guard, rep) = freezer.freeze_with_guard(&games);
            assert_eq!(rep.frozen_cgroups.len(), 3);
            assert_eq!(rep.frozen_pids, 4);
            assert!(guard.is_active());
            assert_eq!(read_freeze_file_state(&chrome_dir.join("cgroup.freeze")), Some(1));
            assert_eq!(read_freeze_file_state(&code_dir.join("cgroup.freeze")), Some(1));
            assert_eq!(read_freeze_file_state(&idx_dir.join("cgroup.freeze")), Some(1));
            assert_eq!(read_freeze_file_state(&custom_dir.join("cgroup.freeze")), Some(0));

            // Persistent ledger exists and records all 3 frozen cgroups
            assert!(env.ledger_path.exists());
            let st = freezer.status(true);
            assert!(st.active);
            assert_eq!(st.frozen_count, 3);
            assert_eq!(st.frozen_pids, 4);
        }
        // Guard dropped -> ALL 3 automatically thawed and ledger removed!
        assert_eq!(read_freeze_file_state(&chrome_dir.join("cgroup.freeze")), Some(0));
        assert_eq!(read_freeze_file_state(&code_dir.join("cgroup.freeze")), Some(0));
        assert_eq!(read_freeze_file_state(&idx_dir.join("cgroup.freeze")), Some(0));
        assert!(!env.ledger_path.exists());
        assert!(!freezer.status(true).active);
    }

    #[test]
    fn ironclad_denylist_protects_critical_services_game_tree_and_self() {
        let env = FakeCgroupEnv::new("denylist");
        env.add_proc(1, 0, 1, "systemd", "/sbin/init");
        env.add_proc(50, 1, 50, "bash", "/bin/bash");
        env.add_proc(100, 50, 100, "nfua-gamemode", "nfua-gamemode"); // own_pid

        // Critical desktop/audio/session/steam processes
        let critical: &[(u32, &str, &str)] = &[
            (1001, "nfua-wm", "app-nfua\\x2dwm.scope"),
            (1002, "nfua-shell-bin", "app-nfua\\x2dshell.scope"),
            (1003, "nfua-sessiond", "app-nfua\\x2dsessiond.scope"),
            (1004, "nfua-helperd", "app-nfua\\x2dhelperd.scope"),
            (1005, "nfua-sched", "app-nfua\\x2dsched.scope"),
            (1006, "nfua-power", "app-nfua\\x2dpower.scope"),
            (1007, "nfua-keybinder", "app-nfua\\x2dkeybinder.scope"),
            (1008, "nfua-polkit", "app-nfua\\x2dpolkit.scope"),
            (1009, "nfua-audio", "app-nfua\\x2daudio.scope"),
            (1010, "nfua-overlay", "app-nfua\\x2doverlay.scope"),
            (1011, "nfua-hud", "app-nfua\\x2dhud.scope"),
            (1012, "nfua-taskmgr", "app-nfua\\x2dtaskmgr.scope"),
            (1013, "Xorg", "app-xorg.scope"),
            (1014, "dbus-daemon", "app-dbus.scope"),
            (1015, "pipewire", "app-pipewire.scope"),
            (1016, "wireplumber", "app-wireplumber.scope"),
            (1017, "pulseaudio", "app-pulseaudio.scope"),
            (1018, "systemd", "app-systemd.scope"),
            (1019, "ssh-agent", "app-ssh.scope"),
            (1020, "polkitd", "app-polkit.scope"),
            (1021, "steam", "app-steam.scope"),
            (1022, "gamescope", "app-gamescope.scope"),
            (1023, "gamemoded", "app-gamemoded.scope"),
        ];
        let mut scope_dirs = Vec::new();
        for &(pid, comm, scope) in critical {
            env.add_proc(pid, 1, pid, comm, comm);
            // Even if someone tried to opt-in via allowlist, ironclad denylist MUST WIN!
            scope_dirs.push(env.add_scope("app.slice", scope, &[pid]));
        }

        // Game ancestor + game PID + game child + same-PGID sibling inside a browser-named scope!
        env.add_proc(2000, 1, 2000, "launcher-wrap", "launcher-wrap");
        env.add_proc(2001, 2000, 2050, "coolgame.exe", "coolgame.exe");
        env.add_proc(2002, 2001, 2050, "chrome", "chrome"); // child of game disguised as chrome
        env.add_proc(2003, 1, 2050, "firefox", "firefox");  // same pgid as game
        let game_anc_scope = env.add_scope("app.slice", "app-chrome-anc.scope", &[2000]);
        let game_kid_scope = env.add_scope("app.slice", "app-chrome-kid.scope", &[2002]);
        let game_pgid_scope = env.add_scope("app.slice", "app-firefox-pgid.scope", &[2003]);
        // Own ancestor (pid 50) inside a browser-named scope
        let own_anc_scope = env.add_scope("app.slice", "app-chrome-ownanc.scope", &[50]);
        // Scope with an unreadable / missing PID in /proc -> fail closed!
        let ghost_scope = env.add_scope("app.slice", "app-chrome-ghost.scope", &[99999]);
        // Scope with a browser PID + a hidden pipewire PID in a child sub-cgroup -> DENY!
        env.add_proc(3000, 1, 3000, "chrome", "chrome");
        env.add_proc(3001, 1, 3001, "pipewire-pulse", "pipewire-pulse");
        let mixed_scope = env.add_scope("app.slice", "app-chrome-mixed.scope", &[3000]);
        let sub_cg = mixed_scope.join("sub");
        fs::create_dir_all(&sub_cg).unwrap();
        fs::write(sub_cg.join("cgroup.procs"), "3001\n").unwrap();

        // Allowlist tries to force-freeze critical names — denylist MUST override!
        let freezer = env.freezer(
            100,
            vec!["nfua-wm".into(), "pipewire".into(), "steam".into(), "xorg".into()],
            vec![],
        );
        let games: BTreeSet<u32> = [2001].into_iter().collect();
        let rep = freezer.freeze_for_games(&games);
        assert_eq!(rep.frozen_cgroups.len(), 0, "NO protected scope may ever be frozen: {rep:?}");
        assert!(rep.skipped_denied >= critical.len() + 6);

        for d in scope_dirs
            .iter()
            .chain([
                &game_anc_scope,
                &game_kid_scope,
                &game_pgid_scope,
                &own_anc_scope,
                &ghost_scope,
                &mixed_scope,
            ])
        {
            assert_eq!(
                read_freeze_file_state(&d.join("cgroup.freeze")),
                Some(0),
                "scope {} must stay thawed",
                d.display()
            );
        }
    }

    #[test]
    fn startup_reconciliation_thaws_leftover_frozen_cgroups_after_crash() {
        let env = FakeCgroupEnv::new("reconcile");
        env.add_proc(1, 0, 1, "systemd", "/sbin/init");
        env.add_proc(100, 1, 100, "nfua-gamemode", "nfua-gamemode");
        env.add_proc(200, 1, 200, "game.exe", "game.exe");
        env.add_proc(300, 1, 300, "firefox", "/usr/bin/firefox");

        let ff_dir = env.add_scope("app.slice", "app-firefox-300.scope", &[300]);
        let freezer = env.freezer(100, vec![], vec![]);
        let games: BTreeSet<u32> = [200].into_iter().collect();

        // Simulate freeze without dropping a guard (like SIGKILL crash).
        let rep = freezer.freeze_for_games(&games);
        assert_eq!(rep.frozen_cgroups.len(), 1);
        assert_eq!(read_freeze_file_state(&ff_dir.join("cgroup.freeze")), Some(1));
        assert!(env.ledger_path.exists());

        // Also inject a stale gone-cgroup entry into the ledger to test cleanup.
        let mut ledger = freezer.read_ledger();
        ledger.entries.push(FrozenEntry {
            cgroup_rel_path: "user.slice/user-1000.slice/user@1000.service/app.slice/gone.scope"
                .to_string(),
            scope_name: "gone.scope".to_string(),
            category: "browser".to_string(),
            frozen_at: 1.0,
            pids: vec![8888],
        });
        freezer.write_ledger(&ledger).unwrap();

        // New process starts up and runs startup reconciliation.
        let new_freezer = env.freezer(999, vec![], vec![]);
        let thaw = new_freezer.reconcile_stale_ledger();
        assert_eq!(thaw.thawed_cgroups.len(), 1);
        assert_eq!(thaw.gone_cgroups.len(), 1);
        assert!(thaw.failed_cgroups.is_empty());
        assert_eq!(read_freeze_file_state(&ff_dir.join("cgroup.freeze")), Some(0));
        assert!(!env.ledger_path.exists());
    }

    #[test]
    fn explicit_opt_in_allowlist_and_extra_denylist_work() {
        let env = FakeCgroupEnv::new("opt-in");
        env.add_proc(1, 0, 1, "systemd", "/sbin/init");
        env.add_proc(100, 1, 100, "nfua-gamemode", "nfua-gamemode");
        env.add_proc(200, 1, 200, "game.exe", "game.exe");
        env.add_proc(300, 1, 300, "custom-sync", "/usr/bin/custom-sync");
        env.add_proc(400, 1, 400, "firefox", "/usr/bin/firefox");

        let custom_dir = env.add_scope("app.slice", "app-custom-sync-300.scope", &[300]);
        let ff_dir = env.add_scope("app.slice", "app-firefox-400.scope", &[400]);

        let freezer = env.freezer(100, vec!["custom-sync".into()], vec!["firefox".into()]);
        let games: BTreeSet<u32> = [200].into_iter().collect();
        let (mut guard, rep) = freezer.freeze_with_guard(&games);
        assert_eq!(rep.frozen_cgroups.len(), 1);
        assert_eq!(read_freeze_file_state(&custom_dir.join("cgroup.freeze")), Some(1));
        assert_eq!(read_freeze_file_state(&ff_dir.join("cgroup.freeze")), Some(0));

        let tr = guard.thaw_now();
        assert_eq!(tr.thawed_cgroups.len(), 1);
        assert!(!guard.is_active());
        assert_eq!(read_freeze_file_state(&custom_dir.join("cgroup.freeze")), Some(0));
    }

    #[test]
    fn systemd_unit_unescaping_catches_hex_escaped_denylist_names() {
        assert_eq!(
            unescape_systemd_unit("app-nfua\\x2dshell-1234.scope"),
            "app-nfua-shell-1234.scope"
        );
        let toks = extract_scope_tokens("app-nfua\\x2dshell-1234.scope");
        assert!(toks.iter().any(|t| is_denied_name(t, &[])));
    }

    #[test]
    fn cg01_post_freeze_reverify_rolls_back_thaw_when_protected_pid_joins() {
        let env = FakeCgroupEnv::new("cg01");
        env.add_proc(1, 0, 1, "systemd", "/sbin/init");
        env.add_proc(100, 1, 100, "nfua-gamemode", "nfua-gamemode");
        env.add_proc(200, 1, 200, "game.exe", "game.exe");
        env.add_proc(300, 1, 300, "chrome", "/opt/google/chrome/chrome");
        env.add_proc(1009, 1, 1009, "pipewire", "/usr/bin/pipewire");

        let chrome_dir = env.add_scope("app.slice", "app-chrome-300.scope", &[300]);
        let freezer = env.freezer(100, vec![], vec![]);
        let games: BTreeSet<u32> = [200].into_iter().collect();

        // Simulate a protected process joining the scope right after "1\n" is written.
        let rep = freezer.freeze_for_games_with_post_write_hook(&games, &|scope_dir| {
            fs::write(scope_dir.join("cgroup.procs"), "300\n1009\n").unwrap();
        });

        assert!(rep.frozen_cgroups.is_empty(), "scope must be rolled back: {rep:?}");
        assert!(rep.skipped_denied >= 1);
        assert_eq!(
            read_freeze_file_state(&chrome_dir.join("cgroup.freeze")),
            Some(0),
            "post-freeze rollback MUST thaw cgroup.freeze back to 0"
        );
        assert!(
            !env.ledger_path.exists(),
            "rolled-back scope must not remain in WAL ledger"
        );
    }

    #[test]
    fn cg02_unreadable_child_cgroup_fails_closed() {
        use std::os::unix::fs::PermissionsExt;

        let env = FakeCgroupEnv::new("cg02");
        env.add_proc(1, 0, 1, "systemd", "/sbin/init");
        env.add_proc(100, 1, 100, "nfua-gamemode", "nfua-gamemode");
        env.add_proc(200, 1, 200, "game.exe", "game.exe");
        env.add_proc(300, 1, 300, "chrome", "/opt/google/chrome/chrome");

        let chrome_dir = env.add_scope("app.slice", "app-chrome-300.scope", &[300]);
        let sub_dir = chrome_dir.join("unreadable_sub");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(sub_dir.join("cgroup.procs"), "300\n").unwrap();
        fs::set_permissions(&sub_dir, fs::Permissions::from_mode(0o000)).unwrap();

        let freezer = env.freezer(100, vec![], vec![]);
        let games: BTreeSet<u32> = [200].into_iter().collect();
        let rep = freezer.freeze_for_games(&games);

        // Restore permissions before assertions / Drop cleanup.
        let _ = fs::set_permissions(&sub_dir, fs::Permissions::from_mode(0o755));

        if unsafe { libc::geteuid() } != 0 {
            assert!(
                rep.frozen_cgroups.is_empty(),
                "unreadable sub-cgroup must fail closed: {rep:?}"
            );
            assert!(rep.skipped_denied >= 1);
            assert_eq!(read_freeze_file_state(&chrome_dir.join("cgroup.freeze")), Some(0));
        }
    }

    #[test]
    fn cg03_missing_game_or_ancestor_metadata_aborts_freeze() {
        let env = FakeCgroupEnv::new("cg03");
        env.add_proc(1, 0, 1, "systemd", "/sbin/init");
        env.add_proc(100, 1, 100, "nfua-gamemode", "nfua-gamemode");
        env.add_proc(300, 1, 300, "chrome", "/opt/google/chrome/chrome");
        let chrome_dir = env.add_scope("app.slice", "app-chrome-300.scope", &[300]);

        let freezer = env.freezer(100, vec![], vec![]);
        // 1. Game PID 201 completely absent from proc_root
        let rep1 = freezer.freeze_for_games(&[201].into_iter().collect());
        assert!(rep1.frozen_cgroups.is_empty());
        assert_eq!(read_freeze_file_state(&chrome_dir.join("cgroup.freeze")), Some(0));

        // 2. Game PID 201 present, but its parent 200 is missing from proc_root (incomplete ancestor graph)
        env.add_proc(201, 200, 201, "game.exe", "game.exe");
        let rep2 = freezer.freeze_for_games(&[201].into_iter().collect());
        assert!(rep2.frozen_cgroups.is_empty());
        assert_eq!(read_freeze_file_state(&chrome_dir.join("cgroup.freeze")), Some(0));
    }

    #[test]
    fn cg04_state_recheck_aborts_freeze_before_writing_one() {
        let env = FakeCgroupEnv::new("cg04");
        env.add_proc(1, 0, 1, "systemd", "/sbin/init");
        env.add_proc(100, 1, 100, "nfua-gamemode", "nfua-gamemode");
        env.add_proc(200, 1, 200, "game.exe", "game.exe");
        env.add_proc(300, 1, 300, "chrome", "/opt/google/chrome/chrome");
        let chrome_dir = env.add_scope("app.slice", "app-chrome-300.scope", &[300]);

        let freezer = env.freezer(100, vec![], vec![]);
        let games: BTreeSet<u32> = [200].into_iter().collect();
        let mut calls = 0usize;
        // First 2 checks pass (entry + loop start), 3rd check (right before write "1") simulates concurrent off/disable.
        let rep = freezer.freeze_for_games_if(&games, || {
            calls += 1;
            calls <= 2
        });

        assert!(rep.frozen_cgroups.is_empty());
        assert_eq!(read_freeze_file_state(&chrome_dir.join("cgroup.freeze")), Some(0));
        assert!(!env.ledger_path.exists());
    }

    #[test]
    fn cg05_wal_durability_failure_blocks_freeze_and_cleans_tmp() {
        use std::os::unix::fs::PermissionsExt;

        let env = FakeCgroupEnv::new("cg05");
        env.add_proc(1, 0, 1, "systemd", "/sbin/init");
        env.add_proc(100, 1, 100, "nfua-gamemode", "nfua-gamemode");
        env.add_proc(200, 1, 200, "game.exe", "game.exe");
        env.add_proc(300, 1, 300, "chrome", "/opt/google/chrome/chrome");
        let chrome_dir = env.add_scope("app.slice", "app-chrome-300.scope", &[300]);

        // Make ledger_path an existing directory so atomic rename fails with EISDIR.
        fs::create_dir_all(&env.ledger_path).unwrap();
        let freezer = env.freezer(100, vec![], vec![]);
        let games: BTreeSet<u32> = [200].into_iter().collect();
        let rep = freezer.freeze_for_games(&games);

        assert!(rep.frozen_cgroups.is_empty());
        assert!(rep.failed_writes >= 1);
        assert_eq!(
            read_freeze_file_state(&chrome_dir.join("cgroup.freeze")),
            Some(0),
            "cgroup.freeze = 1 MUST NEVER run if WAL durability fails"
        );
        // No leftover .tmp.* files in runtime dir.
        let leftover_tmp = fs::read_dir(env.root.join("runtime"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
        assert!(!leftover_tmp);

        // Also test write_atomic_fsync directly on a read-only parent dir.
        let ro_dir = env.root.join("ro_dir");
        fs::create_dir_all(&ro_dir).unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let res = sys::write_atomic_fsync(&ro_dir.join("wal.json"), b"{}");
        let _ = fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755));
        if unsafe { libc::geteuid() } != 0 {
            assert!(res.is_err());
        }
    }

    #[test]
    fn cg06_non_enoent_error_retains_wal_entry_for_recovery() {
        use std::os::unix::fs::PermissionsExt;

        let env = FakeCgroupEnv::new("cg06");
        env.add_proc(1, 0, 1, "systemd", "/sbin/init");
        env.add_proc(100, 1, 100, "nfua-gamemode", "nfua-gamemode");
        env.add_proc(200, 1, 200, "game.exe", "game.exe");
        env.add_proc(300, 1, 300, "firefox", "/usr/bin/firefox");
        let ff_dir = env.add_scope("app.slice", "app-firefox-300.scope", &[300]);

        let freezer = env.freezer(100, vec![], vec![]);
        let games: BTreeSet<u32> = [200].into_iter().collect();
        let rep = freezer.freeze_for_games(&games);
        assert_eq!(rep.frozen_cgroups.len(), 1);
        assert_eq!(read_freeze_file_state(&ff_dir.join("cgroup.freeze")), Some(1));

        // Simulate transient EACCES/unreadable scope dir during reconcile/thaw.
        fs::set_permissions(&ff_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let thaw_err = freezer.reconcile_stale_ledger();
        let _ = fs::set_permissions(&ff_dir, fs::Permissions::from_mode(0o755));

        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(thaw_err.failed_cgroups.len(), 1);
            assert!(thaw_err.gone_cgroups.is_empty());
            assert!(env.ledger_path.exists(), "WAL entry MUST be retained on non-ENOENT error");
            assert_eq!(freezer.read_ledger().entries.len(), 1);

            // Once accessible again, reconciliation thaws and cleans up the WAL.
            let thaw_ok = freezer.reconcile_stale_ledger();
            assert_eq!(thaw_ok.thawed_cgroups.len(), 1);
            assert_eq!(read_freeze_file_state(&ff_dir.join("cgroup.freeze")), Some(0));
            assert!(!env.ledger_path.exists());
        }
    }
}
