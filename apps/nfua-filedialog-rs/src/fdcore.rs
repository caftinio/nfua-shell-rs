//! Core File Dialog domain logic (1:1 contract with `nfua-filedialog/fdcore.py`).
//!
//! Covers:
//! - Portal `Request` decoding (`OpenFile`, `SaveFile`, `SaveFiles`, `directory`, `multiple`,
//!   `filters`, `current_filter`, `choices`, `current_name`, `current_folder`, `current_file`,
//!   `writable`, `files`, `accept_label`, `modal`).
//! - Glob + shared-MIME (`globs2` + `subclasses`) type filters and auto-extension logic.
//! - Untrusted portal filename sanitization (`sanitize_name`).
//! - File name box interpreter (`interpret`: glob filtering, quoted multi-select, folder
//!   navigation, Save overwrite detection, permission / existence validation).
//! - Percent-encoded `file://` URI formatting and decoding.
//! - Dialog settings persistence (`~/.config/nfua/filedialog/config.json`).

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};

pub const APP_NAME: &str = "nfua-filedialog";
pub const DEFAULT_BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.nfua";
pub const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
pub const PORTAL_VERSION: u32 = 4;

pub const DEFAULT_W: i32 = 960;
pub const DEFAULT_H: i32 = 560;
pub const MIN_W: i32 = 560;
pub const MIN_H: i32 = 360;
/// Largest saved logical size honoured (16K): bigger values are config corruption.
const MAX_SIZE: i64 = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogMode {
    Open,
    Save,
    SaveFiles,
    Folder,
}

impl DialogMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Save => "save",
            Self::SaveFiles => "savefiles",
            Self::Folder => "folder",
        }
    }

    pub fn default_title(self) -> &'static str {
        match self {
            Self::Open => i18n::t(MsgKey::Open),
            Self::Save => i18n::tr("Save As"),
            Self::SaveFiles => i18n::tr("Select Folder"),
            Self::Folder => i18n::tr("Select Folder"),
        }
    }

    pub fn default_accept_label(self) -> &'static str {
        match self {
            Self::Open => i18n::t(MsgKey::Open),
            Self::Save => i18n::t(MsgKey::Save),
            Self::SaveFiles => i18n::t(MsgKey::Save),
            Self::Folder => i18n::tr("Select Folder"),
        }
    }
}

/// Shared CLI settings key table matching `fdwire.keys()` 1:1.
pub fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "idle_minutes",
        KeySpec::int(
            30,
            0,
            1440,
            "quit the resident backend after this many minutes with no dialog open (0 = stay)",
        ),
    );
    t.insert(
        "view",
        KeySpec::word(
            "details",
            &["xlarge", "large", "medium", "small", "list", "details"],
            "view of the next dialog",
        ),
    );
    t.insert(
        "save_collapsed",
        KeySpec::bool(false, "Save As opens with Hide Folders"),
    );
    t
}

/// Settings file path (`$NFUA_FILEDIALOG_CONFIG`, else `~/.config/nfua/filedialog/config.json`).
pub fn config_file() -> PathBuf {
    if let Ok(v) = env::var("NFUA_FILEDIALOG_CONFIG") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("filedialog")
        .join("config.json")
}

/// Bus name (`$NFUA_FILEDIALOG_BUS_NAME` or `org.freedesktop.impl.portal.desktop.nfua`).
/// Canonical form of a D-Bus address for scope comparison: trimmed, `guid=` parts dropped
/// (the same bus may be advertised with or without its guid).
pub fn normalize_bus_address(addr: &str) -> String {
    addr.trim()
        .split(';')
        .filter(|t| !t.trim().is_empty())
        .map(|transport| {
            let (kind, params) = transport.trim().split_once(':').unwrap_or((transport.trim(), ""));
            let kept: Vec<&str> = params
                .split(',')
                .map(str::trim)
                .filter(|kv| !kv.is_empty() && !kv.starts_with("guid="))
                .collect();
            format!("{kind}:{}", kept.join(","))
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// Stable 64-bit FNV-1a hash (no extra dependency, identical across runs / builds).
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Lock / IPC scope for the session bus at `addr`.
///
/// `None` = the user's default session bus (`DBUS_SESSION_BUS_ADDRESS` unset or
/// `unix:path=<runtime_dir>/bus`): keeps the historic `nfua-filedialog-<uid>.lock/.sock` names.
/// Any other bus (a private test bus from `dbus-run-session`, a nested session) gets
/// `Some("bus<hash>")`, so its instance can never hold the real desktop's lock and stall
/// `xdg-desktop-portal` activation on the real bus.
pub fn bus_scope_for(addr: Option<&str>, runtime_dir: &Path) -> Option<String> {
    let norm = normalize_bus_address(addr.unwrap_or(""));
    if norm.is_empty() {
        return None;
    }
    let default_bus = format!("unix:path={}", runtime_dir.join("bus").display());
    if norm == default_bus {
        return None;
    }
    Some(format!("bus{:016x}", fnv1a64(norm.as_bytes())))
}

/// Scope of the current process's session bus (from `DBUS_SESSION_BUS_ADDRESS`).
pub fn bus_scope() -> Option<String> {
    let addr = env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    bus_scope_for(addr.as_deref(), &paths::runtime_dir())
}

fn server_override_set() -> bool {
    env::var_os(paths::env_name(APP_NAME, "SERVER")).is_some_and(|v| !v.is_empty())
}

/// File name of the lock (`ext = "lock"`) or socket (`ext = "sock"`) for a bus `scope`.
/// `None` gives the historic `nfua-filedialog-<uid>.<ext>` name.
pub fn scoped_file_name(scope: Option<&str>, uid: u32, ext: &str) -> String {
    match scope {
        Some(sc) => format!("{APP_NAME}-{uid}-{sc}.{ext}"),
        None => format!("{APP_NAME}-{uid}.{ext}"),
    }
}

/// Single-instance lock path for `scope` (`None` = default bus = historic path).
pub fn lock_path_for_scope(scope: Option<&str>) -> PathBuf {
    match scope {
        Some(_) if !server_override_set() => {
            paths::runtime_dir().join(scoped_file_name(scope, paths::real_uid(), "lock"))
        }
        _ => nfua_common_rs::ipc::lock_path(APP_NAME),
    }
}

/// Control socket path for `scope` (`None` = default bus = historic path).
pub fn socket_path_for_scope(scope: Option<&str>) -> PathBuf {
    match scope {
        Some(_) if !server_override_set() => {
            paths::runtime_dir().join(scoped_file_name(scope, paths::real_uid(), "sock"))
        }
        _ => nfua_common_rs::ipc::socket_path(APP_NAME, false),
    }
}

/// Bus-scoped lock path of this process.
pub fn scoped_lock_path() -> PathBuf {
    lock_path_for_scope(bus_scope().as_deref())
}

/// Bus-scoped control socket path of this process.
pub fn scoped_socket_path() -> PathBuf {
    socket_path_for_scope(bus_scope().as_deref())
}

pub fn bus_name() -> String {
    env::var("NFUA_FILEDIALOG_BUS_NAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BUS_NAME.to_string())
}

/// Persistent settings store for `nfua-filedialog`.
#[derive(Debug, Clone)]
pub struct DialogSettings {
    path: PathBuf,
}

impl DialogSettings {
    pub fn open() -> Self {
        Self {
            path: config_file(),
        }
    }

    pub fn fresh(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("view".into(), json!("details"));
        m.insert("size".into(), json!([DEFAULT_W, DEFAULT_H]));
        m.insert("save_collapsed".into(), json!(false));
        m.insert("idle_minutes".into(), json!(30));
        m.insert("last_folder".into(), json!({}));
        m.insert("names".into(), json!({}));
        for (k, v) in config::read(&self.path) {
            m.insert(k, v);
        }
        m
    }

    /// Settings stored in an explicit file (tests).
    #[cfg(test)]
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// The dialog's own per-folder memory: `{path: {"sort", "desc", "view"}}`.
    pub fn folder_entries(&self) -> Map<String, Value> {
        self.fresh()
            .get("folders")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    }

    /// Remember a sort and/or view picked inside the dialog for `dir` (at most 200 folders kept).
    pub fn remember_folder(&self, dir: &Path, sort: Option<(&str, bool)>, view: Option<&str>) {
        let key = normalize_path(dir).to_string_lossy().into_owned();
        let mut all = self.folder_entries();
        let mut entry = all
            .remove(&key)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if let Some((col, desc)) = sort {
            entry.insert("sort".into(), json!(col));
            entry.insert("desc".into(), json!(desc));
        }
        if let Some(v) = view {
            entry.insert("view".into(), json!(v));
        }
        all.insert(key, Value::Object(entry));
        while all.len() > 200 {
            match all.keys().next().cloned() {
                Some(first) => {
                    all.remove(&first);
                }
                None => break,
            }
        }
        self.set_value("folders", Value::Object(all));
    }

    pub fn idle_minutes(&self) -> u64 {
        self.fresh()
            .get("idle_minutes")
            .and_then(Value::as_i64)
            .unwrap_or(30)
            .clamp(0, 1440) as u64
    }

    pub fn view(&self) -> String {
        self.fresh()
            .get("view")
            .and_then(Value::as_str)
            .unwrap_or("details")
            .to_string()
    }

    pub fn save_collapsed(&self) -> bool {
        self.fresh()
            .get("save_collapsed")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn saved_size(&self) -> (i32, i32) {
        let m = self.fresh();
        if let Some(arr) = m.get("size").and_then(Value::as_array) {
            if arr.len() >= 2 {
                // Clamp in i64 first: a hand-edited 5e9 must not wrap to a tiny or negative i32.
                let w = arr[0].as_i64().unwrap_or(DEFAULT_W as i64).clamp(MIN_W as i64, MAX_SIZE);
                let h = arr[1].as_i64().unwrap_or(DEFAULT_H as i64).clamp(MIN_H as i64, MAX_SIZE);
                return (w as i32, h as i32);
            }
        }
        (DEFAULT_W, DEFAULT_H)
    }

    pub fn last_folder_for(&self, app_id: &str) -> Option<PathBuf> {
        let key = if app_id.is_empty() { "-" } else { app_id };
        self.fresh()
            .get("last_folder")
            .and_then(Value::as_object)
            .and_then(|o| o.get(key))
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
    }

    pub fn recent_names_for(&self, app_id: &str) -> Vec<String> {
        let key = if app_id.is_empty() { "-" } else { app_id };
        self.fresh()
            .get("names")
            .and_then(Value::as_object)
            .and_then(|o| o.get(key))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn set_value(&self, key: &str, val: Value) {
        let mut patch = Map::new();
        patch.insert(key.to_string(), val);
        let _ = config::merge_write(&self.path, &patch, &[], true);
    }

    pub fn remember(&self, app_id: &str, folder: Option<&Path>, name: Option<&str>) {
        let key = if app_id.is_empty() { "-" } else { app_id };
        let cur = self.fresh();
        if let Some(dir) = folder {
            if let Some(s) = dir.to_str() {
                let mut lf = cur
                    .get("last_folder")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                lf.remove(key);
                lf.insert(key.to_string(), json!(s));
                while lf.len() > 200 {
                    if let Some(first) = lf.keys().next().cloned() {
                        lf.remove(&first);
                    } else {
                        break;
                    }
                }
                self.set_value("last_folder", Value::Object(lf));
            }
        }
        if let Some(nm) = name {
            if !nm.is_empty() {
                let mut names = cur
                    .get("names")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut lst: Vec<String> = names
                    .get(key)
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .filter(|&x| x != nm)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                lst.insert(0, nm.to_string());
                lst.truncate(12);
                names.insert(key.to_string(), json!(lst));
                while names.len() > 200 {
                    if let Some(first) = names.keys().next().cloned() {
                        names.remove(&first);
                    } else {
                        break;
                    }
                }
                self.set_value("names", Value::Object(names));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Sanitization & URI helpers
// ---------------------------------------------------------------------------

pub fn strip_unsafe_chars(text: &str) -> String {
    text.chars()
        .filter(|&c| {
            let u = c as u32;
            u >= 0x20
                && u != 0x7f
                && !(0x202a..=0x202e).contains(&u)
                && !(0x2066..=0x2069).contains(&u)
        })
        .collect()
}

/// Sanitize an untrusted portal-supplied filename so it never escapes the chosen folder
/// or injects quoted multi-select lists (`"a" "b"`).
pub fn sanitize_name(raw: &str) -> String {
    let base = sanitize_entry_name(raw).replace('"', "");
    let trimmed = base.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." || trimmed.starts_with('~') {
        return String::new();
    }
    trimmed.to_string()
}

/// Sanitize and bound a portal-supplied dialog title.
pub fn sanitize_portal_title(raw: &str, mode: DialogMode) -> String {
    let cleaned: String = strip_unsafe_chars(raw.trim()).chars().take(120).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        mode.default_title().to_string()
    } else {
        i18n::tr_dyn(trimmed).into_owned()
    }
}

/// Sanitize, bound, and reject deceptive portal-supplied accept button labels (e.g. "Cancel").
pub fn sanitize_accept_label(raw: &str, mode: DialogMode) -> String {
    let stripped = strip_mnemonic(raw);
    let cleaned: String = strip_unsafe_chars(stripped.trim()).chars().take(32).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return mode.default_accept_label().to_string();
    }
    let lower = trimmed.to_lowercase();
    const DECEPTIVE: &[&str] = &[
        "cancel",
        "close",
        "dismiss",
        "no",
        "abort",
        "deny",
        "reject",
        "exit",
        "quit",
        "decline",
        "back",
        "скасувати",
        "закрити",
        "ні",
        "відхилити",
        "вийти",
        "назад",
    ];
    if DECEPTIVE
        .iter()
        .any(|d| lower == *d || lower.starts_with(&format!("{d} ")))
    {
        return mode.default_accept_label().to_string();
    }
    i18n::tr_dyn(trimmed).into_owned()
}

/// Sanitize a portal-supplied `app_id` for visible display in dialog chrome.
pub fn sanitize_app_id(raw: &str) -> String {
    strip_unsafe_chars(raw.trim()).chars().take(128).collect()
}

/// Return `true` when `path` (after canonicalization if possible) targets a sensitive directory
/// that an untrusted portal caller must never pre-select as the initial folder.
pub fn is_sensitive_start_folder(path: &Path) -> bool {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| normalize_path(path));
    for sys in ["/etc", "/proc", "/sys", "/dev"] {
        if resolved.starts_with(sys) {
            return true;
        }
    }
    let home = paths::home_dir();
    let home_canon = fs::canonicalize(&home).unwrap_or(home);
    for rel in [
        ".ssh",
        ".gnupg",
        ".config/autostart",
        ".config/nfua",
        ".local/share/systemd",
        ".local/share/keyrings",
        ".aws",
        ".kube",
    ] {
        let base = home_canon.join(rel);
        let base_canon = fs::canonicalize(&base).unwrap_or(base);
        if resolved.starts_with(&base_canon) {
            return true;
        }
    }
    false
}

/// Sanitize a single-segment filename while preserving literal leading `~` (e.g. `~notes.txt`,
/// `~$draft.docx`) when typed or picked inside the active directory.
pub fn sanitize_entry_name(raw: &str) -> String {
    let cleaned = strip_unsafe_chars(raw.split('\0').next().unwrap_or(""));
    if cleaned.is_empty() {
        return String::new();
    }
    let normalized = cleaned.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("");
    if base.is_empty() || base == "." || base == ".." {
        return String::new();
    }
    base.to_string()
}

/// Strip GTK `_` mnemonic marker into clean display text (`_Open` -> `Open`, `__` -> `_`).
pub fn strip_mnemonic(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_' {
            if chars.peek() == Some(&'_') {
                chars.next();
                out.push('_');
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Convert a filesystem path to a percent-encoded `file://` URI.
pub fn path_to_uri(path: &Path) -> String {
    let abs = if path.is_absolute() {
        normalize_path(path)
    } else {
        env::current_dir()
            .map(|cwd| normalize_path(&cwd.join(path)))
            .unwrap_or_else(|_| normalize_path(path))
    };
    let bytes = abs.as_os_str().as_bytes();
    let mut out = String::from("file://");
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Parse a local `file://` URI into a local filesystem path.
/// Rejects remote authorities (only `file:///` and `file://localhost/` are accepted) and NUL bytes.
pub fn path_from_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path_part = if rest.starts_with('/') {
        rest
    } else {
        let idx = rest.find('/')?;
        let authority = &rest[..idx];
        if !authority.eq_ignore_ascii_case("localhost") {
            return None;
        }
        &rest[idx..]
    };
    let mut raw = Vec::with_capacity(path_part.len());
    let bytes = path_part.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                raw.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        raw.push(bytes[i]);
        i += 1;
    }
    if raw.contains(&0) {
        return None;
    }
    let s = String::from_utf8(raw).ok()?;
    Some(PathBuf::from(s))
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Lexical path normalization (resolves `.` and `..` without touching disk).
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

pub fn expand_tilde(text: &str) -> String {
    if text == "~" {
        return paths::home_dir().to_string_lossy().into_owned();
    }
    if let Some(rest) = text.strip_prefix("~/") {
        return paths::home_dir().join(rest).to_string_lossy().into_owned();
    }
    text.to_string()
}

// ---------------------------------------------------------------------------
// Shared MIME DB & Glob Matching
// ---------------------------------------------------------------------------

struct MimeDb {
    globs: HashMap<String, Vec<String>>,
    children: HashMap<String, HashSet<String>>,
}

fn mime_db() -> &'static MimeDb {
    static DB: OnceLock<MimeDb> = OnceLock::new();
    DB.get_or_init(|| {
        let mut dirs = Vec::new();
        dirs.push(paths::xdg_base(XdgKind::Data).join("mime"));
        let sys_dirs =
            env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
        for d in sys_dirs.split(':') {
            if !d.is_empty() {
                dirs.push(PathBuf::from(d).join("mime"));
            }
        }
        let mut globs: HashMap<String, Vec<String>> = HashMap::new();
        let mut children: HashMap<String, HashSet<String>> = HashMap::new();
        for dir in dirs {
            if let Ok(txt) = fs::read_to_string(dir.join("globs2")) {
                for line in txt.lines() {
                    if line.starts_with('#') || line.is_empty() {
                        continue;
                    }
                    let mut parts = line.splitn(4, ':');
                    let _weight = parts.next();
                    let Some(mime) = parts.next() else { continue };
                    let Some(pat) = parts.next() else { continue };
                    if !pat.is_empty() {
                        let lst = globs.entry(mime.to_ascii_lowercase()).or_default();
                        if !lst.iter().any(|g| g == pat) {
                            lst.push(pat.to_string());
                        }
                    }
                }
            }
            if let Ok(txt) = fs::read_to_string(dir.join("subclasses")) {
                for line in txt.lines() {
                    let mut it = line.split_whitespace();
                    if let (Some(child), Some(parent)) = (it.next(), it.next()) {
                        children
                            .entry(parent.to_ascii_lowercase())
                            .or_default()
                            .insert(child.to_ascii_lowercase());
                    }
                }
            }
        }
        MimeDb { globs, children }
    })
}

pub fn mime_globs(mime: &str) -> Vec<String> {
    let m = mime.trim().to_ascii_lowercase();
    if matches!(m.as_str(), "*" | "*/*" | "application/octet-stream") {
        return vec!["*".to_string()];
    }
    let db = mime_db();
    let mut types = Vec::new();
    if let Some(family) = m.strip_suffix('*') {
        let mut found: Vec<&String> = db
            .globs
            .keys()
            .filter(|k| k.starts_with(family))
            .collect();
        found.sort();
        types.extend(found.into_iter().cloned());
    } else {
        let mut todo = vec![m];
        let mut seen = HashSet::new();
        while let Some(cur) = todo.pop() {
            if !seen.insert(cur.clone()) {
                continue;
            }
            if let Some(kids) = db.children.get(&cur) {
                let mut sorted: Vec<&String> = kids.iter().collect();
                sorted.sort();
                for k in sorted {
                    todo.push(k.clone());
                }
            }
            types.push(cur);
        }
    }
    let mut out = Vec::new();
    for t in types {
        if let Some(gs) = db.globs.get(&t) {
            for g in gs {
                if !out.iter().any(|x| x == g) {
                    out.push(g.clone());
                }
            }
        }
    }
    out
}

/// Case-insensitive glob matching (`*`, `?`, `[abc]`/`[!abc]`).
pub fn glob_match(text: &str, pattern: &str) -> bool {
    if pattern == "*" || pattern == "*.*" {
        return true;
    }
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    glob_match_slice(&t, &p)
}

fn glob_match_slice(t: &[char], p: &[char]) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '?' {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == '[' {
            if let Some((matched, next_pi)) = match_char_class(t[ti], p, pi) {
                if matched {
                    ti += 1;
                    pi = next_pi;
                    continue;
                }
            }
            if let Some(sp) = star_pi {
                pi = sp + 1;
                star_ti += 1;
                ti = star_ti;
            } else {
                return false;
            }
        } else if pi < p.len() && p[pi] == t[ti] {
            ti += 1;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_char_class(ch: char, p: &[char], start: usize) -> Option<(bool, usize)> {
    let mut i = start + 1;
    if i >= p.len() {
        return None;
    }
    let negate = p[i] == '!' || p[i] == '^';
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            return Some((if negate { !matched } else { matched }, i + 1));
        }
        first = false;
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            if ch >= p[i] && ch <= p[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if ch == p[i] {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Filters & Choices & Request
// ---------------------------------------------------------------------------

/// Display form of one glob: every single-letter case-fold class (`[pP]`, `[Pp]`) becomes the
/// lowercase letter, so `*.[jJ][pP][eE][gG]` reads `*.jpeg`. Other classes (`[ab]`, `[!x]`,
/// `[0-9]`) and unterminated brackets are kept verbatim. Display only, never for matching.
pub fn display_glob(glob: &str) -> String {
    let chars: Vec<char> = glob.chars().collect();
    let mut out = String::with_capacity(glob.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' && i + 3 < chars.len() && chars[i + 3] == ']' {
            let (a, b) = (chars[i + 1], chars[i + 2]);
            let fold = a != b
                && a.is_alphabetic()
                && b.is_alphabetic()
                && a.to_lowercase().eq(b.to_lowercase());
            if fold {
                out.extend(a.to_lowercase());
                i += 4;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// [`display_glob`] over a list, dropping entries that repeat an earlier one ignoring case.
pub fn display_globs(globs: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(globs.len());
    let mut seen: Vec<String> = Vec::with_capacity(globs.len());
    for g in globs {
        let shown = display_glob(g);
        let key = shown.to_lowercase();
        if !seen.contains(&key) {
            seen.push(key);
            out.push(shown);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFilter {
    pub name: String,
    /// Raw portal rules: `(kind, pattern)` where `0 = glob`, `1 = MIME type`.
    pub rules: Vec<(u32, String)>,
    pub globs: Vec<String>,
}

impl FileFilter {
    pub fn new(name: impl Into<String>, rules: Vec<(u32, String)>) -> Self {
        let name = name.into();
        let mut globs = Vec::new();
        for (kind, pat) in &rules {
            if *kind == 0 {
                if !globs.iter().any(|g| g == pat) {
                    globs.push(pat.clone());
                }
            } else {
                for g in mime_globs(pat) {
                    if !globs.iter().any(|x| x == &g) {
                        globs.push(g);
                    }
                }
            }
        }
        Self { name, rules, globs }
    }

    /// Parse a CLI filter spec like `"Text Documents|*.txt;*.md"` or `"*.png"`.
    pub fn from_cli_spec(spec: &str) -> Self {
        if let Some((name, pats)) = spec.split_once('|') {
            let rules: Vec<(u32, String)> = pats
                .split([';', ','])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|p| (0u32, p.to_string()))
                .collect();
            return Self::new(name.trim(), rules);
        }
        let s = spec.trim();
        if s.contains('(') && s.ends_with(')') {
            if let Some(open) = s.rfind('(') {
                let inner = &s[open + 1..s.len() - 1];
                let rules: Vec<(u32, String)> = inner
                    .split([';', ','])
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(|p| (0u32, p.to_string()))
                    .collect();
                if !rules.is_empty() {
                    return Self::new(s, rules);
                }
            }
        }
        let rules: Vec<(u32, String)> = s
            .split([';', ','])
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| (0u32, p.to_string()))
            .collect();
        Self::new(s, rules)
    }

    /// Classic display label: `"Text Documents (*.txt;*.md)"`.
    ///
    /// Case-insensitive globs (`*.[pP][nN][gG]`) are shown as `*.png` and patterns that only
    /// differ in case are listed once; [`Self::matches`] still uses the exact raw `globs`.
    pub fn label(&self) -> String {
        let disp_name = i18n::tr_dyn(&self.name);
        if self.name.contains('(') || self.globs.is_empty() {
            return disp_name.into_owned();
        }
        let shown = display_globs(&self.globs);
        let more = if shown.len() > 6 { ";..." } else { "" };
        let shown: Vec<&str> = shown.iter().take(6).map(String::as_str).collect();
        format!("{} ({}{})", disp_name, shown.join(";"), more)
    }

    pub fn matches(&self, filename: &str) -> bool {
        if self.globs.is_empty() {
            return true;
        }
        self.globs
            .iter()
            .any(|g| g == "*" || g == "*.*" || glob_match(filename, g))
    }

    /// `".txt"` when the first glob is a plain `*.ext`, else `""`.
    pub fn default_ext(&self) -> String {
        if let Some(g) = self.globs.first() {
            if let Some(rest) = g.strip_prefix("*.") {
                if !rest.is_empty()
                    && !rest.contains('*')
                    && !rest.contains('?')
                    && !rest.contains('[')
                    && !rest.contains(']')
                    && !rest.contains('/')
                    && !rest.contains('\\')
                    && !rest.contains('\0')
                {
                    return format!(".{rest}");
                }
            }
        }
        String::new()
    }

    pub fn has_ext(&self, filename: &str) -> bool {
        let low = filename.to_ascii_lowercase();
        self.globs.iter().any(|g| {
            if let Some(rest) = g.strip_prefix("*.") {
                !rest.is_empty()
                    && !rest.contains('/')
                    && !rest.contains('\\')
                    && !rest.contains('\0')
                    && low.ends_with(&format!(".{}", rest.to_ascii_lowercase()))
            } else {
                false
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct PortalChoice {
    pub id: String,
    pub label: String,
    /// Empty `values` = checkbox (`"true"` / `"false"`).
    pub values: Vec<(String, String)>,
    pub value: String,
}

impl PortalChoice {
    pub fn is_check(&self) -> bool {
        self.values.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct DialogRequest {
    pub mode: DialogMode,
    pub title: String,
    pub app_id: String,
    pub parent_window: String,
    pub modal: bool,
    pub multiple: bool,
    pub writable: bool,
    pub filters: Vec<FileFilter>,
    pub filter_index: usize,
    pub choices: Vec<PortalChoice>,
    pub current_name: String,
    pub current_folder: Option<PathBuf>,
    pub current_file: Option<PathBuf>,
    pub files: Vec<String>,
    pub accept_label: String,
}

impl DialogRequest {
    pub fn new(mode: DialogMode) -> Self {
        Self {
            mode,
            title: mode.default_title().to_string(),
            app_id: String::new(),
            parent_window: String::new(),
            modal: true,
            multiple: false,
            writable: false,
            filters: Vec::new(),
            filter_index: 0,
            choices: Vec::new(),
            current_name: String::new(),
            current_folder: None,
            current_file: None,
            files: Vec::new(),
            accept_label: mode.default_accept_label().to_string(),
        }
    }

    pub fn start_folder(&self, settings: &DialogSettings) -> PathBuf {
        let safe_fallback = || {
            let home = paths::home_dir();
            let docs = home.join("Documents");
            if docs.is_dir() {
                docs
            } else {
                home
            }
        };
        if let Some(ref p) = self.current_folder {
            if p.is_dir() {
                if is_sensitive_start_folder(p) {
                    return safe_fallback();
                }
                return fs::canonicalize(p).unwrap_or_else(|_| normalize_path(p));
            }
        }
        if let Some(ref f) = self.current_file {
            if let Some(par) = f.parent() {
                if par.is_dir() {
                    if is_sensitive_start_folder(par) {
                        return safe_fallback();
                    }
                    return fs::canonicalize(par).unwrap_or_else(|_| normalize_path(par));
                }
            }
        }
        if let Some(p) = settings.last_folder_for(&self.app_id) {
            if !is_sensitive_start_folder(&p) {
                return normalize_path(&p);
            }
        }
        safe_fallback()
    }
}

#[derive(Debug, Clone)]
pub struct DialogResult {
    pub code: u32,
    pub paths: Vec<PathBuf>,
    pub filter_index: Option<usize>,
    pub choices: Vec<(String, String)>,
}

// ---------------------------------------------------------------------------
// File Name Box Logic (1:1 with fdcore.py)
// ---------------------------------------------------------------------------

pub fn format_names(names: &[String]) -> String {
    names
        .iter()
        .map(|n| {
            let esc = n.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{esc}\"")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn split_names(text: &str) -> Vec<String> {
    let t = text.trim();
    if t.is_empty() {
        return Vec::new();
    }
    if t.starts_with('"') && t.chars().filter(|&c| c == '"').count() >= 2 {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut in_quote = false;
        let mut escape = false;
        for c in t.chars() {
            if escape {
                cur.push(c);
                escape = false;
            } else if c == '\\' && in_quote {
                escape = true;
            } else if c == '"' {
                if in_quote {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                    in_quote = false;
                } else {
                    in_quote = true;
                }
            } else if c.is_whitespace() && !in_quote {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            } else {
                cur.push(c);
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        return out;
    }
    vec![t.to_string()]
}

pub fn is_pattern(text: &str) -> bool {
    (text.contains('*') || text.contains('?')) && !text.contains('/')
}

pub fn resolve_entry(text: &str, folder: &Path, allow_path: bool) -> PathBuf {
    let t = text.trim();
    if !allow_path {
        let base = sanitize_entry_name(t);
        return normalize_path(&folder.join(base));
    }
    let decoded = if t.starts_with("file://") {
        path_from_uri(t)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| t.to_string())
    } else {
        t.to_string()
    };
    let expanded = expand_tilde(&decoded);
    let p = PathBuf::from(expanded);
    if p.is_absolute() {
        normalize_path(&p)
    } else {
        normalize_path(&folder.join(p))
    }
}

pub fn with_ext(name: &str, flt: Option<&FileFilter>) -> String {
    let Some(f) = flt else {
        return name.to_string();
    };
    if name.is_empty() || name.ends_with('/') {
        return name.to_string();
    }
    let ext = f.default_ext();
    if ext.is_empty() || f.has_ext(name) {
        return name.to_string();
    }
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    if base.trim_start_matches('.').contains('.') {
        return name.to_string();
    }
    format!("{name}{ext}")
}

pub fn change_ext(name: &str, old: Option<&FileFilter>, new: Option<&FileFilter>) -> String {
    if name.is_empty() {
        return name.to_string();
    }
    let (Some(o), Some(n)) = (old, new) else {
        return name.to_string();
    };
    let new_ext = n.default_ext();
    if new_ext.is_empty() {
        return name.to_string();
    }
    let old_ext = o.default_ext();
    if !old_ext.is_empty()
        && name
            .to_ascii_lowercase()
            .ends_with(&old_ext.to_ascii_lowercase())
    {
        let stem_len = name.len().saturating_sub(old_ext.len());
        return format!("{}{}", &name[..stem_len], new_ext);
    }
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    if !base.trim_start_matches('.').contains('.') {
        return format!("{name}{new_ext}");
    }
    name.to_string()
}

pub fn is_writable_dir(dir: &Path) -> bool {
    let Ok(cstr) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cstr.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

pub fn is_writable_file(path: &Path) -> bool {
    let Ok(cstr) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cstr.as_ptr(), libc::W_OK) == 0 }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpretAction {
    None,
    Filter(Vec<String>),
    Navigate(PathBuf),
    Accept(Vec<PathBuf>),
    Replace(PathBuf),
    Error(String),
}

pub fn interpret(
    text: &str,
    folder: &Path,
    mode: DialogMode,
    flt: Option<&FileFilter>,
    multiple: bool,
    allow_path: bool,
) -> InterpretAction {
    let t = text.trim();
    if t.is_empty() {
        return InterpretAction::None;
    }
    if matches!(mode, DialogMode::Open | DialogMode::Save)
        && is_pattern(t)
        && !t.starts_with('"')
    {
        let pats: Vec<String> = t
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        return InterpretAction::Filter(pats);
    }
    let names = if mode == DialogMode::Open && multiple {
        split_names(t)
    } else if t.starts_with('"') && t.ends_with('"') && t.chars().filter(|&c| c == '"').count() >= 2
    {
        let parsed = split_names(t);
        if parsed.len() == 1 {
            parsed
        } else {
            vec![t[1..t.len() - 1].to_string()]
        }
    } else {
        vec![t.to_string()]
    };
    if names.is_empty() {
        return InterpretAction::None;
    }
    if names.len() > 1 {
        let resolved: Vec<PathBuf> = names
            .iter()
            .map(|n| resolve_entry(n, folder, allow_path))
            .collect();
        if let Some(missing) = resolved.iter().find(|p| !p.is_file()) {
            let bn = missing
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file");
            return InterpretAction::Error(if i18n::current_locale() == "en" {
                format!("{bn}\nFile not found.\nCheck the file name and try again.")
            } else {
                format!("{bn}\n{}", i18n::tr("One or more items could not be processed:"))
            });
        }
        return InterpretAction::Accept(resolved);
    }
    if !allow_path && sanitize_entry_name(&names[0]).is_empty() {
        return InterpretAction::None;
    }
    let p = resolve_entry(&names[0], folder, allow_path);
    if matches!(mode, DialogMode::Folder | DialogMode::SaveFiles) {
        if p.is_dir() {
            return InterpretAction::Accept(vec![p]);
        }
        return InterpretAction::Error(if i18n::current_locale() == "en" {
            format!(
                "{}\nPath does not exist.\nCheck the path and try again.",
                p.display()
            )
        } else {
            format!("{}\n{}", p.display(), i18n::tr("Invalid source paths"))
        });
    }
    if p.is_dir() {
        return InterpretAction::Navigate(p);
    }
    let parent = p.parent().unwrap_or_else(|| Path::new("/"));
    if !parent.is_dir() {
        return InterpretAction::Error(if i18n::current_locale() == "en" {
            format!(
                "{}\nPath does not exist.\nCheck the path and try again.",
                parent.display()
            )
        } else {
            format!("{}\n{}", parent.display(), i18n::tr("Invalid source paths"))
        });
    }
    if mode == DialogMode::Open {
        if p.exists() {
            return InterpretAction::Accept(vec![p]);
        }
        return InterpretAction::Error(if i18n::current_locale() == "en" {
            format!(
                "{}\nFile not found.\nCheck the file name and try again.",
                names[0]
            )
        } else {
            format!(
                "{}\n{}",
                names[0],
                i18n::tr("One or more items could not be processed:")
            )
        });
    }
    // Save mode
    let with_e = with_ext(&names[0], flt);
    let sp = resolve_entry(&with_e, folder, allow_path);
    if sp.is_dir() {
        return InterpretAction::Navigate(sp);
    }
    let sp_parent = sp.parent().unwrap_or_else(|| Path::new("/"));
    if !sp_parent.is_dir() {
        return InterpretAction::Error(if i18n::current_locale() == "en" {
            format!(
                "{}\nPath does not exist.\nCheck the path and try again.",
                sp_parent.display()
            )
        } else {
            format!("{}\n{}", sp_parent.display(), i18n::tr("Invalid source paths"))
        });
    }
    if !is_writable_dir(sp_parent) {
        return InterpretAction::Error(format!(
            "{}\n{}",
            sp_parent.display(),
            i18n::tr("You can't save here. Please choose another location.")
        ));
    }
    if sp.symlink_metadata().is_ok() {
        return InterpretAction::Replace(sp);
    }
    InterpretAction::Accept(vec![sp])
}

pub fn save_files_targets(folder: &Path, names: &[String]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut seen = HashSet::new();
    let mut targets = Vec::with_capacity(names.len());
    for raw in names {
        let base0 = sanitize_name(raw);
        let base = if base0.is_empty() {
            "untitled".to_string()
        } else {
            base0
        };
        let dedup = if seen.insert(base.clone()) {
            base
        } else {
            let p = Path::new(&base);
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(&base);
            let ext = p
                .extension()
                .and_then(|s| s.to_str())
                .map(|e| format!(".{e}"))
                .unwrap_or_default();
            let mut n = 2usize;
            loop {
                let cand = format!("{stem} ({n}){ext}");
                if seen.insert(cand.clone()) {
                    break cand;
                }
                n += 1;
            }
        };
        targets.push(folder.join(dedup));
    }
    let existing: Vec<PathBuf> = targets
        .iter()
        .filter(|p| p.symlink_metadata().is_ok())
        .cloned()
        .collect();
    (targets, existing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bus_scope_distinct_per_bus_and_shared_for_same_bus() {
        let rt = Path::new("/run/user/4242");
        // Default user bus (unset, empty, canonical path, with guid) = historic scope
        assert_eq!(bus_scope_for(None, rt), None);
        assert_eq!(bus_scope_for(Some(""), rt), None);
        assert_eq!(bus_scope_for(Some("unix:path=/run/user/4242/bus"), rt), None);
        assert_eq!(bus_scope_for(Some(" unix:path=/run/user/4242/bus,guid=abc "), rt), None);

        let a = "unix:path=/tmp/dbus-AAAA1111,guid=0123";
        let b = "unix:path=/tmp/dbus-BBBB2222,guid=4567";
        let sa = bus_scope_for(Some(a), rt).expect("private bus gets its own scope");
        let sb = bus_scope_for(Some(b), rt).expect("private bus gets its own scope");
        assert_ne!(sa, sb, "different buses never share a scope");
        assert_eq!(bus_scope_for(Some(a), rt), Some(sa.clone()), "identical address = same scope");
        // Same bus advertised with a different / no guid is still the same scope
        assert_eq!(bus_scope_for(Some("unix:path=/tmp/dbus-AAAA1111"), rt), Some(sa.clone()));
        assert!(sa.starts_with("bus") && sa.len() == 19);
        assert_eq!(normalize_bus_address("unix:path=/x,guid=1;tcp:host=h,port=1"), "unix:path=/x;tcp:host=h,port=1");

        // File names: default keeps the historic name, scopes differ
        assert_eq!(scoped_file_name(None, 1000, "lock"), "nfua-filedialog-1000.lock");
        assert_ne!(
            scoped_file_name(Some(&sa), 1000, "lock"),
            scoped_file_name(Some(&sb), 1000, "lock")
        );
        assert_ne!(scoped_file_name(Some(&sa), 1000, "lock"), scoped_file_name(None, 1000, "lock"));
    }

    #[test]
    fn test_bus_scoped_locks_do_not_lock_each_other_out() {
        use nfua_common_rs::ipc::InstanceLock;
        use std::time::Duration;
        let rt = Path::new("/run/user/4242");
        let dir = env::temp_dir().join(format!("nfua-fd-scope-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let real = bus_scope_for(Some("unix:path=/run/user/4242/bus"), rt);
        let test_bus = bus_scope_for(Some("unix:path=/tmp/dbus-TEST,guid=9"), rt);
        let real_lock = dir.join(scoped_file_name(real.as_deref(), 4242, "lock"));
        let test_lock = dir.join(scoped_file_name(test_bus.as_deref(), 4242, "lock"));

        // A test instance holds its private bus's lock...
        let held = InstanceLock::acquire_at(&test_lock, Duration::from_millis(20)).unwrap();
        assert!(held.is_some());
        // ...and the real desktop bus instance still gets its own lock.
        let real_held = InstanceLock::acquire_at(&real_lock, Duration::from_millis(20)).unwrap();
        assert!(real_held.is_some(), "private test bus must never lock out the real bus");
        // Same bus address = same scope = second instance is refused.
        let same = dir.join(scoped_file_name(
            bus_scope_for(Some("unix:path=/tmp/dbus-TEST"), rt).as_deref(),
            4242,
            "lock",
        ));
        assert_eq!(same, test_lock);
        let dup = InstanceLock::acquire_at(&same, Duration::from_millis(20)).unwrap();
        assert!(dup.is_none(), "same bus shares one scope");
        drop((held, real_held));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sanitize_name_blocks_traversal_and_bidi() {
        assert_eq!(sanitize_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_name("..\\..\\secret.txt"), "secret.txt");
        assert_eq!(sanitize_name(".."), "");
        assert_eq!(sanitize_name("."), "");
        assert_eq!(sanitize_name("~root"), "");
        assert_eq!(sanitize_name("report\u{202e}txt.exe"), "reporttxt.exe");
        assert_eq!(sanitize_name("notes.txt\x00evil"), "notes.txt");
        assert_eq!(sanitize_name("\"id_rsa\" \"known_hosts\""), "id_rsa known_hosts");
    }

    #[test]
    fn test_uri_roundtrip_utf8_and_spaces() {
        let p = PathBuf::from("/tmp/My Folder/Привіт 2026.txt");
        let u = path_to_uri(&p);
        assert!(u.starts_with("file:///tmp/My%20Folder/"));
        assert_eq!(path_from_uri(&u), Some(p));
        assert_eq!(
            path_from_uri("file://localhost/tmp/ok.txt"),
            Some(PathBuf::from("/tmp/ok.txt"))
        );
        // Reject remote hosts and encoded NUL bytes
        assert_eq!(path_from_uri("file://evil.example/etc/passwd"), None);
        assert_eq!(path_from_uri("file:///tmp/bad%00.txt"), None);
    }

    #[test]
    fn test_portal_sanitizers_and_sensitive_start_folder() {
        let _guard = crate::test_locale_guard("en");
        assert_eq!(sanitize_accept_label("_Cancel", DialogMode::Open), "Open");
        assert_eq!(sanitize_accept_label("Close", DialogMode::Save), "Save");
        assert_eq!(sanitize_accept_label("Dismiss", DialogMode::Open), "Open");
        assert_eq!(sanitize_accept_label("No", DialogMode::Open), "Open");
        assert_eq!(sanitize_accept_label("_Attach", DialogMode::Open), "Attach");

        assert!(is_sensitive_start_folder(Path::new("/etc")));
        assert!(is_sensitive_start_folder(Path::new("/proc/self")));
        assert!(is_sensitive_start_folder(Path::new("/sys/class")));
        assert!(is_sensitive_start_folder(Path::new("/dev")));
        let home = paths::home_dir();
        assert!(is_sensitive_start_folder(&home.join(".ssh")));
        assert!(is_sensitive_start_folder(&home.join(".gnupg")));
        assert!(is_sensitive_start_folder(&home.join(".config/autostart")));
        assert!(is_sensitive_start_folder(&home.join(".local/share/systemd")));
        assert!(!is_sensitive_start_folder(Path::new("/tmp")));
    }

    #[test]
    fn case_fold_globs_get_a_clean_label_but_match_exactly_as_sent() {
        let _guard = crate::test_locale_guard("en");
        assert_eq!(display_glob("*.[pP][nN][gG]"), "*.png");
        assert_eq!(display_glob("*.[Pp][Nn][Gg]"), "*.png");
        assert_eq!(display_glob("*.[jJ][pP][eE][gG]"), "*.jpeg");
        assert_eq!(display_glob("*.[wW][eE][bB][pP]"), "*.webp");
        assert_eq!(display_glob("*.[mM]4[vV]"), "*.m4v");
        assert_eq!(display_glob("*.[тТ][xX][tT]"), "*.тxt");
        // Not single-letter case folds: kept as written
        assert_eq!(display_glob("*.[ab]"), "*.[ab]");
        assert_eq!(display_glob("*.[!xX]"), "*.[!xX]");
        assert_eq!(display_glob("*.[0-9]"), "*.[0-9]");
        assert_eq!(display_glob("*.[pp]"), "*.[pp]");
        assert_eq!(display_glob("*.[pP"), "*.[pP");
        assert_eq!(display_glob("*.[]"), "*.[]");
        assert_eq!(display_glob(""), "");
        assert_eq!(display_glob("*"), "*");

        // What a browser sends for "Add images or videos"
        let f = FileFilter::new(
            "Custom Files",
            vec![
                (0, "*.[pP][jJ][pP]".into()),
                (0, "*.[jJ][pP][eE][gG]".into()),
                (0, "*.[pP][nN][gG]".into()),
                (0, "*.png".into()),
                (0, "*.PNG".into()),
                (0, "*.[jJ][pP][gG]".into()),
            ],
        );
        assert_eq!(f.label(), "Custom Files (*.pjp;*.jpeg;*.png;*.jpg)");
        assert!(!f.label().contains('['));
        // Raw globs are untouched and still match any case
        assert!(f.globs.contains(&"*.[pP][nN][gG]".to_string()));
        assert!(f.matches("Snip_20261204_173243_59.PNG"));
        assert!(f.matches("photo.JpEg"));
        assert!(!f.matches("clip.mp4"));

        // More than 6 distinct display patterns still gets the "..." tail
        let many: Vec<(u32, String)> = ["a", "b", "c", "d", "e", "f", "g"]
            .iter()
            .map(|e| (0u32, format!("*.[{}{}]", e, e.to_uppercase())))
            .collect();
        let f = FileFilter::new("Many", many);
        assert_eq!(f.label(), "Many (*.a;*.b;*.c;*.d;*.e;*.f;...)");
        // Case duplicates collapse before the 6-item cut-off
        let dup = FileFilter::new(
            "Dup",
            vec![(0, "*.[tT][xX][tT]".into()), (0, "*.TXT".into()), (0, "*.Txt".into())],
        );
        assert_eq!(dup.label(), "Dup (*.txt)");
    }

    #[test]
    fn test_filter_label_matches_and_ext() {
        let _guard = crate::test_locale_guard("en");
        let f_txt = FileFilter::new(
            "Text Documents",
            vec![(0, "*.txt".into()), (0, "*.md".into())],
        );
        assert_eq!(f_txt.label(), "Text Documents (*.txt;*.md)");
        assert!(f_txt.matches("notes.TXT"));
        assert!(f_txt.matches("README.md"));
        assert!(!f_txt.matches("photo.png"));
        assert_eq!(f_txt.default_ext(), ".txt");
        assert_eq!(with_ext("report", Some(&f_txt)), "report.txt");
        assert_eq!(with_ext("report.md", Some(&f_txt)), "report.md");
        assert_eq!(with_ext("archive.tar.gz", Some(&f_txt)), "archive.tar.gz");

        let f_md = FileFilter::new("Markdown", vec![(0, "*.md".into())]);
        assert_eq!(
            change_ext("notes.txt", Some(&f_txt), Some(&f_md)),
            "notes.md"
        );
        assert_eq!(change_ext("notes", Some(&f_txt), Some(&f_md)), "notes.md");
    }

    #[test]
    fn test_format_and_split_names() {
        let names = vec!["a.txt".to_string(), "my file.md".to_string()];
        let formatted = format_names(&names);
        assert_eq!(formatted, "\"a.txt\" \"my file.md\"");
        assert_eq!(split_names(&formatted), names);
    }

    #[test]
    fn test_interpret_modes() {
        let _guard = crate::test_locale_guard("en");
        let tmp = env::temp_dir().join(format!("nfua-rust-lab-fdcore-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("sub")).unwrap();
        fs::write(tmp.join("exist.txt"), b"hi").unwrap();

        let flt = FileFilter::new("Text", vec![(0, "*.txt".into())]);
        assert_eq!(
            interpret("*.rs;*.txt", &tmp, DialogMode::Open, Some(&flt), false, true),
            InterpretAction::Filter(vec!["*.rs".into(), "*.txt".into()])
        );
        assert_eq!(
            interpret("sub", &tmp, DialogMode::Open, Some(&flt), false, true),
            InterpretAction::Navigate(tmp.join("sub"))
        );
        assert_eq!(
            interpret("exist.txt", &tmp, DialogMode::Open, Some(&flt), false, true),
            InterpretAction::Accept(vec![tmp.join("exist.txt")])
        );
        assert_eq!(
            interpret("exist", &tmp, DialogMode::Save, Some(&flt), false, true),
            InterpretAction::Replace(tmp.join("exist.txt"))
        );
        assert_eq!(
            interpret("brand_new", &tmp, DialogMode::Save, Some(&flt), false, true),
            InterpretAction::Accept(vec![tmp.join("brand_new.txt")])
        );
        assert_eq!(
            interpret("sub", &tmp, DialogMode::Folder, None, false, true),
            InterpretAction::Accept(vec![tmp.join("sub")])
        );

        // Typed and selected filenames beginning with '~' (e.g. backup/temp files) stay preserved
        // cleanly without breaking portal `sanitize_name("~root") == ""`.
        let tilde_file = tmp.join("~notes.txt");
        fs::write(&tilde_file, b"tilde").unwrap();
        assert_eq!(
            interpret("~notes.txt", &tmp, DialogMode::Open, None, false, true),
            InterpretAction::Accept(vec![tilde_file.clone()])
        );
        assert_eq!(
            interpret("~notes.txt", &tmp, DialogMode::Open, None, false, false),
            InterpretAction::Accept(vec![tilde_file.clone()])
        );
        assert_eq!(
            interpret("~new_draft", &tmp, DialogMode::Save, Some(&flt), false, true),
            InterpretAction::Accept(vec![tmp.join("~new_draft.txt")])
        );
        assert_eq!(
            interpret("~notes.txt", &tmp, DialogMode::Save, Some(&flt), false, false),
            InterpretAction::Replace(tilde_file)
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn corrupt_or_hostile_settings_fall_back_to_safe_values() {
        let tmp = std::env::temp_dir().join(format!("nfua-fd-settings-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let st = DialogSettings {
            path: tmp.join("settings.json"),
        };
        // Missing file → defaults
        assert_eq!(st.saved_size(), (DEFAULT_W, DEFAULT_H));
        assert_eq!(st.idle_minutes(), 30);
        // Truncated / empty / binary garbage → defaults, never a panic
        for junk in [&b"{\"size\": [12"[..], b"", b"\xff\xfe\x00garbage", b"[]", b"null"] {
            fs::write(&st.path, junk).unwrap();
            assert_eq!(st.saved_size(), (DEFAULT_W, DEFAULT_H));
            assert_eq!(st.idle_minutes(), 30);
            assert_eq!(st.view(), "details");
            assert!(!st.save_collapsed());
            assert!(st.recent_names_for("app").is_empty());
        }
        // Wrong types / out-of-range numbers are clamped, not wrapped
        fs::write(
            &st.path,
            br#"{"size":[5000000000,-7],"idle_minutes":-5,"view":42,"save_collapsed":"yes","names":7}"#,
        )
        .unwrap();
        assert_eq!(st.saved_size(), (MAX_SIZE as i32, MIN_H));
        assert_eq!(st.idle_minutes(), 0);
        assert_eq!(st.view(), "details");
        assert!(!st.save_collapsed());
        assert!(st.recent_names_for("app").is_empty());
        fs::write(&st.path, br#"{"size":["wide",null],"idle_minutes":999999}"#).unwrap();
        assert_eq!(st.saved_size(), (DEFAULT_W, DEFAULT_H));
        assert_eq!(st.idle_minutes(), 1440);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sensitive_start_folder_blocks_keyrings_nfua_and_cloud_creds() {
        let home = paths::home_dir();
        for rel in [
            ".ssh",
            ".gnupg",
            ".config/nfua",
            ".config/nfua/phonelink",
            ".local/share/keyrings",
            ".aws",
            ".kube",
        ] {
            assert!(
                is_sensitive_start_folder(&home.join(rel)),
                "expected sensitive folder: {rel}"
            );
        }
        assert!(is_sensitive_start_folder(Path::new("/etc/shadow")));
        assert!(!is_sensitive_start_folder(&home.join("Documents")));
    }
}
