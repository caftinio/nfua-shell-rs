//! 1-Click Disposable Sandbox Boot (Ephemeral Btrfs Session).
//!
//! Creates a writable Btrfs snapshot of `@` (`@sandbox-YYYYMMDD-HHMMSS`) paired with a
//! one-shot GRUB next-boot entry (`grub-reboot` / `next_entry` only — NEVER modifying
//! `GRUB_DEFAULT` or the permanent default boot entry). Rebooting enters the disposable
//! sandbox; the NEXT reboot returns cleanly to the untouched real `@` root and auto-reaps
//! stale `@sandbox-*` snapshots.
//!
//! **Ironclad safety guarantees:**
//! - Zero `unsafe`, zero `unwrap()`/`expect()` in production code.
//! - Zero real `sudo`, `btrfs`, or `/boot` mutations in tests (`FakeRootBackend`).
//! - Strict `@sandbox-YYYYMMDD-HHMMSS[-NNN]` prefix validation (never deletes `@`, `@home`,
//!   or any path-traversal / non-sandbox subvolume).
//! - Atomic `O_NOFOLLOW` + `O_CLOEXEC` + `sync_all()` + `rename()` state/config writes.
//! - Automatic snapshot rollback if writing the one-shot GRUB boot entry fails.
//! - Triple-confirmation safeguard (red warning + backup acknowledgment + typed name)
//!   before promoting a sandbox over `@` (archiving real `@` as `@pre-sandbox-*`).

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths as common_paths;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::data::{self, Ctx};
use crate::names;

/// Required prefix for every disposable sandbox Btrfs subvolume.
pub const SANDBOX_PREFIX: &str = "@sandbox-";
/// Required prefix for archived `@` backups created before promoting a sandbox.
pub const ARCHIVE_PREFIX: &str = "@pre-sandbox-";
/// Atomic state file recording pending sandbox boots and snapshots queued for reaping.
pub const SANDBOX_STATE_FILE: &str = "/var/lib/nfua-restore/sandbox-boot.json";
/// Dedicated GRUB drop-in for one-shot disposable sandbox entries (never touches `GRUB_DEFAULT`).
pub const SANDBOX_GRUB_CFG: &str = "/boot/grub/45_nfua_sandbox.cfg";
/// GRUB environment block (`next_entry` only; `saved_entry` / permanent default stays untouched).
pub const SANDBOX_GRUB_ENV: &str = "/boot/grub/grubenv";
/// Menu entry prefix passed to `grub-reboot` (`next_entry`).
pub const SANDBOX_GRUB_ENTRY_PREFIX: &str = "NFUA Disposable Sandbox - ";

/// Protected core subvolumes that may NEVER be treated as disposable sandboxes or deleted.
pub const PROTECTED_SUBVOLUMES: &[&str] = &[
    "@",
    "@home",
    "@var",
    "@log",
    "@cache",
    "@swap",
    "@snapshots",
    "@root",
];

const MAX_STATE_BYTES: u64 = 1024 * 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Typed error for disposable sandbox boot operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxError {
    /// Invalid or forbidden subvolume/entry name (e.g. `@`, `@home`, `../`).
    InvalidName(String),
    /// Operation refused by safety/automation/filesystem gate.
    Refused(String),
    /// Not running on a Btrfs `@` root (or wrong session state).
    Unsupported(String),
    /// Symlink or unsafe path encountered while opening/writing state.
    UnsafePath(String),
    /// Filesystem or serialization error.
    Io(String),
    /// Underlying snapshot or boot-entry operation failed (with rollback status).
    Backend(String),
}

impl std::fmt::Display for SandboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName(m)
            | Self::Refused(m)
            | Self::Unsupported(m)
            | Self::UnsafePath(m)
            | Self::Io(m)
            | Self::Backend(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for SandboxError {}

/// Validate a disposable sandbox subvolume name strictly:
/// must match `^@sandbox-\d{8}-\d{6}(-\d{1,3})?$` and never match a protected subvolume or path.
pub fn validate_sandbox_name(name: &str) -> Result<String, SandboxError> {
    if name.is_empty() || name != name.trim() {
        return Err(SandboxError::InvalidName(
            "sandbox name must not be empty or have surrounding whitespace".into(),
        ));
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") || name.contains('\0') {
        return Err(SandboxError::InvalidName(format!(
            "sandbox name contains forbidden path characters: '{name}'"
        )));
    }
    if PROTECTED_SUBVOLUMES.contains(&name) {
        return Err(SandboxError::InvalidName(format!(
            "refusing protected subvolume '{name}'"
        )));
    }
    let Some(rest) = name.strip_prefix(SANDBOX_PREFIX) else {
        return Err(SandboxError::InvalidName(format!(
            "sandbox name must start with '{SANDBOX_PREFIX}': '{name}'"
        )));
    };
    if !names::is_valid_id(rest) {
        return Err(SandboxError::InvalidName(format!(
            "sandbox timestamp suffix is invalid: '{name}'"
        )));
    }
    Ok(name.to_string())
}

/// Validate an archive name (`@pre-sandbox-YYYYMMDD-HHMMSS[-NNN]`) used when preserving `@`.
pub fn validate_archive_name(name: &str) -> Result<String, SandboxError> {
    if name.contains('/') || name.contains('\\') || name.contains("..") || name.contains('\0') {
        return Err(SandboxError::InvalidName(format!(
            "archive name contains forbidden characters: '{name}'"
        )));
    }
    let Some(rest) = name.strip_prefix(ARCHIVE_PREFIX) else {
        return Err(SandboxError::InvalidName(format!(
            "archive name must start with '{ARCHIVE_PREFIX}': '{name}'"
        )));
    };
    if !names::is_valid_id(rest) {
        return Err(SandboxError::InvalidName(format!(
            "archive timestamp suffix is invalid: '{name}'"
        )));
    }
    Ok(name.to_string())
}

/// Convert Unix seconds to `(year, month, day, hour, minute, second)` in UTC without `unsafe`.
/// Uses Howard Hinnant's civil-from-days algorithm.
fn civil_from_unix(unix_secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let secs_of_day = (unix_secs % 86_400) as u32;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = (unix_secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32, hour, minute, second)
}

/// Format a deterministic `@sandbox-YYYYMMDD-HHMMSS[-N]` name from Unix seconds.
pub fn generate_sandbox_name(unix_secs: u64, disambiguator: Option<u32>) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(unix_secs);
    match disambiguator {
        Some(n) if n <= 999 => {
            format!("{SANDBOX_PREFIX}{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}-{n}")
        }
        _ => format!("{SANDBOX_PREFIX}{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}"),
    }
}

/// Format an archive backup subvolume name (`@pre-sandbox-YYYYMMDD-HHMMSS[-N]`) for `@`.
pub fn generate_archive_name(unix_secs: u64) -> String {
    generate_archive_name_with(unix_secs, None)
}

/// Format an archive backup subvolume name with an optional disambiguator suffix (`-1`..`-999`).
pub fn generate_archive_name_with(unix_secs: u64, disambiguator: Option<u32>) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(unix_secs);
    match disambiguator {
        Some(n) if n <= 999 => {
            format!("{ARCHIVE_PREFIX}{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}-{n}")
        }
        _ => format!("{ARCHIVE_PREFIX}{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}"),
    }
}

/// Current Unix epoch seconds (safe fallback to `0`).
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Build the GRUB menu title for a disposable sandbox subvolume.
pub fn grub_entry_title(sandbox_name: &str) -> String {
    format!("{SANDBOX_GRUB_ENTRY_PREFIX}{sandbox_name}")
}

/// Parse `/proc/mounts` text for the `/` mount's Btrfs `subvol=` option and return a validated
/// `@sandbox-*` subvolume name if the root filesystem is a disposable sandbox session.
/// Decodes kernel octal escapes (`\040`, `\011`, `\134`, ...) on both mount point and `subvol=`.
pub fn parse_proc_mounts_sandbox(mounts_text: &str) -> Option<String> {
    for line in mounts_text.lines() {
        let mut fields = line.split_whitespace();
        let _dev = fields.next()?;
        let Some(raw_target) = fields.next() else { continue };
        let Some(fs_type) = fields.next() else { continue };
        let Some(opts) = fields.next() else { continue };
        if data::decode_octal_escapes(raw_target) != "/" || fs_type != "btrfs" {
            continue;
        }
        for opt in opts.split(',') {
            if let Some(raw_sub) = opt.strip_prefix("subvol=") {
                let decoded = data::decode_octal_escapes(raw_sub);
                let clean = decoded.trim_start_matches('/');
                if let Ok(valid) = validate_sandbox_name(clean) {
                    return Some(valid);
                }
            }
        }
    }
    None
}

/// Detect whether the current session (`ctx.proc_dir`) is running inside a disposable
/// `@sandbox-*` Btrfs subvolume by reading `/proc/mounts` (`subvol=`) with `/proc/self/mountinfo`
/// fallback.
pub fn detect_active_sandbox(ctx: &Ctx) -> Option<String> {
    let mounts_path = Path::new(&ctx.proc_dir).join("mounts");
    let mounts_text = ctx.read_text(&mounts_path);
    if !mounts_text.is_empty() {
        if let Some(found) = parse_proc_mounts_sandbox(&mounts_text) {
            return Some(found);
        }
    }
    let (fs_type, sub, _dev) = ctx.mountinfo_root();
    if fs_type == "btrfs" {
        let decoded = data::decode_octal_escapes(&sub);
        let clean = decoded.trim_start_matches('/');
        if let Ok(valid) = validate_sandbox_name(clean) {
            return Some(valid);
        }
    }
    None
}

/// True when the running root filesystem (`/proc/mounts` `subvol=`) is a disposable `@sandbox-*`
/// Btrfs snapshot.
pub fn is_in_sandbox_session(ctx: &Ctx) -> bool {
    detect_active_sandbox(ctx).is_some()
}

/// True when the running root filesystem is strictly verified to be a normal Btrfs `@` root
/// (never an active sandbox, overlay trial, or unknown subvolume).
pub fn is_verified_normal_at_root(ctx: &Ctx) -> bool {
    if is_in_sandbox_session(ctx) {
        return false;
    }
    let (fs_type, sub, _dev) = ctx.mountinfo_root();
    if fs_type == "btrfs" && sub == "/@" {
        return true;
    }
    let mounts_text = ctx.read_text(&Path::new(&ctx.proc_dir).join("mounts"));
    for line in mounts_text.lines() {
        let mut fields = line.split_whitespace();
        let Some(_dev) = fields.next() else { continue };
        let Some(raw_target) = fields.next() else { continue };
        let Some(fs) = fields.next() else { continue };
        let Some(opts) = fields.next() else { continue };
        if data::decode_octal_escapes(raw_target) == "/"
            && fs == "btrfs"
            && opts.split(',').any(|o| {
                o.strip_prefix("subvol=").is_some_and(|raw_sub| {
                    let dec = data::decode_octal_escapes(raw_sub);
                    dec.trim_start_matches('/') == "@"
                })
            })
        {
            return true;
        }
    }
    false
}

/// True when the system is eligible to launch a 1-Click Disposable Sandbox Boot:
/// Btrfs root mounted on `/@` and NOT already inside a disposable sandbox session.
pub fn can_launch_sandbox(ctx: &Ctx) -> bool {
    is_verified_normal_at_root(ctx)
}

/// Persisted state in `/var/lib/nfua-restore/sandbox-boot.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxState {
    #[serde(default)]
    pub pending_sandbox: Option<String>,
    #[serde(default)]
    pub oneshot_entry: Option<String>,
    #[serde(default)]
    pub created_unix: Option<u64>,
    #[serde(default)]
    pub pending_reap: Vec<String>,
    #[serde(default = "default_true")]
    pub default_boot_preserved: bool,
    #[serde(default)]
    pub last_promoted_archive: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Reject any `..` traversal or existing symlink along ancestor directories (and optionally `path`).
fn ensure_no_symlink_ancestors(path: &Path, check_leaf: bool) -> Result<(), SandboxError> {
    let mut cur = PathBuf::new();
    let mut comps = path.components().peekable();
    while let Some(comp) = comps.next() {
        let is_last = comps.peek().is_none();
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(SandboxError::UnsafePath(format!(
                    "refusing parent traversal in path: {}",
                    path.display()
                )));
            }
            Component::Normal(seg) => {
                cur.push(seg);
                if is_last && !check_leaf {
                    continue;
                }
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(SandboxError::UnsafePath(format!(
                                "refusing symlink path component: {}",
                                cur.display()
                            )));
                        }
                        if !is_last && !meta.file_type().is_dir() {
                            return Err(SandboxError::UnsafePath(format!(
                                "ancestor path component is not a directory: {}",
                                cur.display()
                            )));
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(SandboxError::Io(format!(
                            "cannot stat path component {}: {e}",
                            cur.display()
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Open an existing directory with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`.
fn open_dir_nofollow(dir: &Path) -> Result<File, SandboxError> {
    ensure_no_symlink_ancestors(dir, true)?;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)
        .map_err(|e| {
            if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
                SandboxError::UnsafePath(format!(
                    "refusing symlink or non-directory: {}",
                    dir.display()
                ))
            } else {
                SandboxError::Io(format!("cannot open directory {}: {e}", dir.display()))
            }
        })
}

/// Create missing directories step-by-step without traversing symlinks, then open the final
/// directory with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`.
fn create_dirs_nofollow(dir: &Path) -> Result<File, SandboxError> {
    ensure_no_symlink_ancestors(dir, true)?;
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(SandboxError::UnsafePath(format!(
                    "refusing parent traversal in directory: {}",
                    dir.display()
                )));
            }
            Component::Normal(seg) => {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                            return Err(SandboxError::UnsafePath(format!(
                                "refusing non-directory or symlink component: {}",
                                cur.display()
                            )));
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        match fs::create_dir(&cur) {
                            Ok(()) => {}
                            Err(ce) if ce.kind() == io::ErrorKind::AlreadyExists => {
                                let meta = fs::symlink_metadata(&cur)
                                    .map_err(|se| SandboxError::Io(se.to_string()))?;
                                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                                    return Err(SandboxError::UnsafePath(format!(
                                        "refusing non-directory or symlink component: {}",
                                        cur.display()
                                    )));
                                }
                            }
                            Err(ce) => {
                                return Err(SandboxError::Io(format!(
                                    "cannot create directory {}: {ce}",
                                    cur.display()
                                )));
                            }
                        }
                    }
                    Err(e) => {
                        return Err(SandboxError::Io(format!(
                            "cannot stat directory {}: {e}",
                            cur.display()
                        )));
                    }
                }
            }
        }
    }
    open_dir_nofollow(dir)
}

/// Atomic, fail-closed file write using `O_NOFOLLOW | O_CLOEXEC`, `sync_all()` on both file and
/// parent directory fd, and `rename()`.
pub fn atomic_write_nofollow(path: &Path, bytes: &[u8]) -> Result<(), SandboxError> {
    ensure_no_symlink_ancestors(path, true)?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || meta.file_type().is_dir() {
            return Err(SandboxError::UnsafePath(format!(
                "refusing symlink or directory target: {}",
                path.display()
            )));
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| SandboxError::UnsafePath("target path has no parent directory".into()))?;
    let parent_dir = create_dirs_nofollow(parent)?;
    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| SandboxError::UnsafePath("target file name is invalid UTF-8".into()))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{base}.tmp.{}.{seq}", std::process::id()));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp_path)
        .map_err(|e| SandboxError::Io(format!("cannot create temp file: {e}")))?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SandboxError::Io(format!("cannot write temp file: {e}")));
    }
    drop(file);
    ensure_no_symlink_ancestors(path, true)?;
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SandboxError::Io(format!("cannot replace target file: {e}")));
    }
    parent_dir
        .sync_all()
        .map_err(|e| SandboxError::Io(format!("cannot sync parent directory: {e}")))?;
    Ok(())
}

/// Read `SandboxState` using `O_NOFOLLOW | O_CLOEXEC` (rejecting symlink ancestors too) with a 1 MiB size cap.
pub fn read_state_nofollow(path: &Path) -> Result<SandboxState, SandboxError> {
    ensure_no_symlink_ancestors(path, true)?;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(SandboxState::default()),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(SandboxError::UnsafePath(format!(
                "refusing symlink state file: {}",
                path.display()
            )));
        }
        Err(e) => {
            return Err(SandboxError::Io(format!("cannot open state file: {e}")));
        }
    };
    let meta = file
        .metadata()
        .map_err(|e| SandboxError::Io(format!("cannot stat state file: {e}")))?;
    if !meta.file_type().is_file() {
        return Err(SandboxError::UnsafePath(format!(
            "state path is not a regular file: {}",
            path.display()
        )));
    }
    if meta.len() > MAX_STATE_BYTES {
        return Err(SandboxError::UnsafePath(
            "sandbox state file exceeds 1 MiB safety limit".into(),
        ));
    }
    let mut raw = String::new();
    let mut limited = file.take(MAX_STATE_BYTES);
    limited
        .read_to_string(&mut raw)
        .map_err(|e| SandboxError::Io(format!("cannot read state file: {e}")))?;
    if raw.trim().is_empty() {
        return Ok(SandboxState::default());
    }
    serde_json::from_str(&raw)
        .map_err(|e| SandboxError::Io(format!("corrupt sandbox state JSON: {e}")))
}

/// Persist `SandboxState` atomically to `ctx.p(SANDBOX_STATE_FILE)` with `O_NOFOLLOW`.
pub fn write_state_nofollow(ctx: &Ctx, state: &SandboxState) -> Result<(), SandboxError> {
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|e| SandboxError::Io(format!("cannot encode sandbox state: {e}")))?;
    atomic_write_nofollow(&ctx.p(SANDBOX_STATE_FILE), &bytes)
}

/// Read-only status summary for CLI (`--sandbox-status` / `--status`) and GUI card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxStatus {
    pub in_sandbox: bool,
    pub active_sandbox: Option<String>,
    pub can_launch: bool,
    pub engine: String,
    pub pending_sandbox: Option<String>,
    pub pending_reap: Vec<String>,
}

impl SandboxStatus {
    pub fn inspect(ctx: &Ctx) -> Self {
        let active_sandbox = detect_active_sandbox(ctx);
        let in_sandbox = active_sandbox.is_some();
        let can_launch = can_launch_sandbox(ctx);
        let engine = if in_sandbox || can_launch {
            "btrfs".to_string()
        } else {
            data::detect_engine(ctx).0.to_string()
        };
        let state = read_state_nofollow(&ctx.p(SANDBOX_STATE_FILE)).unwrap_or_default();
        Self {
            in_sandbox,
            active_sandbox,
            can_launch,
            engine,
            pending_sandbox: state.pending_sandbox,
            pending_reap: state.pending_reap,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "in_sandbox": self.in_sandbox,
            "active_sandbox": self.active_sandbox,
            "can_launch": self.can_launch,
            "engine": self.engine,
            "pending_sandbox": self.pending_sandbox,
            "pending_reap": self.pending_reap,
        })
    }
}

/// Explicit triple-confirmation token required before promoting a disposable sandbox over `@`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromoteConfirmation {
    /// User acknowledged the red warning that promoting replaces the live `@` root.
    pub acknowledged_red_warning: bool,
    /// User confirmed personal files/backups are safe and real `@` will be archived first.
    pub confirmed_backup: bool,
    /// User typed the exact active `@sandbox-*` subvolume name to confirm intent.
    pub typed_sandbox_name: String,
}

/// Outcome of creating a 1-click disposable sandbox session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateOutcome {
    pub sandbox_name: String,
    pub oneshot_entry: String,
    pub reboot_scheduled: bool,
}

/// Outcome of discarding the active disposable sandbox session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscardOutcome {
    pub sandbox_name: String,
    pub queued_for_reap: bool,
    pub reboot_scheduled: bool,
}

/// Outcome of reaping stale `@sandbox-*` snapshots on normal `@` boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReapOutcome {
    pub deleted: Vec<String>,
    pub skipped_invalid: Vec<String>,
}

/// Outcome of promoting a disposable sandbox to become `@`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromoteOutcome {
    pub promoted_sandbox: String,
    pub archived_previous_root: String,
}

/// Pluggable backend for Btrfs snapshot & one-shot GRUB operations.
///
/// Tests ALWAYS use [`FakeRootBackend`]; zero real `sudo`, `btrfs`, or `/boot` mutations.
pub trait SandboxBackend {
    /// Create a writable Btrfs snapshot of `source_subvol` (must be `"@"`) named `sandbox_name`.
    fn create_writable_snapshot(
        &mut self,
        source_subvol: &str,
        sandbox_name: &str,
    ) -> Result<(), SandboxError>;

    /// List existing `@sandbox-*` snapshot names visible on the Btrfs top-level volume.
    fn list_sandbox_snapshots(&self) -> Result<Vec<String>, SandboxError>;

    /// True if `sandbox_name` carries valid `nfua-restore` ownership metadata.
    fn is_owned_sandbox(&self, _sandbox_name: &str) -> bool {
        false
    }

    /// True if an archive backup subvolume named `archive_name` already exists.
    fn is_archive_present(&self, _archive_name: &str) -> bool {
        false
    }

    /// Delete an existing validated `@sandbox-*` snapshot.
    fn delete_sandbox_snapshot(&mut self, sandbox_name: &str) -> Result<(), SandboxError>;

    /// Install a one-shot GRUB boot entry (`grub-reboot` / `next_entry`) for `sandbox_name`
    /// WITHOUT ever modifying the default permanent boot entry (`GRUB_DEFAULT` / `saved_entry`).
    fn write_oneshot_boot_entry(
        &mut self,
        sandbox_name: &str,
        entry_title: &str,
    ) -> Result<String, SandboxError>;

    /// Clear any pending one-shot `next_entry` without modifying the permanent default entry.
    fn clear_oneshot_boot_entry(&mut self) -> Result<(), SandboxError>;

    /// Archive current `@` to `archive_name` (`@pre-sandbox-*`) and promote `sandbox_name` to `@`.
    fn promote_sandbox(
        &mut self,
        sandbox_name: &str,
        archive_name: &str,
    ) -> Result<(), SandboxError>;

    /// Schedule a system reboot (or record it in FakeRoot).
    fn schedule_reboot(&mut self) -> Result<(), SandboxError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RollbackStage {
    Snapshot,
    BootAndSnapshot,
    StateBootAndSnapshot,
}

fn rollback_create(
    backend: &mut dyn SandboxBackend,
    ctx: &Ctx,
    prev_state: &SandboxState,
    sandbox_name: &str,
    stage: RollbackStage,
    action: &str,
    primary_err: SandboxError,
) -> SandboxError {
    let mut rb_errs = Vec::new();
    if matches!(stage, RollbackStage::StateBootAndSnapshot) {
        if let Err(e) = write_state_nofollow(ctx, prev_state) {
            rb_errs.push(format!("state restore failed: {e}"));
        }
    }
    if matches!(
        stage,
        RollbackStage::BootAndSnapshot | RollbackStage::StateBootAndSnapshot
    ) {
        if let Err(e) = backend.clear_oneshot_boot_entry() {
            rb_errs.push(format!("clear_oneshot_boot_entry failed: {e}"));
        }
    }
    if let Err(e) = backend.delete_sandbox_snapshot(sandbox_name) {
        rb_errs.push(format!("delete_sandbox_snapshot({sandbox_name}) failed: {e}"));
    }
    if rb_errs.is_empty() {
        SandboxError::Backend(format!(
            "{action} ({primary_err}); rolled back snapshot {sandbox_name}"
        ))
    } else {
        SandboxError::Backend(format!(
            "{action} ({primary_err}); rollback of {sandbox_name} also failed: {}",
            rb_errs.join("; ")
        ))
    }
}

/// Create a writable `@sandbox-YYYYMMDD-HHMMSS` snapshot of `@` and arm a one-shot `grub-reboot`
/// entry (never modifying permanent default boot). Preflights state readability and performs
/// transactional rollback on any failure.
pub fn create_sandbox_session(
    backend: &mut dyn SandboxBackend,
    ctx: &Ctx,
    now_secs: u64,
    trigger_reboot: bool,
) -> Result<CreateOutcome, SandboxError> {
    if is_in_sandbox_session(ctx) {
        return Err(SandboxError::Refused(
            "already running inside a disposable sandbox session".into(),
        ));
    }
    if !can_launch_sandbox(ctx) {
        return Err(SandboxError::Unsupported(
            "disposable sandbox boot requires a Btrfs root mounted on the @ subvolume".into(),
        ));
    }

    // Preflight state readability BEFORE creating any snapshot or arming grub-reboot.
    let prev_state = read_state_nofollow(&ctx.p(SANDBOX_STATE_FILE))?;

    let existing: BTreeSet<String> = backend.list_sandbox_snapshots()?.into_iter().collect();
    let mut candidate = generate_sandbox_name(now_secs, None);
    if existing.contains(&candidate) {
        let mut picked = None;
        for n in 1u32..=999 {
            let alt = generate_sandbox_name(now_secs, Some(n));
            if !existing.contains(&alt) {
                picked = Some(alt);
                break;
            }
        }
        candidate = picked.ok_or_else(|| {
            SandboxError::Backend("could not pick a unique sandbox snapshot name".into())
        })?;
    }
    let sandbox_name = validate_sandbox_name(&candidate)?;
    let entry_title = grub_entry_title(&sandbox_name);

    backend.create_writable_snapshot("@", &sandbox_name)?;

    let oneshot_entry = match backend.write_oneshot_boot_entry(&sandbox_name, &entry_title) {
        Ok(entry) => entry,
        Err(boot_err) => {
            return Err(rollback_create(
                backend,
                ctx,
                &prev_state,
                &sandbox_name,
                RollbackStage::Snapshot,
                "failed to arm one-shot boot entry",
                boot_err,
            ));
        }
    };

    let mut next_state = prev_state.clone();
    next_state.pending_sandbox = Some(sandbox_name.clone());
    next_state.oneshot_entry = Some(oneshot_entry.clone());
    next_state.created_unix = Some(now_secs);
    next_state.default_boot_preserved = true;
    if let Err(st_err) = write_state_nofollow(ctx, &next_state) {
        return Err(rollback_create(
            backend,
            ctx,
            &prev_state,
            &sandbox_name,
            RollbackStage::BootAndSnapshot,
            "failed to persist sandbox state",
            st_err,
        ));
    }

    if trigger_reboot {
        if let Err(rb_err) = backend.schedule_reboot() {
            return Err(rollback_create(
                backend,
                ctx,
                &prev_state,
                &sandbox_name,
                RollbackStage::StateBootAndSnapshot,
                "failed to schedule reboot",
                rb_err,
            ));
        }
    }

    Ok(CreateOutcome {
        sandbox_name,
        oneshot_entry,
        reboot_scheduled: trigger_reboot,
    })
}

/// Discard the active disposable sandbox session: clears any one-shot boot entry, queues the
/// active `@sandbox-*` snapshot for automatic reaping on the next normal `@` boot, and optionally
/// reboots back into the untouched real `@` root.
pub fn discard_and_reboot(
    backend: &mut dyn SandboxBackend,
    ctx: &Ctx,
    trigger_reboot: bool,
) -> Result<DiscardOutcome, SandboxError> {
    let Some(active) = detect_active_sandbox(ctx) else {
        return Err(SandboxError::Unsupported(
            "not currently running inside a disposable sandbox session".into(),
        ));
    };
    let sandbox_name = validate_sandbox_name(&active)?;

    let mut state = read_state_nofollow(&ctx.p(SANDBOX_STATE_FILE))?;
    backend.clear_oneshot_boot_entry()?;

    if !state.pending_reap.iter().any(|s| s == &sandbox_name) {
        state.pending_reap.push(sandbox_name.clone());
    }
    if state.pending_sandbox.as_deref() == Some(sandbox_name.as_str()) {
        state.pending_sandbox = None;
    }
    state.oneshot_entry = None;
    state.default_boot_preserved = true;
    write_state_nofollow(ctx, &state)?;

    if trigger_reboot {
        backend.schedule_reboot()?;
    }

    Ok(DiscardOutcome {
        sandbox_name,
        queued_for_reap: true,
        reboot_scheduled: trigger_reboot,
    })
}

/// Auto-reap stale `@sandbox-*` snapshots once booted back into the verified normal `@` root.
///
/// Requires verified `@` root, only reaps snapshots owned/recorded in state (and strictly
/// matching `^@sandbox-\d{8}-\d{6}(-\d{1,3})?$`), and excludes any pending or currently active
/// sandbox snapshot across all reap paths.
pub fn reap_stale_sandboxes(
    backend: &mut dyn SandboxBackend,
    ctx: &Ctx,
) -> Result<ReapOutcome, SandboxError> {
    if is_in_sandbox_session(ctx) {
        return Err(SandboxError::Refused(
            "cannot reap sandbox snapshots while booted inside a sandbox session".into(),
        ));
    }
    if !is_verified_normal_at_root(ctx) {
        return Err(SandboxError::Refused(
            "cannot reap sandbox snapshots unless root is verified on the normal Btrfs @ subvolume".into(),
        ));
    }

    let mut state = read_state_nofollow(&ctx.p(SANDBOX_STATE_FILE))?;
    let active_sandbox = detect_active_sandbox(ctx);
    let is_protected = |name: &str| {
        state.pending_sandbox.as_deref() == Some(name)
            || active_sandbox.as_deref() == Some(name)
    };

    let mut candidates = BTreeSet::new();
    let mut skipped_invalid = Vec::new();
    let mut recorded_valid = BTreeSet::new();
    let mut retained_reap = Vec::new();

    for raw in &state.pending_reap {
        match validate_sandbox_name(raw) {
            Ok(valid) => {
                if is_protected(&valid) {
                    retained_reap.push(valid);
                } else {
                    recorded_valid.insert(valid.clone());
                    candidates.insert(valid);
                }
            }
            Err(_) => skipped_invalid.push(raw.clone()),
        }
    }

    for raw in backend.list_sandbox_snapshots()? {
        match validate_sandbox_name(&raw) {
            Ok(valid) => {
                if is_protected(&valid) {
                    continue;
                }
                if recorded_valid.contains(&valid) || backend.is_owned_sandbox(&valid) {
                    candidates.insert(valid);
                } else {
                    skipped_invalid.push(raw);
                }
            }
            Err(_) => skipped_invalid.push(raw),
        }
    }

    let mut deleted = Vec::new();
    let mut remaining: BTreeSet<String> = candidates.clone();
    for name in candidates {
        let valid = validate_sandbox_name(&name)?;
        if let Err(err) = backend.delete_sandbox_snapshot(&valid) {
            // Preserve undeleted entries in pending_reap and propagate the error cleanly.
            let mut updated_reap = retained_reap;
            for rem in remaining {
                if recorded_valid.contains(&rem) && !updated_reap.contains(&rem) {
                    updated_reap.push(rem);
                }
            }
            state.pending_reap = updated_reap;
            let _ = write_state_nofollow(ctx, &state);
            return Err(err);
        }
        remaining.remove(&valid);
        deleted.push(valid);
    }

    state.pending_reap = retained_reap;
    if state.pending_sandbox.is_none() {
        backend.clear_oneshot_boot_entry()?;
        state.oneshot_entry = None;
    }
    write_state_nofollow(ctx, &state)?;

    Ok(ReapOutcome {
        deleted,
        skipped_invalid,
    })
}

/// Promote the currently running disposable sandbox to replace `@`, archiving the previous `@`
/// as `@pre-sandbox-YYYYMMDD-HHMMSS` first. Requires strict triple confirmation.
pub fn promote_sandbox(
    backend: &mut dyn SandboxBackend,
    ctx: &Ctx,
    now_secs: u64,
    confirmation: &PromoteConfirmation,
) -> Result<PromoteOutcome, SandboxError> {
    if !confirmation.acknowledged_red_warning {
        return Err(SandboxError::Refused(
            "promotion refused: red warning confirmation is required".into(),
        ));
    }
    if !confirmation.confirmed_backup {
        return Err(SandboxError::Refused(
            "promotion refused: backup warning acknowledgment is required".into(),
        ));
    }
    let Some(active) = detect_active_sandbox(ctx) else {
        return Err(SandboxError::Unsupported(
            "not currently running inside a disposable sandbox session".into(),
        ));
    };
    let sandbox_name = validate_sandbox_name(&active)?;
    if confirmation.typed_sandbox_name.trim() != sandbox_name {
        return Err(SandboxError::Refused(format!(
            "promotion refused: confirmation name '{}' does not match active sandbox '{sandbox_name}'",
            confirmation.typed_sandbox_name.trim()
        )));
    }

    // Preflight state readability before mutating subvolumes.
    let mut state = read_state_nofollow(&ctx.p(SANDBOX_STATE_FILE))?;

    let mut archive_candidate = generate_archive_name_with(now_secs, None);
    if backend.is_archive_present(&archive_candidate) {
        let mut picked = None;
        for n in 1u32..=999 {
            let alt = generate_archive_name_with(now_secs, Some(n));
            if !backend.is_archive_present(&alt) {
                picked = Some(alt);
                break;
            }
        }
        archive_candidate = picked.ok_or_else(|| {
            SandboxError::Backend("could not pick an unused @pre-sandbox archive name".into())
        })?;
    }
    let archive_name = validate_archive_name(&archive_candidate)?;

    backend.promote_sandbox(&sandbox_name, &archive_name)?;
    backend.clear_oneshot_boot_entry()?;

    state.pending_sandbox = None;
    state.oneshot_entry = None;
    state.pending_reap.retain(|s| s != &sandbox_name);
    state.last_promoted_archive = Some(archive_name.clone());
    state.default_boot_preserved = true;
    write_state_nofollow(ctx, &state)?;

    Ok(PromoteOutcome {
        promoted_sandbox: sandbox_name,
        archived_previous_root: archive_name,
    })
}

/// Resolved kernel, initrd, filesystem UUID, and kernel command line for a bootable GRUB entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrubBootTarget {
    pub kernel: String,
    pub fs_uuid: String,
    pub boot_uuid: Option<String>,
    pub boot_prefix: String,
    pub cmdline: String,
}

fn is_plain_kernel(k: &str) -> bool {
    (1..=64).contains(&k.len())
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".+_-".contains(&b))
}

fn is_valid_uuid(u: &str) -> bool {
    (1..=64).contains(&u.len()) && u.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn sanitize_grub_label(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| !matches!(c, '\'' | '"' | '\\' | '$' | '`' | '{' | '}' | ';'))
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(100)
        .collect()
}

fn sanitize_cmdline_for_sandbox(raw_cmdline: &str) -> String {
    const DENY: &[&str] = &[
        "BOOT_IMAGE=",
        "root=",
        "rootflags=",
        "initrd=",
        "nfua.snapshot",
        "nfua-restore.skip",
    ];
    let safe = |w: &str| {
        w.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._,:=/+@-".contains(&b))
    };
    let mut words: Vec<&str> = raw_cmdline
        .split_whitespace()
        .filter(|w| !DENY.iter().any(|d| w.starts_with(d)) && !matches!(*w, "ro" | "rw") && safe(w))
        .take(64)
        .collect();
    words.dedup();
    words.join(" ")
}

fn fstab_uuid_for_mount(fstab_text: &str, mount_point: &str) -> Option<String> {
    for line in fstab_text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(spec) = fields.next() else { continue };
        let Some(mp) = fields.next() else { continue };
        if mp == mount_point {
            if let Some(u) = spec.strip_prefix("UUID=") {
                if is_valid_uuid(u) {
                    return Some(u.to_string());
                }
            }
        }
    }
    None
}

impl GrubBootTarget {
    /// Discover the real bootable kernel, initrd, filesystem UUID, and cmdline from `ctx`.
    pub fn from_ctx(ctx: &Ctx, sandbox_name: &str) -> Result<Self, SandboxError> {
        let valid = validate_sandbox_name(sandbox_name)?;
        let raw_cmdline = ctx.read_text(&Path::new(&ctx.proc_dir).join("cmdline"));
        let fstab = ctx.read_text(&ctx.p("/etc/fstab"));

        let fs_uuid = raw_cmdline
            .split_whitespace()
            .find_map(|w| w.strip_prefix("root=UUID="))
            .filter(|u| is_valid_uuid(u))
            .map(ToString::to_string)
            .or_else(|| fstab_uuid_for_mount(&fstab, "/"))
            .ok_or_else(|| {
                SandboxError::Backend(
                    "could not determine root filesystem UUID for GRUB sandbox entry".into(),
                )
            })?;

        let mounts_text = ctx.read_text(&Path::new(&ctx.proc_dir).join("mounts"));
        let separate_boot = mounts_text.lines().any(|line| {
            let mut f = line.split_whitespace();
            let _dev = f.next();
            f.next()
                .is_some_and(|raw_t| data::decode_octal_escapes(raw_t) == "/boot")
        });
        let boot_uuid = if separate_boot {
            fstab_uuid_for_mount(&fstab, "/boot")
        } else {
            None
        };
        let boot_prefix = if separate_boot {
            String::new()
        } else {
            format!("/{valid}/boot")
        };

        let boot_dir = ctx.p("/boot");
        let preferred = ctx.uname_release();
        let kernel = if is_plain_kernel(&preferred)
            && boot_dir.join(format!("vmlinuz-{preferred}")).is_file()
            && boot_dir.join(format!("initrd.img-{preferred}")).is_file()
        {
            preferred
        } else {
            let mut found = Vec::new();
            if let Ok(rd) = fs::read_dir(&boot_dir) {
                for entry in rd.flatten() {
                    let Some(name) = entry.file_name().to_str().map(ToString::to_string) else {
                        continue;
                    };
                    if let Some(ver) = name.strip_prefix("vmlinuz-") {
                        if is_plain_kernel(ver)
                            && boot_dir.join(format!("initrd.img-{ver}")).is_file()
                        {
                            found.push(ver.to_string());
                        }
                    }
                }
            }
            found.sort();
            found.pop().ok_or_else(|| {
                SandboxError::Backend(
                    "no matching vmlinuz and initrd.img found in /boot for GRUB sandbox entry".into(),
                )
            })?
        };

        Ok(Self {
            kernel,
            fs_uuid,
            boot_uuid,
            boot_prefix,
            cmdline: sanitize_cmdline_for_sandbox(&raw_cmdline),
        })
    }
}

/// Render a real bootable GRUB menuentry for a one-shot disposable sandbox subvolume.
pub fn render_grub_oneshot_cfg(
    sandbox_name: &str,
    entry_title: &str,
    target: &GrubBootTarget,
) -> Result<String, SandboxError> {
    let valid = validate_sandbox_name(sandbox_name)?;
    if !is_plain_kernel(&target.kernel) {
        return Err(SandboxError::InvalidName(format!(
            "invalid kernel version for GRUB entry: '{}'",
            target.kernel
        )));
    }
    if !is_valid_uuid(&target.fs_uuid) {
        return Err(SandboxError::InvalidName(format!(
            "invalid root filesystem UUID for GRUB entry: '{}'",
            target.fs_uuid
        )));
    }
    if let Some(bu) = &target.boot_uuid {
        if !is_valid_uuid(bu) {
            return Err(SandboxError::InvalidName(format!(
                "invalid /boot filesystem UUID for GRUB entry: '{bu}'"
            )));
        }
    }
    let clean_title = sanitize_grub_label(entry_title);
    if clean_title.is_empty() {
        return Err(SandboxError::InvalidName(
            "GRUB entry title must not be empty".into(),
        ));
    }
    let search_uuid = target.boot_uuid.as_deref().unwrap_or(&target.fs_uuid);
    let extra = if target.cmdline.is_empty() {
        String::new()
    } else {
        format!(" {}", target.cmdline)
    };
    let entry_id = format!("nfua-sandbox-{}", valid.trim_start_matches('@'));
    Ok(format!(
        "# Auto-generated by nfua-restore (disposable sandbox one-shot entry)\n\
         # Permanent default boot entry (@) is NEVER modified.\n\
         menuentry '{clean_title}' --class nfua --id {entry_id} {{\n\
             insmod part_gpt\n\
             insmod btrfs\n\
             search --no-floppy --fs-uuid --set=root {search_uuid}\n\
             linux  {}/vmlinuz-{} root=UUID={} rootflags=subvol=/{valid} rw{extra}\n\
             initrd {}/initrd.img-{}\n\
         }}\n",
        target.boot_prefix, target.kernel, target.fs_uuid, target.boot_prefix, target.kernel
    ))
}

/// Safe FakeRoot backend for 100% isolated dry-run & integration testing.
///
/// Operates strictly inside `root` (a temporary directory), simulating Btrfs subvolumes under
/// `<root>/btrfs-top/` and GRUB `grubenv` (`saved_entry` + `next_entry`) under `<root>/boot/grub/`.
/// Zero real `sudo`, zero real `btrfs`, and zero touches to real `/boot` or `/`.
#[derive(Debug, Clone)]
pub struct FakeRootBackend {
    pub root: PathBuf,
    pub fail_next_boot_entry: bool,
    pub fail_clear_oneshot: bool,
    pub fail_delete_snapshot: bool,
    pub fail_reboot: bool,
    pub reboot_count: usize,
    pub ops: Vec<String>,
}

impl FakeRootBackend {
    /// Initialize a clean FakeRoot with `@`, `@home`, boot kernel/initrd, `/proc/cmdline`,
    /// and a permanent GRUB `saved_entry`.
    pub fn init(root: impl Into<PathBuf>, default_boot_entry: &str) -> Result<Self, SandboxError> {
        let root = root.into();
        let top = root.join("btrfs-top");
        create_dirs_nofollow(&top.join("@"))?;
        create_dirs_nofollow(&top.join("@home"))?;
        create_dirs_nofollow(&root.join("boot/grub"))?;
        create_dirs_nofollow(&root.join("var/lib/nfua-restore"))?;
        create_dirs_nofollow(&root.join("proc/self"))?;

        // Seed realistic kernel/initrd and cmdline so GRUB stanzas emit real boot lines.
        atomic_write_nofollow(&root.join("boot/vmlinuz-7.3.8-nfua3"), b"fake-vmlinuz")?;
        atomic_write_nofollow(&root.join("boot/initrd.img-7.3.8-nfua3"), b"fake-initrd")?;
        atomic_write_nofollow(
            &root.join("proc/cmdline"),
            b"BOOT_IMAGE=/@/boot/vmlinuz-7.3.8-nfua3 root=UUID=144b8b3b-1f99-4428-8b5d-2c142ab69d9f ro mitigations=off quiet\n",
        )?;

        // Seed immutable permanent default boot entry in grubenv.
        let grubenv = format!("# GRUB Environment Block\nsaved_entry={default_boot_entry}\n");
        atomic_write_nofollow(&root.join("boot/grub/grubenv"), grubenv.as_bytes())?;

        let mut backend = Self {
            root,
            fail_next_boot_entry: false,
            fail_clear_oneshot: false,
            fail_delete_snapshot: false,
            fail_reboot: false,
            reboot_count: 0,
            ops: Vec::new(),
        };
        backend.set_mounted_subvol("@")?;
        Ok(backend)
    }

    /// Build a `Ctx` pointing strictly at this FakeRoot.
    pub fn ctx(&self) -> Ctx {
        Ctx {
            root: self.root.to_string_lossy().into_owned(),
            proc_dir: self.root.join("proc").to_string_lossy().into_owned(),
            uname_override: Some("7.3.8-nfua3".into()),
            disk_override: Some((500 * names::GB, 250 * names::GB)),
        }
    }

    /// Simulate booting with `/` mounted on `subvol` (e.g. `"@"` or `"@sandbox-..."`).
    pub fn set_mounted_subvol(&mut self, subvol: &str) -> Result<(), SandboxError> {
        let mounts = format!(
            "/dev/nvme0n1p2 / btrfs rw,relatime,ssd,subvolid=256,subvol=/{subvol} 0 0\n\
             /dev/nvme0n1p2 /home btrfs rw,relatime,ssd,subvolid=257,subvol=/@home 0 0\n"
        );
        let mountinfo = format!(
            "26 1 0:26 /{subvol} / rw,relatime - btrfs /dev/nvme0n1p2 rw,subvol=/{subvol}\n\
             27 26 0:26 /@home /home rw,relatime - btrfs /dev/nvme0n1p2 rw,subvol=/@home\n"
        );
        atomic_write_nofollow(&self.root.join("proc/mounts"), mounts.as_bytes())?;
        atomic_write_nofollow(&self.root.join("proc/self/mountinfo"), mountinfo.as_bytes())?;
        Ok(())
    }

    /// Read a key (`saved_entry` or `next_entry`) from FakeRoot's `boot/grub/grubenv`.
    pub fn read_grubenv_key(&self, key: &str) -> Option<String> {
        let raw = fs::read_to_string(self.root.join("boot/grub/grubenv")).ok()?;
        let prefix = format!("{key}=");
        raw.lines()
            .find_map(|l| l.strip_prefix(&prefix).map(ToString::to_string))
    }

    /// True if subvolume directory `name` exists inside FakeRoot's `btrfs-top` (never follows symlinks).
    pub fn subvol_exists(&self, name: &str) -> bool {
        fs::symlink_metadata(self.root.join("btrfs-top").join(name))
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
    }

    fn update_grubenv_next_entry(&self, next_entry: Option<&str>) -> Result<(), SandboxError> {
        let path = self.root.join("boot/grub/grubenv");
        ensure_no_symlink_ancestors(&path, true)?;
        let existing = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
        {
            Ok(mut f) => {
                let mut s = String::new();
                f.read_to_string(&mut s)
                    .map_err(|e| SandboxError::Io(format!("cannot read grubenv: {e}")))?;
                s
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => "# GRUB Environment Block\n".into(),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                return Err(SandboxError::UnsafePath(format!(
                    "refusing symlink grubenv: {}",
                    path.display()
                )));
            }
            Err(e) => return Err(SandboxError::Io(format!("cannot open grubenv: {e}"))),
        };
        let mut lines: Vec<String> = existing
            .lines()
            .filter(|l| !l.starts_with("next_entry="))
            .map(ToString::to_string)
            .collect();
        if let Some(val) = next_entry {
            lines.push(format!("next_entry={val}"));
        }
        let mut out = lines.join("\n");
        out.push('\n');
        atomic_write_nofollow(&path, out.as_bytes())
    }
}

impl SandboxBackend for FakeRootBackend {
    fn create_writable_snapshot(
        &mut self,
        source_subvol: &str,
        sandbox_name: &str,
    ) -> Result<(), SandboxError> {
        if source_subvol != "@" {
            return Err(SandboxError::InvalidName(format!(
                "sandbox snapshot source must be '@', got '{source_subvol}'"
            )));
        }
        let valid = validate_sandbox_name(sandbox_name)?;
        let top = self.root.join("btrfs-top");
        let top_dir = open_dir_nofollow(&top)?;
        let _src_dir = open_dir_nofollow(&top.join("@")).map_err(|e| match e {
            SandboxError::UnsafePath(_) => e,
            _ => SandboxError::Backend("source subvolume '@' not found".into()),
        })?;
        let dst = top.join(&valid);
        ensure_no_symlink_ancestors(&dst, true)?;
        if fs::symlink_metadata(&dst).is_ok() {
            return Err(SandboxError::Backend(format!(
                "snapshot '{valid}' already exists"
            )));
        }
        fs::create_dir(&dst).map_err(|e| SandboxError::Io(e.to_string()))?;
        atomic_write_nofollow(
            &dst.join(".sandbox-meta"),
            format!("writable_snapshot_of=@\nname={valid}\n").as_bytes(),
        )?;
        top_dir
            .sync_all()
            .map_err(|e| SandboxError::Io(format!("cannot sync btrfs-top: {e}")))?;
        self.ops.push(format!("create_snapshot:@->{valid}"));
        Ok(())
    }

    fn list_sandbox_snapshots(&self) -> Result<Vec<String>, SandboxError> {
        let top = self.root.join("btrfs-top");
        ensure_no_symlink_ancestors(&top, true)?;
        let Ok(rd) = fs::read_dir(&top) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for entry in rd.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with(SANDBOX_PREFIX) {
                    out.push(name.to_string());
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn is_owned_sandbox(&self, sandbox_name: &str) -> bool {
        let Ok(valid) = validate_sandbox_name(sandbox_name) else {
            return false;
        };
        let sb = self.root.join("btrfs-top").join(&valid);
        if open_dir_nofollow(&sb).is_err() {
            return false;
        }
        let meta_path = sb.join(".sandbox-meta");
        if ensure_no_symlink_ancestors(&meta_path, true).is_err() {
            return false;
        }
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&meta_path)
            .and_then(|mut f| {
                let mut text = String::new();
                f.read_to_string(&mut text)?;
                Ok(text)
            })
            .is_ok_and(|text| {
                text.lines().any(|l| l == "writable_snapshot_of=@")
                    && text.lines().any(|l| l == format!("name={valid}"))
            })
    }

    fn is_archive_present(&self, archive_name: &str) -> bool {
        let Ok(valid) = validate_archive_name(archive_name) else {
            return false;
        };
        fs::symlink_metadata(self.root.join("btrfs-top").join(valid)).is_ok()
    }

    fn delete_sandbox_snapshot(&mut self, sandbox_name: &str) -> Result<(), SandboxError> {
        let valid = validate_sandbox_name(sandbox_name)?;
        if self.fail_delete_snapshot {
            return Err(SandboxError::Backend(format!(
                "simulated delete failure for {valid}"
            )));
        }
        let top = self.root.join("btrfs-top");
        let top_dir = open_dir_nofollow(&top)?;
        let target = top.join(&valid);
        ensure_no_symlink_ancestors(&target, true)?;
        match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(SandboxError::UnsafePath(format!(
                        "refusing symlink or non-directory snapshot: {}",
                        target.display()
                    )));
                }
                fs::remove_dir_all(&target).map_err(|e| SandboxError::Io(e.to_string()))?;
                top_dir
                    .sync_all()
                    .map_err(|e| SandboxError::Io(format!("cannot sync btrfs-top: {e}")))?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(SandboxError::Io(e.to_string())),
        }
        self.ops.push(format!("delete_snapshot:{valid}"));
        Ok(())
    }

    fn write_oneshot_boot_entry(
        &mut self,
        sandbox_name: &str,
        entry_title: &str,
    ) -> Result<String, SandboxError> {
        let valid = validate_sandbox_name(sandbox_name)?;
        if self.fail_next_boot_entry {
            self.ops.push(format!("oneshot_fail:{valid}"));
            return Err(SandboxError::Backend("simulated grub-reboot failure".into()));
        }
        let target = GrubBootTarget::from_ctx(&self.ctx(), &valid)?;
        let cfg = render_grub_oneshot_cfg(&valid, entry_title, &target)?;
        atomic_write_nofollow(&self.root.join("boot/grub/45_nfua_sandbox.cfg"), cfg.as_bytes())?;
        self.update_grubenv_next_entry(Some(entry_title))?;
        self.ops.push(format!("grub_reboot:{entry_title}"));
        Ok(entry_title.to_string())
    }

    fn clear_oneshot_boot_entry(&mut self) -> Result<(), SandboxError> {
        if self.fail_clear_oneshot {
            return Err(SandboxError::Backend(
                "simulated clear_oneshot_boot_entry failure".into(),
            ));
        }
        let cfg_path = self.root.join("boot/grub/45_nfua_sandbox.cfg");
        ensure_no_symlink_ancestors(&cfg_path, true)?;
        match fs::symlink_metadata(&cfg_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(SandboxError::UnsafePath(format!(
                        "refusing symlink GRUB config: {}",
                        cfg_path.display()
                    )));
                }
                fs::remove_file(&cfg_path).map_err(|e| SandboxError::Io(e.to_string()))?;
                if let Some(parent) = cfg_path.parent() {
                    if let Ok(pdir) = open_dir_nofollow(parent) {
                        let _ = pdir.sync_all();
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(SandboxError::Io(e.to_string())),
        }
        self.update_grubenv_next_entry(None)?;
        self.ops.push("clear_oneshot".into());
        Ok(())
    }

    fn promote_sandbox(
        &mut self,
        sandbox_name: &str,
        archive_name: &str,
    ) -> Result<(), SandboxError> {
        let valid_sb = validate_sandbox_name(sandbox_name)?;
        let valid_arc = validate_archive_name(archive_name)?;
        let top = self.root.join("btrfs-top");
        let top_dir = open_dir_nofollow(&top)?;
        let root_dir = top.join("@");
        let sb_dir = top.join(&valid_sb);
        let arc_dir = top.join(&valid_arc);

        // Strictly reject symlinks on '@', sandbox dir, and any ancestor.
        let _root_fd = open_dir_nofollow(&root_dir)?;
        let _sb_fd = open_dir_nofollow(&sb_dir)?;
        ensure_no_symlink_ancestors(&arc_dir, true)?;

        // Reserve archive name exclusively with O_CREAT | O_EXCL (`create_new`) lock file + mkdir.
        let lock_path = top.join(format!(".{valid_arc}.lock"));
        let lock_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&lock_path)
            .map_err(|e| SandboxError::Io(format!("cannot reserve archive {valid_arc}: {e}")))?;
        drop(lock_file);

        let promote_res = (|| -> Result<(), SandboxError> {
            fs::create_dir(&arc_dir).map_err(|e| {
                SandboxError::Backend(format!("archive '{valid_arc}' already exists or failed: {e}"))
            })?;
            if let Err(e) = fs::rename(&root_dir, &arc_dir) {
                let _ = fs::remove_dir(&arc_dir);
                return Err(SandboxError::Io(format!("failed to archive '@': {e}")));
            }
            if let Err(e) = fs::rename(&sb_dir, &root_dir) {
                return match fs::rename(&arc_dir, &root_dir) {
                    Ok(()) => Err(SandboxError::Io(format!(
                        "failed to promote '{valid_sb}' to '@': {e}; rolled back '@' from '{valid_arc}'"
                    ))),
                    Err(rb_err) => Err(SandboxError::Io(format!(
                        "failed to promote '{valid_sb}' to '@': {e}; rollback from '{valid_arc}' also failed: {rb_err}"
                    ))),
                };
            }
            top_dir
                .sync_all()
                .map_err(|e| SandboxError::Io(format!("cannot sync btrfs-top: {e}")))?;
            Ok(())
        })();

        let _ = fs::remove_file(&lock_path);
        promote_res?;
        self.ops.push(format!("promote:{valid_sb}->@(archive:{valid_arc})"));
        Ok(())
    }

    fn schedule_reboot(&mut self) -> Result<(), SandboxError> {
        if self.fail_reboot {
            return Err(SandboxError::Backend("simulated reboot scheduling failure".into()));
        }
        self.reboot_count += 1;
        self.ops.push("reboot".into());
        Ok(())
    }
}

/// Guarded live check: returns an error in automation or test environments so live privileged
/// helpers are never invoked outside an interactive user session.
pub fn live_mutation_guard() -> Result<(), SandboxError> {
    if let Some(msg) = names::gate_refusal() {
        return Err(SandboxError::Refused(msg.to_string()));
    }
    if common_paths::in_test() {
        return Err(SandboxError::Refused(
            "live sandbox boot mutations are disabled inside test environments".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nfua-sandbox-boot-{tag}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn prefix_validation_rejects_protected_and_traversal_names() {
        assert_eq!(
            validate_sandbox_name("@sandbox-20261215-113000").unwrap(),
            "@sandbox-20261215-113000"
        );
        assert_eq!(
            validate_sandbox_name("@sandbox-20261215-113000-1").unwrap(),
            "@sandbox-20261215-113000-1"
        );

        for bad in [
            "",
            "@",
            "@home",
            "@var",
            "@snapshots",
            "/@",
            "/@home",
            "../@sandbox-20261215-113000",
            "@sandbox-20261215-113000/../../@",
            "@sandbox-",
            "@sandbox-notadate",
            "@sandbox-20261215-113000 ",
            " @sandbox-20261215-113000",
            "@sandbox-20261215-113000-1234",
            "@broken-20261215-113000",
        ] {
            assert!(
                validate_sandbox_name(bad).is_err(),
                "must reject invalid/protected name {bad:?}"
            );
        }
    }

    #[test]
    fn fakeroot_create_detect_discard_and_auto_reap_lifecycle() {
        let dir = temp_dir("lifecycle");
        let default_entry = "NFUA OS (7.3.8-nfua3)";
        let mut backend = FakeRootBackend::init(&dir, default_entry).unwrap();
        let ctx = backend.ctx();

        // 1. On normal @ root: not in sandbox, eligible to launch.
        assert!(!is_in_sandbox_session(&ctx));
        assert!(can_launch_sandbox(&ctx));

        // 2. Create 1-click disposable sandbox session.
        let ts = 1_797_333_600u64; // 2026-12-15 11:20:00 UTC
        let created = create_sandbox_session(&mut backend, &ctx, ts, true).unwrap();
        assert_eq!(created.sandbox_name, "@sandbox-20261215-112000");
        assert!(created.reboot_scheduled);
        assert_eq!(backend.reboot_count, 1);
        assert!(backend.subvol_exists(&created.sandbox_name));
        assert!(backend.subvol_exists("@"));
        assert!(backend.subvol_exists("@home"));

        // Permanent GRUB default is NEVER overwritten; only next_entry is set!
        assert_eq!(
            backend.read_grubenv_key("saved_entry").as_deref(),
            Some(default_entry)
        );
        assert_eq!(
            backend.read_grubenv_key("next_entry").as_deref(),
            Some(created.oneshot_entry.as_str())
        );

        // 3. Simulate booting into the disposable sandbox snapshot.
        backend.set_mounted_subvol(&created.sandbox_name).unwrap();
        assert!(is_in_sandbox_session(&ctx));
        assert_eq!(SandboxStatus::inspect(&ctx).engine, "btrfs");
        assert_eq!(
            detect_active_sandbox(&ctx).as_deref(),
            Some(created.sandbox_name.as_str())
        );
        assert!(!can_launch_sandbox(&ctx), "cannot nest sandboxes");

        // Reaping while inside the active sandbox is strictly refused!
        assert!(reap_stale_sandboxes(&mut backend, &ctx).is_err());

        // 4. Discard & Reboot queues the sandbox for reaping and clears next_entry.
        let disc = discard_and_reboot(&mut backend, &ctx, true).unwrap();
        assert_eq!(disc.sandbox_name, created.sandbox_name);
        assert!(disc.queued_for_reap);
        assert_eq!(backend.reboot_count, 2);
        assert_eq!(backend.read_grubenv_key("next_entry"), None);
        assert_eq!(
            backend.read_grubenv_key("saved_entry").as_deref(),
            Some(default_entry),
            "default permanent boot entry still untouched"
        );

        // 5. Simulate next normal boot returning to untouched real @ root -> auto-reap!
        backend.set_mounted_subvol("@").unwrap();
        assert!(!is_in_sandbox_session(&ctx));
        let reaped = reap_stale_sandboxes(&mut backend, &ctx).unwrap();
        assert_eq!(reaped.deleted, vec![created.sandbox_name.clone()]);
        assert!(!backend.subvol_exists(&created.sandbox_name));
        assert!(backend.subvol_exists("@"), "real @ untouched");
        assert!(backend.subvol_exists("@home"), "@home untouched");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_deletes_snapshot_when_grub_oneshot_fails() {
        let dir = temp_dir("rollback");
        let default_entry = "NFUA OS";
        let mut backend = FakeRootBackend::init(&dir, default_entry).unwrap();
        backend.fail_next_boot_entry = true;
        let ctx = backend.ctx();

        let err = create_sandbox_session(&mut backend, &ctx, 1_797_333_600, false).unwrap_err();
        assert!(err.to_string().contains("rolled back"), "{err}");
        assert!(
            backend.list_sandbox_snapshots().unwrap().is_empty(),
            "orphan snapshot must be rolled back"
        );
        assert_eq!(
            backend.read_grubenv_key("saved_entry").as_deref(),
            Some(default_entry)
        );
        assert_eq!(backend.read_grubenv_key("next_entry"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn promote_requires_triple_confirmation_and_archives_real_root() {
        let dir = temp_dir("promote");
        let mut backend = FakeRootBackend::init(&dir, "NFUA OS").unwrap();
        let ctx = backend.ctx();

        let created = create_sandbox_session(&mut backend, &ctx, 1_797_333_600, false).unwrap();
        backend.set_mounted_subvol(&created.sandbox_name).unwrap();

        // Missing red warning -> refused
        assert!(promote_sandbox(
            &mut backend,
            &ctx,
            1_797_334_000,
            &PromoteConfirmation {
                acknowledged_red_warning: false,
                confirmed_backup: true,
                typed_sandbox_name: created.sandbox_name.clone(),
            },
        )
        .is_err());

        // Missing backup ack -> refused
        assert!(promote_sandbox(
            &mut backend,
            &ctx,
            1_797_334_000,
            &PromoteConfirmation {
                acknowledged_red_warning: true,
                confirmed_backup: false,
                typed_sandbox_name: created.sandbox_name.clone(),
            },
        )
        .is_err());

        // Wrong typed name -> refused
        assert!(promote_sandbox(
            &mut backend,
            &ctx,
            1_797_334_000,
            &PromoteConfirmation {
                acknowledged_red_warning: true,
                confirmed_backup: true,
                typed_sandbox_name: "@".into(),
            },
        )
        .is_err());

        // Full triple confirmation succeeds and preserves previous @ as @pre-sandbox-*
        let res = promote_sandbox(
            &mut backend,
            &ctx,
            1_797_334_000,
            &PromoteConfirmation {
                acknowledged_red_warning: true,
                confirmed_backup: true,
                typed_sandbox_name: created.sandbox_name.clone(),
            },
        )
        .unwrap();
        assert_eq!(res.promoted_sandbox, created.sandbox_name);
        assert!(res.archived_previous_root.starts_with(ARCHIVE_PREFIX));
        assert!(backend.subvol_exists("@"));
        assert!(backend.subvol_exists(&res.archived_previous_root));
        assert!(backend.subvol_exists("@home"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sb01_real_bootable_grub_menuentry_has_linux_initrd_and_subvol() {
        let dir = temp_dir("sb01");
        let mut backend = FakeRootBackend::init(&dir, "NFUA OS (7.3.8-nfua3)").unwrap();
        let ctx = backend.ctx();

        let created = create_sandbox_session(&mut backend, &ctx, 1_797_333_600, false).unwrap();
        let cfg = fs::read_to_string(dir.join("boot/grub/45_nfua_sandbox.cfg")).unwrap();
        assert!(cfg.contains("menuentry 'NFUA Disposable Sandbox - @sandbox-20261215-112000'"));
        assert!(cfg.contains("search --no-floppy --fs-uuid --set=root 144b8b3b-1f99-4428-8b5d-2c142ab69d9f"));
        assert!(cfg.contains("linux  /@sandbox-20261215-112000/boot/vmlinuz-7.3.8-nfua3 root=UUID=144b8b3b-1f99-4428-8b5d-2c142ab69d9f rootflags=subvol=/@sandbox-20261215-112000 rw mitigations=off quiet"));
        assert!(cfg.contains("initrd /@sandbox-20261215-112000/boot/initrd.img-7.3.8-nfua3"));
        assert_eq!(backend.read_grubenv_key("saved_entry").as_deref(), Some("NFUA OS (7.3.8-nfua3)"));
        assert_eq!(backend.read_grubenv_key("next_entry").as_deref(), Some(created.oneshot_entry.as_str()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sb03_preflight_state_and_transactional_rollback_propagate_errors() {
        let dir = temp_dir("sb03");
        let mut backend = FakeRootBackend::init(&dir, "NFUA OS").unwrap();
        let ctx = backend.ctx();

        // 1. Corrupt state file -> preflight fails BEFORE snapshot creation or grub-reboot!
        atomic_write_nofollow(&ctx.p(SANDBOX_STATE_FILE), b"{not-valid-json").unwrap();
        assert!(create_sandbox_session(&mut backend, &ctx, 1_797_333_600, true).is_err());
        assert!(backend.list_sandbox_snapshots().unwrap().is_empty());
        assert_eq!(backend.read_grubenv_key("next_entry"), None);
        assert!(!dir.join("boot/grub/45_nfua_sandbox.cfg").exists());

        // Reset clean state and simulate reboot failure -> transactional rollback cleans everything.
        fs::remove_file(ctx.p(SANDBOX_STATE_FILE)).unwrap();
        backend.fail_reboot = true;
        let err = create_sandbox_session(&mut backend, &ctx, 1_797_333_600, true).unwrap_err();
        assert!(err.to_string().contains("rolled back"), "{err}");
        assert!(backend.list_sandbox_snapshots().unwrap().is_empty());
        assert_eq!(backend.read_grubenv_key("next_entry"), None);
        assert_eq!(read_state_nofollow(&ctx.p(SANDBOX_STATE_FILE)).unwrap().pending_sandbox, None);

        // 2. When rollback itself fails, cleanup errors MUST be propagated (never swallowed).
        backend.fail_clear_oneshot = true;
        backend.fail_delete_snapshot = true;
        let err2 = create_sandbox_session(&mut backend, &ctx, 1_797_333_601, true).unwrap_err();
        let msg = err2.to_string();
        assert!(msg.contains("rollback"), "{msg}");
        assert!(msg.contains("clear_oneshot_boot_entry failed"), "{msg}");
        assert!(msg.contains("delete_sandbox_snapshot"), "{msg}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sb04_reap_requires_normal_at_root_excludes_pending_and_decodes_octal_mounts() {
        let dir = temp_dir("sb04");
        let mut backend = FakeRootBackend::init(&dir, "NFUA OS").unwrap();
        let ctx = backend.ctx();

        // 1. Octal mount decoding: escaped space or backslash must decode accurately.
        assert_eq!(
            parse_proc_mounts_sandbox("/dev/nvme0n1p2 / btrfs rw,subvol=/@sandbox-20261215-112000\\040bad 0 0\n"),
            None
        );
        assert_eq!(
            parse_proc_mounts_sandbox("/dev/nvme0n1p2 /\\040 btrfs rw,subvol=/@sandbox-20261215-112000 0 0\n"),
            None
        );
        assert_eq!(
            parse_proc_mounts_sandbox("/dev/nvme0n1p2 / btrfs rw,subvol=/@sandbox-20261215-112000 0 0\n"),
            Some("@sandbox-20261215-112000".into())
        );

        // 2. Non-@ root (e.g. @other) refuses reap!
        backend.set_mounted_subvol("@other").unwrap();
        assert!(matches!(
            reap_stale_sandboxes(&mut backend, &ctx),
            Err(SandboxError::Refused(_))
        ));

        // 3. Back on normal @ root: pending_sandbox excluded in ALL paths (even if in pending_reap!),
        //    unowned foreign @sandbox-* dir is untouched, and only owned/recorded stale sandbox is reaped.
        backend.set_mounted_subvol("@").unwrap();
        let pending = "@sandbox-20261215-112000";
        let stale = "@sandbox-20261215-111000";
        let foreign = "@sandbox-20261215-100000";
        backend.create_writable_snapshot("@", pending).unwrap();
        backend.create_writable_snapshot("@", stale).unwrap();
        fs::create_dir(dir.join("btrfs-top").join(foreign)).unwrap(); // unowned!

        write_state_nofollow(
            &ctx,
            &SandboxState {
                pending_sandbox: Some(pending.into()),
                pending_reap: vec![pending.into(), stale.into()],
                ..Default::default()
            },
        )
        .unwrap();

        let out = reap_stale_sandboxes(&mut backend, &ctx).unwrap();
        assert_eq!(out.deleted, vec![stale.to_string()]);
        assert!(backend.subvol_exists(pending), "pending sandbox must NEVER be reaped");
        assert!(backend.subvol_exists(foreign), "unowned foreign dir must NOT be reaped");
        assert!(!backend.subvol_exists(stale), "recorded/owned stale sandbox must be reaped");
        let after = read_state_nofollow(&ctx.p(SANDBOX_STATE_FILE)).unwrap();
        assert_eq!(after.pending_sandbox.as_deref(), Some(pending));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sb05_sb06_rejects_symlink_ancestors_and_symlink_subvols_and_preserves_existing_archive() {
        let dir = temp_dir("sb05");
        let mut backend = FakeRootBackend::init(&dir, "NFUA OS").unwrap();
        let ctx = backend.ctx();

        // 1. Symlink ancestor in var/lib -> read & write MUST fail closed.
        let real_lib = dir.join("real-lib");
        fs::create_dir_all(&real_lib).unwrap();
        let var_lib = dir.join("var/lib");
        fs::remove_dir_all(&var_lib).unwrap();
        symlink(&real_lib, &var_lib).unwrap();
        assert!(matches!(
            read_state_nofollow(&ctx.p(SANDBOX_STATE_FILE)),
            Err(SandboxError::UnsafePath(_))
        ));
        assert!(matches!(
            write_state_nofollow(&ctx, &SandboxState::default()),
            Err(SandboxError::UnsafePath(_))
        ));
        fs::remove_file(&var_lib).unwrap();
        create_dirs_nofollow(&dir.join("var/lib/nfua-restore")).unwrap();

        // 2. Symlink sandbox directory -> promote MUST reject with UnsafePath.
        let created = create_sandbox_session(&mut backend, &ctx, 1_797_333_600, false).unwrap();
        backend.set_mounted_subvol(&created.sandbox_name).unwrap();
        let sb_path = dir.join("btrfs-top").join(&created.sandbox_name);
        let decoy = dir.join("decoy-target");
        fs::create_dir_all(&decoy).unwrap();
        fs::remove_dir_all(&sb_path).unwrap();
        symlink(&decoy, &sb_path).unwrap();

        let conf = PromoteConfirmation {
            acknowledged_red_warning: true,
            confirmed_backup: true,
            typed_sandbox_name: created.sandbox_name.clone(),
        };
        assert!(matches!(
            promote_sandbox(&mut backend, &ctx, 1_797_334_000, &conf),
            Err(SandboxError::UnsafePath(_))
        ));
        assert!(backend.subvol_exists("@"), "real @ untouched after symlink rejection");

        // 3. Replace symlink with real sandbox dir, seed pre-existing @pre-sandbox archive ->
        //    promote disambiguates archive name exclusively without clobbering existing archive.
        fs::remove_file(&sb_path).unwrap();
        fs::create_dir_all(&sb_path).unwrap();
        let first_arc = generate_archive_name(1_797_334_000);
        fs::create_dir_all(dir.join("btrfs-top").join(&first_arc)).unwrap();
        fs::write(dir.join("btrfs-top").join(&first_arc).join("keep.txt"), "old-backup").unwrap();

        let res = promote_sandbox(&mut backend, &ctx, 1_797_334_000, &conf).unwrap();
        assert_ne!(res.archived_previous_root, first_arc);
        assert_eq!(
            fs::read_to_string(dir.join("btrfs-top").join(&first_arc).join("keep.txt")).unwrap(),
            "old-backup"
        );
        assert!(backend.subvol_exists(&res.archived_previous_root));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nofollow_rejects_symlink_state_file_and_reap_ignores_injected_protected_names() {
        let dir = temp_dir("nofollow");
        let mut backend = FakeRootBackend::init(&dir, "NFUA OS").unwrap();
        let ctx = backend.ctx();

        // Poison state file with a symlink -> both read and write MUST fail closed.
        let victim = dir.join("victim.txt");
        fs::write(&victim, "untouched").unwrap();
        let state_path = ctx.p(SANDBOX_STATE_FILE);
        let _ = fs::remove_file(&state_path);
        symlink(&victim, &state_path).unwrap();

        assert!(matches!(
            read_state_nofollow(&state_path),
            Err(SandboxError::UnsafePath(_))
        ));
        assert!(matches!(
            write_state_nofollow(&ctx, &SandboxState::default()),
            Err(SandboxError::UnsafePath(_))
        ));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        fs::remove_file(&state_path).unwrap();

        // Inject protected/traversal names into pending_reap -> reap MUST skip them and keep @/@home!
        let poison = SandboxState {
            pending_reap: vec!["@".into(), "@home".into(), "../@".into()],
            ..Default::default()
        };
        write_state_nofollow(&ctx, &poison).unwrap();
        let reaped = reap_stale_sandboxes(&mut backend, &ctx).unwrap();
        assert!(reaped.deleted.is_empty());
        assert_eq!(reaped.skipped_invalid.len(), 3);
        assert!(backend.subvol_exists("@"));
        assert!(backend.subvol_exists("@home"));
        let _ = fs::remove_dir_all(&dir);
    }
}
