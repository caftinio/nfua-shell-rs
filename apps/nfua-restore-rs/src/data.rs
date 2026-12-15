//! Read-only Restore Points data layer: context, disk stats, engine detection,
//! point index, dpkg package diff/scan, plan dry-runs, boot state, and seen results.
//!
//! Mirrors `nfua_restore/info.py`, `packages.py`, `excludes.py`, `boot.py`, and
//! the read-only parts of `engine.py`. Never modifies the real system.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::ffi::CString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::config as common_cfg;
use nfua_common_rs::paths as common_paths;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::config::{self, RestoreConfig};
use crate::names::{self, Invalid, GB};

const BTRFS_SUBVOL_INO: u64 = 256;

/// Operation failure (maps to CLI exit code 1).
#[derive(Debug, Clone)]
pub struct Failure {
    pub kind: String,
    pub message: String,
}

impl Failure {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

/// Read-only context for inspecting restore state (`$NFUA_RESTORE_ROOT` in tests or real `/`).
#[derive(Debug, Clone)]
pub struct Ctx {
    pub root: String,
    pub proc_dir: String,
    pub uname_override: Option<String>,
    pub disk_override: Option<(u64, u64)>,
}

impl Ctx {
    pub fn from_env() -> Self {
        let root = env::var("NFUA_RESTORE_ROOT")
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string();
        let proc_dir = env::var("NFUA_RESTORE_PROC")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/proc".into());
        let uname_override = env::var("NFUA_RESTORE_UNAME").ok().filter(|s| !s.is_empty());
        Self {
            root,
            proc_dir,
            uname_override,
            disk_override: None,
        }
    }

    pub fn p(&self, path: &str) -> PathBuf {
        if self.root.is_empty() {
            PathBuf::from(path)
        } else {
            PathBuf::from(format!("{}{path}", self.root))
        }
    }

    pub fn tree(&self) -> PathBuf {
        if self.root.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from(format!("{}/", self.root))
        }
    }

    pub fn disk(&self) -> (u64, u64) {
        if let Some(ov) = self.disk_override {
            return ov;
        }
        let mut p = self.p(names::STATE_DIR);
        while !p.exists() {
            if let Some(parent) = p.parent() {
                if parent == p || parent.as_os_str().is_empty() {
                    p = PathBuf::from("/");
                    break;
                }
                p = parent.to_path_buf();
            } else {
                p = PathBuf::from("/");
                break;
            }
        }
        let Ok(cpath) = CString::new(p.to_string_lossy().as_bytes()) else {
            return (0, 0);
        };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
        if rc != 0 {
            return (0, 0);
        }
        let frsize = st.f_frsize;
        (
            st.f_blocks.saturating_mul(frsize),
            st.f_bavail.saturating_mul(frsize),
        )
    }

    pub fn uname_release(&self) -> String {
        if let Some(ref u) = self.uname_override {
            return u.clone();
        }
        let mut u: libc::utsname = unsafe { std::mem::zeroed() };
        if unsafe { libc::uname(&mut u) } == 0 {
            let s = unsafe { std::ffi::CStr::from_ptr(u.release.as_ptr()) };
            return s.to_string_lossy().into_owned();
        }
        String::new()
    }

    pub fn read_text(&self, path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    pub fn mount_points(&self) -> Vec<String> {
        let raw = self.read_text(&PathBuf::from(&self.proc_dir).join("self/mountinfo"));
        let mut out = Vec::new();
        for line in raw.lines() {
            let left = line.split(" - ").next().unwrap_or("");
            let fields: Vec<&str> = left.split_whitespace().collect();
            if fields.len() >= 5 {
                out.push(decode_octal_escapes(fields[4]));
            }
        }
        out
    }

    pub fn mountinfo_root(&self) -> (String, String, String) {
        let raw = self.read_text(&PathBuf::from(&self.proc_dir).join("self/mountinfo"));
        for line in raw.lines() {
            let Some((a, b)) = line.split_once(" - ") else {
                continue;
            };
            let f: Vec<&str> = a.split_whitespace().collect();
            let g: Vec<&str> = b.split_whitespace().collect();
            if f.len() >= 5 && decode_octal_escapes(f[4]) == "/" && g.len() >= 2 {
                return (
                    g[0].to_string(),
                    decode_octal_escapes(f[3]),
                    g[1].to_string(),
                );
            }
        }
        (String::new(), String::new(), String::new())
    }

    pub fn is_subvolume(&self, path: &Path) -> bool {
        let Ok(st) = fs::symlink_metadata(path) else {
            return false;
        };
        let Ok(top) = fs::symlink_metadata(self.tree()) else {
            return false;
        };
        st.file_type().is_dir() && st.ino() == BTRFS_SUBVOL_INO && st.dev() != top.dev()
    }
}

pub(crate) fn decode_octal_escapes(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4].iter().all(|b| (b'0'..=b'7').contains(b))
        {
            let val = (bytes[i + 1] - b'0') * 64
                + (bytes[i + 2] - b'0') * 8
                + (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn logical_path(ctx: &Ctx, start: &str) -> Result<String, String> {
    let mut cur = start.to_string();
    for _ in 0..8 {
        let full = ctx.p(&cur);
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&full).map_err(|e| e.to_string())?;
                let t = target.to_string_lossy();
                if t.starts_with('/') {
                    cur = norm_unix_path(&t);
                } else {
                    let parent = Path::new(&cur)
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "/".into());
                    cur = norm_unix_path(&format!("{parent}/{t}"));
                }
            }
            _ => return Ok(cur),
        }
    }
    Ok(cur)
}

fn norm_unix_path(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".into()
    } else {
        format!("/{}", parts.join("/"))
    }
}

fn home_apart(ctx: &Ctx) -> (bool, String) {
    let home = match logical_path(ctx, "/home") {
        Ok(h) => h,
        Err(e) => return (false, format!("/home could not be read ({e})")),
    };
    if fs::symlink_metadata(ctx.p(&home)).is_err() {
        return (true, "there is no /home".into());
    }
    for m in ctx.mount_points() {
        if m != "/" {
            let trimmed = m.trim_end_matches('/');
            if home == m || home.starts_with(&format!("{trimmed}/")) {
                return (true, format!("/home is on its own mount ({m})"));
            }
        }
    }
    let mut d = home;
    while d != "/" && !d.is_empty() {
        if ctx.is_subvolume(&ctx.p(&d)) {
            return (true, format!("/home is on its own btrfs subvolume ({d})"));
        }
        d = Path::new(&d)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".into());
    }
    (
        false,
        "/home is a plain folder inside the @ subvolume (not its own subvolume or mount), so a snapshot of @ would hold the personal files and a restore would roll them back".into(),
    )
}

/// Detect active restore engine (`"rsync"` or `"btrfs"`) and human reason.
pub fn detect_engine(ctx: &Ctx) -> (&'static str, String) {
    let (fs_type, sub, _dev) = ctx.mountinfo_root();
    if fs_type == "overlay" {
        if let Some(id) = trial_id(ctx) {
            return (
                "btrfs",
                format!("running snapshot {id} as a trial (read-only, changes are lost at restart)"),
            );
        }
    }
    if fs_type == "btrfs" {
        if sub == "/@" {
            let (ok, why) = home_apart(ctx);
            if !ok {
                return (
                    "btrfs",
                    format!("btrfs root on the @ subvolume, but {why}: restore points are refused"),
                );
            }
            return ("btrfs", "btrfs root on the @ subvolume: instant snapshots".into());
        }
        return (
            "rsync",
            "btrfs root without an @ subvolume: copies with hard links".into(),
        );
    }
    let label = if fs_type.is_empty() {
        "unknown"
    } else {
        fs_type.as_str()
    };
    (
        "rsync",
        format!("{label} root: copies with hard links (rsync)"),
    )
}

/// The snapshot running as a trial (`/run/nfua-snap/active.json`), if any.
pub fn trial_id(ctx: &Ctx) -> Option<String> {
    let m = read_json_object(&ctx.p(names::TRIAL_FILE))?;
    m.get("id").and_then(Value::as_str).filter(|i| names::is_valid_id(i)).map(ToString::to_string)
}

pub fn floor_bytes(cfg: &RestoreConfig, total: u64) -> u64 {
    let min_gb = (cfg.floor_gb.max(0) as u64).saturating_mul(GB);
    let two_pct = ((total as f64) * 0.02) as u64;
    min_gb.max(two_pct)
}

fn read_json_object(path: &Path) -> Option<Map<String, Value>> {
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.as_object().cloned()
}

/// A single restore point metadata record (`points/<id>/point.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PointMeta {
    pub id: String,
    pub time: f64,
    pub created: String,
    pub description: String,
    pub r#type: String,
    pub pinned: bool,
    pub complete: bool,
    #[serde(default)]
    pub kernels: Vec<String>,
    #[serde(default)]
    pub nested_subvolumes: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl PointMeta {
    pub fn from_map(m: Map<String, Value>) -> Option<Self> {
        let id = m.get("id")?.as_str()?.to_string();
        let complete = m.get("complete").and_then(Value::as_bool).unwrap_or(false);
        if !complete {
            return None;
        }
        let time = m.get("time").and_then(Value::as_f64).unwrap_or(0.0);
        let created = m
            .get("created")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let description = m
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let ptype = m
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("Manual")
            .to_string();
        let pinned = m.get("pinned").and_then(Value::as_bool).unwrap_or(false);
        let kernels = m
            .get("kernels")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let nested_subvolumes = m
            .get("nested_subvolumes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let mut extra = m;
        for k in [
            "id",
            "time",
            "created",
            "description",
            "type",
            "pinned",
            "complete",
            "kernels",
            "nested_subvolumes",
        ] {
            extra.remove(k);
        }

        Some(Self {
            id,
            time,
            created,
            description,
            r#type: ptype,
            pinned,
            complete,
            kernels,
            nested_subvolumes,
            extra,
        })
    }

    pub fn to_value(&self) -> Value {
        let mut m = self.extra.clone();
        m.insert("id".into(), json!(self.id));
        m.insert("time".into(), json!(self.time));
        m.insert("created".into(), json!(self.created));
        m.insert("description".into(), json!(self.description));
        m.insert("type".into(), json!(self.r#type));
        m.insert("pinned".into(), json!(self.pinned));
        m.insert("complete".into(), json!(self.complete));
        if !self.kernels.is_empty() {
            m.insert("kernels".into(), json!(self.kernels));
        }
        if !self.nested_subvolumes.is_empty() {
            m.insert("nested_subvolumes".into(), json!(self.nested_subvolumes));
        }
        Value::Object(m)
    }

    /// `@broken-<id>` for the system a btrfs restore archived.
    pub fn label(&self) -> Option<&str> {
        self.extra.get("label").and_then(Value::as_str)
    }

    /// The snapshot was taken in a start that passed the good-boot check.
    pub fn known_good(&self) -> Option<bool> {
        self.extra.get("boot").and_then(|b| b.get("known_good")).and_then(Value::as_bool)
    }

    /// What the package run after this snapshot changed (`{added, removed, changed}`).
    pub fn apt_changed(&self) -> Option<&Value> {
        self.extra.get("apt").and_then(|a| a.get("changed")).filter(|c| c.is_object())
    }

    pub fn when_ui(&self) -> String {
        names::fmt_datetime(
            if self.time > 0.0 {
                Some(self.time)
            } else {
                None
            },
            Some(&self.created),
        )
    }

    pub fn when_cli(&self) -> String {
        names::fmt_cli_when(Some(&self.created))
    }
}

/// Read-only index over `/var/lib/nfua-restore/points/<id>/`.
pub fn index_all_oldest_first(ctx: &Ctx) -> Vec<PointMeta> {
    let dir = ctx.p(names::POINTS_DIR);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !names::is_valid_id(&name) {
            continue;
        }
        let p = entry.path().join("point.json");
        if let Some(m) = read_json_object(&p).and_then(PointMeta::from_map) {
            if m.id == name && m.complete {
                out.push(m);
            }
        }
    }
    out.sort_by(|a, b| {
        a.time
            .partial_cmp(&b.time)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// Restore points newest first (matching `info.points(ctx)`).
pub fn points_newest_first(ctx: &Ctx) -> Vec<PointMeta> {
    let mut pts = index_all_oldest_first(ctx);
    pts.reverse();
    pts
}

pub fn index_get(ctx: &Ctx, pid: &str) -> Result<Option<PointMeta>, Invalid> {
    let clean = names::check_id(pid)?;
    let p = ctx.p(names::POINTS_DIR).join(&clean).join("point.json");
    Ok(read_json_object(&p).and_then(PointMeta::from_map))
}

pub fn index_packages(ctx: &Ctx, pid: &str) -> Result<Option<BTreeMap<String, String>>, Invalid> {
    let clean = names::check_id(pid)?;
    let p = ctx.p(names::POINTS_DIR).join(&clean).join("packages.tsv");
    match fs::read_to_string(&p) {
        Ok(text) => Ok(Some(parse_tsv(&text))),
        Err(_) => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Packages & Kernels (mirrors nfua_restore/packages.py)
// ---------------------------------------------------------------------------

pub fn parse_dpkg_status(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for block in text.split("\n\n") {
        let mut pkg = String::new();
        let mut arch = "all".to_string();
        let mut ver = String::new();
        let mut status = String::new();
        for line in block.lines() {
            if line.starts_with(' ') || line.starts_with('\t') {
                continue;
            }
            if let Some((k, v)) = line.split_once(':') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "package" => pkg = v.trim().to_string(),
                    "architecture" => arch = v.trim().to_string(),
                    "version" => ver = v.trim().to_string(),
                    "status" => status = v.trim().to_string(),
                    _ => {}
                }
            }
        }
        let parts: Vec<&str> = status.split_whitespace().collect();
        if !pkg.is_empty() && parts.len() == 3 && parts[2] == "installed" {
            out.insert(format!("{pkg}:{arch}"), ver);
        }
    }
    out
}

pub fn read_dpkg_status(tree: &Path) -> Option<BTreeMap<String, String>> {
    let raw = fs::read_to_string(tree.join("var/lib/dpkg/status")).ok()?;
    Some(parse_dpkg_status(&raw))
}

pub fn parse_tsv(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('\t') {
            if !k.is_empty() {
                out.insert(k.to_string(), v.to_string());
            }
        }
    }
    out
}

pub fn kernels_in_tree(tree: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(tree.join("boot")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(rest) = name.strip_prefix("vmlinuz-") {
            if !rest.is_empty() {
                out.push(rest.to_string());
            }
        }
    }
    out.sort();
    out
}

fn short_pkg(key: &str) -> String {
    if let Some((name, arch)) = key.split_once(':') {
        if matches!(arch, "amd64" | "all" | "") {
            return name.to_string();
        }
    }
    key.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PkgEntry {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PkgChanged {
    pub name: String,
    pub now: String,
    pub then: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PkgDiff {
    pub removed: Vec<PkgEntry>,
    pub added: Vec<PkgEntry>,
    pub changed: Vec<PkgChanged>,
}

pub fn diff_packages(
    now: &BTreeMap<String, String>,
    then: &BTreeMap<String, String>,
) -> PkgDiff {
    let mut removed = Vec::new();
    let mut added = Vec::new();
    let mut changed = Vec::new();
    for (k, v_now) in now {
        match then.get(k) {
            None => removed.push(PkgEntry {
                name: short_pkg(k),
                version: v_now.clone(),
            }),
            Some(v_then) if v_then != v_now => changed.push(PkgChanged {
                name: short_pkg(k),
                now: v_now.clone(),
                then: v_then.clone(),
            }),
            _ => {}
        }
    }
    for (k, v_then) in then {
        if !now.contains_key(k) {
            added.push(PkgEntry {
                name: short_pkg(k),
                version: v_then.clone(),
            });
        }
    }
    PkgDiff {
        removed,
        added,
        changed,
    }
}

// ---------------------------------------------------------------------------
// Excludes description (mirrors nfua_restore/excludes.py:describe)
// ---------------------------------------------------------------------------

pub fn excludes_describe() -> Vec<&'static str> {
    const ITEMS: &[&str] = &[
        "personal folders",
        "the administrator's cache",
        "virtual file system",
        "temporary files",
        "mounted drives",
        "file system repair folder",
        "swap file",
        "logs (kept so you can see what happened)",
        "crash reports",
        "crash dumps",
        "downloaded package files",
        "package lists (read again by Check for updates)",
        "the restore points themselves",
        "App Installer's own update undo store",
        "container data",
        "snap cache",
        "Flatpak cache",
        "system metrics (user-writable)",
        "Samba user shares",
        "user mail spools",
        "EFI system partition (shared with other systems)",
        "restore point settings",
        "the restore helper",
        "the restore helper's units",
        "automatic points before package changes",
        "boot loader: saved choice and one-time boot entry",
        "boot loader modules (match the EFI system partition)",
        "boot loader modules",
        "boot loader fonts",
        "boot loader languages",
    ];
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for &w in ITEMS {
        if seen.insert(w) {
            out.push(w);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Boot state & seen-result tracking
// ---------------------------------------------------------------------------

pub fn boot_pending(ctx: &Ctx) -> Option<Map<String, Value>> {
    read_json_object(&ctx.p(names::STATE_DIR).join("pending.json"))
}

pub fn boot_running(ctx: &Ctx) -> Option<Map<String, Value>> {
    read_json_object(&ctx.p(names::STATE_DIR).join("running.json"))
}

pub fn boot_last_result(ctx: &Ctx) -> Option<Map<String, Value>> {
    read_json_object(&ctx.p(names::STATE_DIR).join("last-result.json"))
}

pub fn seen_file() -> PathBuf {
    common_paths::config_dir("restore")
        .unwrap_or_else(|_| common_paths::home_dir().join(".config/nfua/restore"))
        .join("seen.json")
}

pub fn unseen_result(ctx: &Ctx) -> Option<Map<String, Value>> {
    let r = boot_last_result(ctx)?;
    let rid = r.get("result_id")?.as_str()?;
    if rid.is_empty() {
        return None;
    }
    let seen = common_cfg::read(&seen_file());
    if seen.get("result_id").and_then(Value::as_str) == Some(rid) {
        return None;
    }
    Some(r)
}

pub fn mark_seen(r: &Map<String, Value>) {
    let Some(rid) = r.get("result_id").and_then(Value::as_str) else {
        return;
    };
    let path = seen_file();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut m = Map::new();
    m.insert("result_id".into(), json!(rid));
    m.insert("time".into(), json!(now));
    let _ = common_cfg::atomic_write_json(&path, &m);
}

// ---------------------------------------------------------------------------
// status / scan / plan (1:1 JSON parity with nfua_restore/info.py)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ScanReport {
    pub id: String,
    pub point: PointMeta,
    pub packages: Option<PkgDiff>,
    pub kernels_now: Vec<String>,
    pub kernels_then: Vec<String>,
    pub kernel_running: String,
    pub boot_loader: String,
    pub notes: Vec<String>,
    /// The exact pre -> post change of the package run this snapshot was taken before.
    pub apt_changed: Option<Value>,
}

impl ScanReport {
    pub fn counts(&self) -> (usize, usize, usize) {
        match &self.packages {
            Some(d) => (d.removed.len(), d.added.len(), d.changed.len()),
            None => (0, 0, 0),
        }
    }

    pub fn to_json(&self) -> Value {
        let (rem, add, chg) = self.counts();
        let counts = if self.packages.is_some() {
            json!({ "removed": rem, "added": add, "changed": chg })
        } else {
            json!({})
        };
        json!({
            "id": self.id,
            "point": self.point.to_value(),
            "packages": self.packages,
            "counts": counts,
            "kernels": {
                "now": self.kernels_now,
                "then": self.kernels_then,
                "running": self.kernel_running,
            },
            "boot_loader": self.boot_loader,
            "never_changed": excludes_describe(),
            "notes": self.notes,
            "apt_changed": self.apt_changed,
        })
    }
}

pub fn scan(ctx: &Ctx, pid: &str) -> Result<ScanReport, Failure> {
    let clean_id = names::check_id(pid).map_err(|e| Failure::new("Invalid", e.0))?;
    let Some(m) = index_get(ctx, &clean_id).map_err(|e| Failure::new("Invalid", e.0))? else {
        return Err(Failure::new(
            "NotFound",
            format!("there is no restore point {pid}"),
        ));
    };
    let then = index_packages(ctx, &clean_id).map_err(|e| Failure::new("Invalid", e.0))?;
    let now = read_dpkg_status(&ctx.tree());
    let diff = match (now.as_ref(), then.as_ref()) {
        (Some(n), Some(t)) => Some(diff_packages(n, t)),
        _ => None,
    };
    let k_now = kernels_in_tree(&ctx.tree());
    let k_then = m.kernels.clone();
    let running = ctx.uname_release();

    let mut notes = vec![
        "Programs and drivers installed after this point are removed; ones removed after it come back.".into(),
        "Your personal files (documents, pictures, settings in your home folder) are not changed.".into(),
        "The computer restarts, restores the system files at the start, then restarts once more.".into(),
        "A restore point of the current system is made first, so you can undo the restore.".into(),
    ];
    if !k_then.is_empty() && !k_then.iter().any(|k| k == &running) {
        if let Some(last) = k_then.last() {
            notes.push(format!(
                "The kernel you run now ({running}) is not in this point: after the restore the computer starts with {last}."
            ));
        }
    }
    if diff.is_none() {
        notes.push(
            "The package list of this point could not be read; the files are restored all the same."
                .into(),
        );
    }
    if !m.nested_subvolumes.is_empty() {
        let joined = m
            .nested_subvolumes
            .iter()
            .map(|x| format!("/{x}"))
            .collect::<Vec<_>>()
            .join(", ");
        notes.push(format!(
            "Not in the point and kept as they are now (separate subvolumes, e.g. container data): {joined}."
        ));
    }

    let apt_changed = m.apt_changed().cloned();
    Ok(ScanReport {
        id: clean_id,
        point: m,
        packages: diff,
        kernels_now: k_now,
        kernels_then: k_then,
        kernel_running: running,
        boot_loader: "The boot loader and the EFI system partition stay as they are now.".into(),
        notes,
        apt_changed,
    })
}

pub fn status_json(ctx: &Ctx, helper: Value) -> Value {
    let cfg = config::load(&ctx.root);
    let (eng_kind, eng_why) = detect_engine(ctx);
    let pts = index_all_oldest_first(ctx);
    let (total, free) = ctx.disk();
    let fl = floor_bytes(&cfg, total);
    let limit = if cfg.max_percent > 0 {
        Some(((total as u128 * cfg.max_percent as u128) / 100) as u64)
    } else {
        None
    };
    let usage = read_json_object(&ctx.p(names::STATE_DIR).join("usage.json")).unwrap_or_default();
    let used_bytes = usage.get("bytes").cloned().unwrap_or(Value::Null);
    let used_measured = usage.get("time").cloned().unwrap_or(Value::Null);
    let newest = pts.last().map(PointMeta::to_value).unwrap_or(Value::Null);
    let pending = boot_pending(ctx).map(Value::Object).unwrap_or(Value::Null);
    let running = boot_running(ctx).map(Value::Object).unwrap_or(Value::Null);
    let last_result = boot_last_result(ctx)
        .map(Value::Object)
        .unwrap_or(Value::Null);

    json!({
        "app": names::APP,
        "name": names::NAME,
        "version": names::VERSION,
        "protection": cfg.enabled,
        "settings": Value::Object(cfg.to_json_map(true)),
        "engine": eng_kind,
        "engine_why": eng_why,
        "points": pts.len(),
        "newest": newest,
        "disk": {
            "total": total,
            "free": free,
            "floor": fl,
            "limit": limit,
        },
        "used_bytes": used_bytes,
        "used_measured": used_measured,
        "pending": pending,
        "running": running,
        "last_result": last_result,
        "helper": helper,
    })
}

fn would_prune(cfg: &RestoreConfig, pts: &[PointMeta]) -> Vec<String> {
    let extra = (pts.len() as i64) + 1 - cfg.keep_count;
    if extra <= 0 {
        return Vec::new();
    }
    let mut candidates: Vec<&PointMeta> = pts
        .iter()
        .filter(|m| !m.pinned && m.r#type != names::MANUAL)
        .collect();
    candidates.extend(pts.iter().filter(|m| !m.pinned && m.r#type == names::MANUAL));
    candidates
        .into_iter()
        .take(extra as usize)
        .map(|m| m.id.clone())
        .collect()
}

pub fn plan_json(ctx: &Ctx, op: &str, args: &[String]) -> Result<Value, PlanErr> {
    let cfg = config::load(&ctx.root);
    let (total, free) = ctx.disk();
    let fl = floor_bytes(&cfg, total);
    let pts = index_all_oldest_first(ctx);
    match op {
        "create" => {
            let mut why: Option<String> = None;
            if !cfg.enabled {
                why = Some("system protection is off".into());
            } else if free < fl.saturating_add(GB) {
                let has_auto = pts.iter().any(|m| m.r#type != names::MANUAL && !m.pinned);
                if !has_auto {
                    why = Some(format!(
                        "not enough free space ({:.1} GB free, {:.1} GB must stay free)",
                        free as f64 / GB as f64,
                        fl as f64 / GB as f64
                    ));
                }
            }
            let note = if let Some(last) = pts.last() {
                format!("only files changed since {} are stored", last.id)
            } else {
                "the first point is a full copy of the system (everything but personal folders)"
                    .into()
            };
            Ok(json!({
                "op": "create",
                "allowed": why.is_none(),
                "why": why,
                "first_point": pts.is_empty(),
                "engine": detect_engine(ctx).0,
                "free": free,
                "floor": fl,
                "note": note,
                "would_prune_after": would_prune(&cfg, &pts),
            }))
        }
        "restore" => {
            if args.len() != 1 {
                return Err(PlanErr::Invalid(Invalid(
                    "--plan restore takes one restore point id".into(),
                )));
            }
            let rep = scan(ctx, &args[0]).map_err(|f| {
                if f.kind == "Invalid" {
                    PlanErr::Invalid(Invalid(f.message))
                } else {
                    PlanErr::Failure(f)
                }
            })?;
            let mut obj = rep.to_json();
            if let Some(map) = obj.as_object_mut() {
                map.insert("op".into(), json!("restore"));
                map.insert("allowed".into(), json!(free >= GB));
                map.insert(
                    "why".into(),
                    if free >= GB {
                        Value::Null
                    } else {
                        json!("less than 1 GB free")
                    },
                );
                map.insert(
                    "pending".into(),
                    boot_pending(ctx).map(Value::Object).unwrap_or(Value::Null),
                );
            }
            Ok(obj)
        }
        "delete" => {
            if args.is_empty() {
                return Err(PlanErr::Invalid(Invalid(
                    "--plan delete takes restore point ids".into(),
                )));
            }
            let pend_id = boot_pending(ctx)
                .and_then(|p| p.get("id").and_then(Value::as_str).map(ToString::to_string));
            let mut out = Vec::with_capacity(args.len());
            let mut all_exist = true;
            for i in args {
                let clean = names::check_id(i).map_err(PlanErr::Invalid)?;
                let m = index_get(ctx, &clean).map_err(PlanErr::Invalid)?;
                let exists = m.is_some();
                if !exists {
                    all_exist = false;
                }
                out.push(json!({
                    "id": clean,
                    "exists": exists,
                    "pinned": m.as_ref().map(|x| x.pinned).unwrap_or(false),
                    "description": m.as_ref().map(|x| x.description.clone()),
                    "scheduled_restore": pend_id.as_deref() == Some(clean.as_str()),
                }));
            }
            Ok(json!({
                "op": "delete",
                "points": out,
                "allowed": all_exist,
            }))
        }
        "configure" => {
            let mut changes = Map::new();
            for a in args {
                let Some((k, v)) = a.split_once('=') else {
                    return Err(PlanErr::Invalid(Invalid(
                        "--plan configure takes KEY=VALUE".into(),
                    )));
                };
                changes.insert(k.to_string(), config::parse_value(k, v).map_err(PlanErr::Invalid)?);
            }
            let checked = config::check(&changes).map_err(PlanErr::Invalid)?;
            let mut new_cfg = cfg.clone();
            new_cfg.apply_checked(&checked);
            Ok(json!({
                "op": "configure",
                "changes": Value::Object(changes),
                "settings": Value::Object(new_cfg.to_json_map(false)),
                "would_prune_after": would_prune(&new_cfg, &pts),
            }))
        }
        _ => Err(PlanErr::Invalid(Invalid(
            "--plan takes create, restore ID, delete ID... or configure KEY=VALUE...".into(),
        ))),
    }
}

#[derive(Debug)]
pub enum PlanErr {
    Invalid(Invalid),
    Failure(Failure),
}

/// Build an in-memory standalone sample dataset (only used with `--standalone` when
/// no real points exist or explicitly requested, never writing to the real system).
pub fn standalone_demo_points() -> Vec<PointMeta> {
    let base = 1_790_000_000.0_f64;
    let specs: &[(&str, &str, &str, bool, f64)] = &[
        ("20260922-001300", "Before installing tool-d", "Install", false, base + 7.0 * 3600.0),
        ("20260921-231300", "Before the big change", "Manual", true, base + 6.0 * 3600.0),
        ("20260921-221300", "Before a driver change", "Driver", false, base + 5.0 * 3600.0),
        ("20260921-211300", "Before updating 4 packages", "Update", false, base + 4.0 * 3600.0),
        ("20260921-201300", "Weekly point", "Scheduled", false, base + 3.0 * 3600.0),
        ("20260921-191300", "Before installing tool-c", "Install", false, base + 2.0 * 3600.0),
        ("20260921-181300", "Clean system", "Manual", false, base + 1.0 * 3600.0),
    ];
    specs
        .iter()
        .map(|&(id, desc, ptype, pinned, ts)| PointMeta {
            id: id.into(),
            time: ts,
            created: format!(
                "{}-{}-{}T{}:{}:{}",
                &id[0..4],
                &id[4..6],
                &id[6..8],
                &id[9..11],
                &id[11..13],
                &id[13..15]
            ),
            description: desc.into(),
            r#type: ptype.into(),
            pinned,
            complete: true,
            kernels: vec!["6.8.0-50-generic".into()],
            nested_subvolumes: Vec::new(),
            extra: Map::new(),
        })
        .collect()
}

pub fn standalone_demo_scan(point: &PointMeta) -> ScanReport {
    ScanReport {
        id: point.id.clone(),
        point: point.clone(),
        packages: Some(PkgDiff {
            removed: vec![
                PkgEntry {
                    name: "tool-c".into(),
                    version: "3.0".into(),
                },
                PkgEntry {
                    name: "tool-z".into(),
                    version: "9.9".into(),
                },
            ],
            added: vec![PkgEntry {
                name: "tool-b".into(),
                version: "2.0".into(),
            }],
            changed: Vec::new(),
        }),
        kernels_now: vec!["6.8.0-50-generic".into()],
        kernels_then: vec!["6.8.0-50-generic".into()],
        kernel_running: "6.8.0-50-generic".into(),
        boot_loader: "The boot loader and the EFI system partition stay as they are now.".into(),
        notes: vec![
            "Programs and drivers installed after this point are removed; ones removed after it come back.".into(),
            "Your personal files (documents, pictures, settings in your home folder) are not changed.".into(),
            "The computer restarts, restores the system files at the start, then restarts once more.".into(),
            "A restore point of the current system is made first, so you can undo the restore.".into(),
        ],
        apt_changed: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dpkg_parse_and_diff() {
        let now_txt = "Package: tool-a\nStatus: install ok installed\nArchitecture: amd64\nVersion: 2.0\n\nPackage: tool-c\nStatus: install ok installed\nArchitecture: amd64\nVersion: 3.0\n";
        let then_txt = "Package: tool-a\nStatus: install ok installed\nArchitecture: amd64\nVersion: 1.0\n\nPackage: tool-b\nStatus: install ok installed\nArchitecture: amd64\nVersion: 2.0\n";
        let now = parse_dpkg_status(now_txt);
        let then = parse_dpkg_status(then_txt);
        let d = diff_packages(&now, &then);
        assert_eq!(d.removed.len(), 1);
        assert_eq!(d.removed[0].name, "tool-c");
        assert_eq!(d.added.len(), 1);
        assert_eq!(d.added[0].name, "tool-b");
        assert_eq!(d.changed.len(), 1);
        assert_eq!(d.changed[0].name, "tool-a");
        assert_eq!(d.changed[0].now, "2.0");
        assert_eq!(d.changed[0].then, "1.0");
    }

    fn fake(tag: &str, mountinfo: &str) -> (Ctx, PathBuf) {
        let dir = std::env::temp_dir().join(format!("nfua-restore-data-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("proc/self")).unwrap();
        fs::write(dir.join("proc/self/mountinfo"), mountinfo).unwrap();
        let ctx = Ctx {
            root: dir.to_string_lossy().into_owned(),
            proc_dir: dir.join("proc").to_string_lossy().into_owned(),
            uname_override: Some("7.3.8-nfua2".into()),
            disk_override: Some((100 * GB, 50 * GB)),
        };
        (ctx, dir)
    }

    #[test]
    fn a_trial_start_is_the_btrfs_engine_with_its_snapshot_named() {
        let (ctx, dir) = fake("trial", "1 0 0:30 / / rw - overlay overlay rw\n");
        fs::create_dir_all(dir.join("run/nfua-snap")).unwrap();
        fs::write(dir.join("run/nfua-snap/active.json"), r#"{"id": "20261209-211400", "mode": "trial"}"#).unwrap();
        let (kind, why) = detect_engine(&ctx);
        assert_eq!(kind, "btrfs");
        assert!(why.contains("20261209-211400") && why.contains("trial"));
        assert_eq!(trial_id(&ctx).as_deref(), Some("20261209-211400"));
        fs::write(dir.join("run/nfua-snap/active.json"), r#"{"id": "../x"}"#).unwrap();
        assert!(trial_id(&ctx).is_none());
        assert_eq!(detect_engine(&ctx).0, "rsync");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_helpers_new_record_fields_are_read() {
        let v = json!({
            "id": "20261209-211400", "time": 1.0, "created": "2026-12-09T21:14:00", "description": "x",
            "type": "Undo", "pinned": false, "complete": true, "label": "@broken-20261209-211400",
            "boot": {"known_good": true},
            "apt": {"changed": {"added": [], "removed": [], "changed": [["a:amd64", "1", "2"]]}},
        });
        let m = PointMeta::from_map(v.as_object().unwrap().clone()).unwrap();
        assert_eq!(m.label(), Some("@broken-20261209-211400"));
        assert_eq!(m.known_good(), Some(true));
        assert_eq!(m.apt_changed().unwrap()["changed"][0][2], "2");
        // Round trip keeps them for the window.
        assert_eq!(m.to_value()["label"], "@broken-20261209-211400");
    }

    #[test]
    fn test_decode_octal_escapes() {
        assert_eq!(decode_octal_escapes("/mnt/My\\040Drive"), "/mnt/My Drive");
    }
}
