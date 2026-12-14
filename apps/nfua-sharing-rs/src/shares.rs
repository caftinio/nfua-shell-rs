//! Backend for NFUA OS Folder Sharing: Samba usershares, effective `smb.conf`
//! parsing (with recursive `include`), systemd unit states, folder safety rules,
//! SID/user lookup, network paths, and strict automation/sandbox write gate.
//!
//! Writes ONLY usershares via `net usershare` (never invokes `sudo` or touches
//! system files directly). Root switches go strictly through `dbus_client`.

use nfua_common_rs::paths::{self, XdgKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{CStr, CString};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub const APP: &str = "nfua-sharing";
pub const ID: &str = "sharing";
pub const REAL_SMBCONF: &str = "/etc/samba/smb.conf";
pub const INCLUDE_FILE: &str = "/etc/samba/nfua-sharing.conf";
pub const SERVICE_FILE: &str = "/usr/share/dbus-1/system-services/io.github.nfuaos.Sharing1.service";
/// mDNS announcement the root helper writes while file sharing is on (`_smb._tcp`, port 445).
pub const MDNS_SMB_SERVICE: &str = "/etc/avahi/services/smb.service";
/// Marker inside the helper's announcement; a file without it was written by somebody else.
pub const MDNS_MARK: &str = "nfua-sharing: announces this computer's file sharing";
pub const EVERYONE: &str = "S-1-1-0";
pub const USER_SID_PREFIX: &str = "S-1-22-1-";
pub const GROUP_SID_PREFIX: &str = "S-1-22-2-";
pub const BAD_NAME_CHARS: &str = "%<>*?|/\\+=;:\"";
pub const NAME_MAX: usize = 80;
pub const PUBLIC_NAME: &str = "Public";

const RESERVED_NAMES: &[&str] = &["global", "homes", "printers", "print$", "ipc$", "admin$"];
const REFUSE_UNDER_HOME: &[&str] = &[".ssh", ".config", ".local"];
const SYSTEM_DIRS: &[&str] = &[
    "/etc", "/root", "/boot", "/usr", "/var", "/proc", "/sys", "/dev", "/run", "/bin", "/sbin",
    "/lib", "/lib64", "/lib32", "/opt", "/srv", "/snap", "/tmp",
];
const WARN_UNDER_HOME: &[&str] = &[
    ".gnupg",
    ".password-store",
    ".mozilla",
    ".pki",
    ".aws",
    ".kube",
    ".docker",
    ".cache",
];
const SENSITIVE_NAMES: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".config",
    ".local",
    "keyrings",
    ".password-store",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    ".aws",
    ".kube",
    ".docker",
    ".mozilla",
    ".pki",
    ".netrc",
    "wallet.dat",
];
const SCAN_DEPTH: usize = 3;
const SCAN_ENTRIES: usize = 20_000;
const SCAN_SECONDS: f64 = 0.5;

/// Read `NFUA_SHARING_<NAME>` from the process environment.
pub fn env_opt(name: &str) -> Option<String> {
    let key = format!("NFUA_SHARING_{name}");
    env::var(&key).ok().filter(|v| !v.is_empty())
}

/// Read `NFUA_SHARING_<NAME>` even when set to an empty string (used for `ADDRESSES=""`).
pub fn env_raw(name: &str) -> Option<String> {
    let key = format!("NFUA_SHARING_{name}");
    env::var(&key).ok()
}

/// Effective `smb.conf` path (`$NFUA_SHARING_SMBCONF` or `/etc/samba/smb.conf`).
pub fn smbconf_path() -> PathBuf {
    env_opt("SMBCONF")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(REAL_SMBCONF))
}

/// True when operating on the real system `/etc/samba/smb.conf`.
pub fn is_real() -> bool {
    let p = smbconf_path();
    let rp = fs::canonicalize(&p).unwrap_or(p);
    rp == Path::new(REAL_SMBCONF)
}

pub fn prog(name: &str, default: &str) -> String {
    env_opt(&name.to_ascii_uppercase()).unwrap_or_else(|| default.to_string())
}

/// Real canonical home path of the current effective `$HOME`.
pub fn home_path() -> PathBuf {
    let h = paths::home_dir();
    fs::canonicalize(&h).unwrap_or(h)
}

/// Real passwd home directory of the current process UID (via `getpwuid`).
pub fn real_pw_dir() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    pw_entry_by_uid(uid)
        .map(|(_, dir, _)| PathBuf::from(dir))
        .unwrap_or_else(home_path)
}

/// Current user login name (via `getpwuid`).
pub fn me() -> String {
    let uid = unsafe { libc::getuid() };
    pw_entry_by_uid(uid)
        .map(|(name, _, _)| name)
        .or_else(|| env::var("USER").ok())
        .unwrap_or_else(|| format!("uid{uid}"))
}

pub fn public_dir() -> PathBuf {
    home_path().join("Public")
}

/// Settings file path: `$NFUA_SHARING_CONFIG` or `~/.config/nfua/sharing/settings.json`.
pub fn settings_path() -> PathBuf {
    if let Some(given) = env_opt("CONFIG") {
        return PathBuf::from(given);
    }
    paths::app_dir(XdgKind::Config, ID)
        .unwrap_or_else(|_| paths::home_dir().join(".config/nfua/sharing"))
        .join("settings.json")
}

/// Data dir (`~/.local/share/nfua/sharing`) for `changes.log`.
pub fn data_dir() -> PathBuf {
    paths::app_dir(XdgKind::Data, ID)
        .unwrap_or_else(|_| paths::home_dir().join(".local/share/nfua/sharing"))
}

pub fn include_file() -> PathBuf {
    env_opt("INCLUDE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(INCLUDE_FILE))
}

pub fn service_installed() -> bool {
    let p = env_opt("SERVICE_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(SERVICE_FILE));
    p.exists()
}

fn clean_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    cmd.env(
        "PATH",
        env::var("PATH").unwrap_or_else(|_| "/usr/sbin:/usr/bin:/sbin:/bin".into()),
    );
    cmd.env("LC_ALL", "C");
    cmd.env("LANG", "C");
    for k in ["HOME", "USER", "LOGNAME"] {
        if let Ok(v) = env::var(k) {
            cmd.env(k, v);
        }
    }
    cmd
}

// ---------------------------------------------------------------------------
// Passwd / group lookup (pure libc, zero subprocesses)
// ---------------------------------------------------------------------------

fn pw_entry_by_uid(uid: u32) -> Option<(String, String, String)> {
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() {
            return None;
        }
        let name = CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned();
        let dir = CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
        let shell = CStr::from_ptr((*pw).pw_shell)
            .to_string_lossy()
            .into_owned();
        Some((name, dir, shell))
    }
}

fn pw_uid_by_name(name: &str) -> Option<u32> {
    let c = CString::new(name).ok()?;
    unsafe {
        let pw = libc::getpwnam(c.as_ptr());
        if pw.is_null() {
            None
        } else {
            Some((*pw).pw_uid)
        }
    }
}

fn group_name_by_gid(gid: u32) -> Option<String> {
    unsafe {
        let gr = libc::getgrgid(gid);
        if gr.is_null() {
            None
        } else {
            Some(CStr::from_ptr((*gr).gr_name).to_string_lossy().into_owned())
        }
    }
}

pub fn sid_of_uid(uid: u32) -> String {
    format!("{USER_SID_PREFIX}{uid}")
}

pub fn sid_of_user(name: &str) -> Option<String> {
    pw_uid_by_name(name).map(sid_of_uid)
}

pub fn sid_of_me() -> String {
    let uid = unsafe { libc::getuid() };
    sid_of_uid(uid)
}

pub fn sid_name(sid: &str) -> String {
    if sid == EVERYONE || sid.eq_ignore_ascii_case("everyone") {
        return "Everyone".to_string();
    }
    if let Some(rest) = sid.strip_prefix(USER_SID_PREFIX) {
        if let Ok(uid) = rest.parse::<u32>() {
            if let Some((name, _, _)) = pw_entry_by_uid(uid) {
                return name;
            }
        }
        return format!("Account Unknown ({sid})");
    }
    if let Some(rest) = sid.strip_prefix(GROUP_SID_PREFIX) {
        if let Ok(gid) = rest.parse::<u32>() {
            if let Some(name) = group_name_by_gid(gid) {
                return name;
            }
        }
        return format!("Account Unknown ({sid})");
    }
    if sid.to_ascii_uppercase().starts_with("S-1-") {
        return format!("Account Unknown ({sid})");
    }
    sid.rsplit('\\').next().unwrap_or(sid).to_string()
}

/// Local human users (`1000 <= uid < 60000` with a login shell), current user first.
pub fn login_users() -> Vec<String> {
    let mut out = Vec::new();
    let current = me();
    if let Ok(text) = fs::read_to_string("/etc/passwd") {
        for line in text.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() < 7 {
                continue;
            }
            let Ok(uid) = parts[2].parse::<u32>() else {
                continue;
            };
            let shell = parts[6].trim();
            if (1000..60_000).contains(&uid)
                && !shell.ends_with("nologin")
                && !shell.ends_with("false")
            {
                out.push(parts[0].to_string());
            }
        }
    }
    if !out.iter().any(|u| u == &current) {
        out.insert(0, current.clone());
    }
    out.sort_by(|a, b| {
        let a_me = a != &current;
        let b_me = b != &current;
        a_me.cmp(&b_me)
            .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
    });
    out.dedup();
    out
}

/// `[(sid, display_name)]`: local login users followed by Everyone.
pub fn people_choices() -> Vec<(String, String)> {
    let mut res = Vec::new();
    for u in login_users() {
        if let Some(sid) = sid_of_user(&u) {
            res.push((sid, u));
        }
    }
    res.push((EVERYONE.to_string(), "Everyone".to_string()));
    res
}

pub fn is_valid_sid(s: &str) -> bool {
    let up = s.to_ascii_uppercase();
    let Some(rest) = up.strip_prefix("S-1-") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    rest.split('-')
        .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
}

/// Resolve a typed name (`Everyone`, `user`, `HOST\user`, or `S-1-...`) to a SID.
pub fn resolve_name(text: &str) -> Option<String> {
    let mut t = text.trim();
    if t.is_empty() {
        return None;
    }
    if let Some((_, right)) = t.split_once('\\') {
        t = right.trim();
    }
    if t.eq_ignore_ascii_case("everyone")
        || t.to_lowercase() == nfua_common_rs::i18n::tr("Everyone").to_lowercase()
    {
        return Some(EVERYONE.to_string());
    }
    if is_valid_sid(t) {
        return Some(t.to_ascii_uppercase());
    }
    for u in login_users() {
        if u.eq_ignore_ascii_case(t) {
            return sid_of_user(&u);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// smb.conf parser
// ---------------------------------------------------------------------------

fn logical_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    for raw in text.lines() {
        let line = raw.trim_end();
        if let Some(stripped) = line.strip_suffix('\\') {
            buf.push_str(stripped);
            buf.push(' ');
            continue;
        }
        buf.push_str(line);
        out.push(std::mem::take(&mut buf));
    }
    if !buf.is_empty() {
        out.push(buf);
    }
    out
}

fn norm_key(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

pub fn read_conf(path: &Path, depth: usize) -> (HashMap<String, String>, Vec<String>) {
    let mut glob = HashMap::new();
    let mut sections = Vec::new();
    let Ok(bytes) = fs::read(path) else {
        return (glob, sections);
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut section = String::from("global");
    for line in logical_lines(&text) {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') || s.starts_with(';') {
            continue;
        }
        if let Some(rest) = s.strip_prefix('[') {
            if let Some(end) = rest.find(']') {
                let raw_name = rest[..end].trim();
                section = raw_name.to_ascii_lowercase();
                if section != "global" {
                    sections.push(raw_name.to_string());
                }
                continue;
            }
        }
        let Some((k, v)) = s.split_once('=') else {
            continue;
        };
        let key = norm_key(k);
        let val = v.trim();
        if key == "include" && depth < 5 && !val.contains('%') {
            let (g2, s2) = read_conf(Path::new(val), depth + 1);
            if section == "global" {
                glob.extend(g2);
            }
            sections.extend(s2);
            continue;
        }
        if section == "global" {
            glob.insert(key, val.to_string());
        }
    }
    (glob, sections)
}

fn conf_default(key: &str) -> &'static str {
    match key {
        "usershare path" => "/var/lib/samba/usershares",
        "usershare max shares" => "0",
        "usershare allow guests" => "no",
        "usershare owner only" => "yes",
        "map to guest" => "never",
        "guest account" => "nobody",
        "workgroup" => "WORKGROUP",
        "disable netbios" => "no",
        _ => "",
    }
}

fn conf_val(glob: &HashMap<String, String>, key: &str) -> String {
    glob.get(key)
        .cloned()
        .unwrap_or_else(|| conf_default(key).to_string())
}

pub fn parse_truth(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "yes" | "true" | "1" | "on"
    )
}

fn list_includes(path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(bytes) = fs::read(path) else {
        return out;
    };
    let text = String::from_utf8_lossy(&bytes);
    for line in logical_lines(&text) {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') || s.starts_with(';') {
            continue;
        }
        if let Some((k, v)) = s.split_once('=') {
            if norm_key(k) == "include" {
                out.push(PathBuf::from(v.trim()));
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct Conf {
    pub path: PathBuf,
    pub sections: Vec<String>,
    pub usershare_dir: PathBuf,
    pub max_shares: i64,
    pub allow_guests: bool,
    pub map_to_guest: String,
    pub workgroup: String,
    pub hosts_allow: String,
    pub included: bool,
}

impl Conf {
    pub fn load(path: Option<&Path>) -> Self {
        let p = path.map(PathBuf::from).unwrap_or_else(smbconf_path);
        let (g, sections) = read_conf(&p, 0);
        let usershare_dir = PathBuf::from(conf_val(&g, "usershare path"));
        let max_shares = conf_val(&g, "usershare max shares")
            .trim()
            .parse::<i64>()
            .unwrap_or(0);
        let allow_guests = parse_truth(&conf_val(&g, "usershare allow guests"));
        let map_to_guest = norm_key(&conf_val(&g, "map to guest"));
        let wg = conf_val(&g, "workgroup");
        let workgroup = if wg.is_empty() {
            "WORKGROUP".to_string()
        } else {
            wg
        };
        let hosts_allow = conf_val(&g, "hosts allow");
        let target_inc = include_file();
        let target_rp = fs::canonicalize(&target_inc).unwrap_or(target_inc);
        let included = list_includes(&p)
            .into_iter()
            .any(|v| fs::canonicalize(&v).unwrap_or(v) == target_rp);
        Self {
            path: p,
            sections,
            usershare_dir,
            max_shares,
            allow_guests,
            map_to_guest,
            workgroup,
            hosts_allow,
            included,
        }
    }

    pub fn password_protected(&self) -> bool {
        !self.allow_guests
    }

    pub fn usershares_on(&self) -> bool {
        self.max_shares > 0
    }
}

// ---------------------------------------------------------------------------
// Usershares
// ---------------------------------------------------------------------------

pub fn level_label(letter: char) -> &'static str {
    match letter {
        'R' => "Read",
        'F' => "Read/Write",
        'D' => "Deny",
        _ => "Unknown",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Share {
    pub name: String,
    pub path: String,
    pub comment: String,
    pub acl: Vec<(String, char)>,
    pub guest_ok: bool,
    pub file: PathBuf,
}

impl Share {
    pub fn as_json(&self) -> Value {
        let people: Vec<Value> = self
            .acl
            .iter()
            .map(|(sid, letter)| {
                json!({
                    "sid": sid,
                    "name": sid_name(sid),
                    "access": letter.to_string(),
                    "level": level_label(*letter),
                })
            })
            .collect();
        json!({
            "name": self.name,
            "path": self.path,
            "comment": self.comment,
            "guest_ok": self.guest_ok,
            "people": people,
            "network_path": network_path(&self.name, None),
        })
    }
}

pub fn parse_acl(text: &str) -> Vec<(String, char)> {
    let mut out = Vec::new();
    for item in text.split(',') {
        let item = item.trim();
        let Some((who, right)) = item.rsplit_once(':') else {
            continue;
        };
        let Some(ch) = right.trim().chars().next().map(|c| c.to_ascii_uppercase()) else {
            continue;
        };
        if matches!(ch, 'R' | 'F' | 'D') {
            out.push((who.trim().to_string(), ch));
        }
    }
    out
}

/// Canonical `usershare_acl` string: deny entries first, lowercase access letters.
pub fn acl_text(acl: &[(String, char)]) -> String {
    let mut parts = Vec::with_capacity(acl.len());
    for (sid, ch) in acl.iter().filter(|(_, c)| *c == 'D') {
        parts.push(format!("{sid}:{}", ch.to_ascii_lowercase()));
    }
    for (sid, ch) in acl.iter().filter(|(_, c)| *c != 'D') {
        parts.push(format!("{sid}:{}", ch.to_ascii_lowercase()));
    }
    parts.join(",")
}

pub fn parse_share_file(path: &Path) -> Option<Share> {
    let bytes = fs::read(path).ok()?;
    let slice = if bytes.len() > 65_536 {
        &bytes[..65_536]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(slice);
    let mut kv: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            kv.insert(k.trim().to_string(), v.to_string());
        }
    }
    let share_path = kv.get("path")?.clone();
    let name = kv
        .get("sharename")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| path.file_name().and_then(|n| n.to_str()).map(String::from))?;
    let comment = kv.get("comment").cloned().unwrap_or_default();
    let acl = parse_acl(kv.get("usershare_acl").map(String::as_str).unwrap_or(""));
    let guest_ok = kv
        .get("guest_ok")
        .map(|s| s.trim().eq_ignore_ascii_case("y"))
        .unwrap_or(false);
    Some(Share {
        name,
        path: share_path,
        comment,
        acl,
        guest_ok,
        file: path.to_path_buf(),
    })
}

pub fn read_shares(conf: &Conf) -> Vec<Share> {
    let Ok(entries) = fs::read_dir(&conf.usershare_dir) else {
        return Vec::new();
    };
    let mut names: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let fname = e.file_name();
            let s = fname.to_string_lossy();
            if s.starts_with('.') || s.contains(':') {
                None
            } else {
                Some(e.path())
            }
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|p| parse_share_file(&p))
        .collect()
}

pub fn shares_for(path: &Path, conf: &Conf) -> Vec<Share> {
    let rp = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    read_shares(conf)
        .into_iter()
        .filter(|s| {
            let sp = PathBuf::from(&s.path);
            fs::canonicalize(&sp).unwrap_or(sp) == rp
        })
        .collect()
}

pub fn usershare_dir_state(conf: &Conf) -> &'static str {
    if !conf.usershare_dir.is_dir() {
        return "missing";
    }
    let c_path = match CString::new(conf.usershare_dir.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => return "no-access",
    };
    let ok = unsafe { libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) == 0 };
    if !ok {
        return "no-access";
    }
    if !conf.usershares_on() {
        return "disabled";
    }
    "ok"
}

pub fn usershare_problem_text(state: &str) -> &'static str {
    match state {
        "missing" => "Samba isn't installed, so folders can't be shared yet (sudo apt install samba).",
        "no-access" => {
            "You can't write to Samba's share list yet: your account is not in the sambashare group. \
             Add it and sign out and in again so the group applies."
        }
        "disabled" => {
            "Folder sharing by users is turned off in Samba's settings (usershare max shares = 0). \
             Turn on file and printer sharing in Advanced sharing settings once to enable it."
        }
        _ => "",
    }
}

// ---------------------------------------------------------------------------
// Share names
// ---------------------------------------------------------------------------

pub fn name_problem(
    name: &str,
    conf: &Conf,
    existing: &[Share],
    own_names: &[&str],
) -> Option<String> {
    if name.is_empty() || name.trim().is_empty() {
        return Some("Type a share name.".to_string());
    }
    if name != name.trim() {
        return Some("A share name can't start or end with a space.".to_string());
    }
    if name.starts_with('-') {
        return Some("A share name can't start with '-'.".to_string());
    }
    if name.chars().count() > NAME_MAX {
        return Some(format!(
            "A share name can have at most {NAME_MAX} characters."
        ));
    }
    let bad = name
        .chars()
        .any(|c| BAD_NAME_CHARS.contains(c) || c == ',' || c.is_control());
    if bad {
        let spaced = "% < > * ? | / \\ + = ; : \" ,";
        return Some(format!(
            "A share name can't contain any of these characters: {spaced}"
        ));
    }
    let low = name.to_ascii_lowercase();
    if RESERVED_NAMES.contains(&low.as_str()) {
        return Some(format!(
            "\"{name}\" is a name the system and Samba keep for themselves."
        ));
    }
    if conf.sections.iter().any(|s| s.to_ascii_lowercase() == low) {
        return Some(format!(
            "\"{name}\" is already shared by this PC's Samba settings."
        ));
    }
    let is_own = own_names.iter().any(|o| o.to_ascii_lowercase() == low);
    if !is_own && existing.iter().any(|s| s.name.to_ascii_lowercase() == low) {
        return Some(format!(
            "The share name \"{name}\" is already in use on this computer. Choose another share name."
        ));
    }
    None
}

pub fn clean_name(folder_name: &str) -> String {
    let cleaned: String = folder_name
        .chars()
        .filter(|&c| !BAD_NAME_CHARS.contains(c) && c != ',' && !c.is_control())
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('-').trim();
    let base = if trimmed.is_empty() { "Share" } else { trimmed };
    base.chars().take(NAME_MAX).collect::<String>().trim().to_string()
}

pub fn comment_problem(comment: &str) -> Option<String> {
    if comment.chars().any(char::is_control) || comment.chars().count() > 256 {
        return Some("The comment must be one line of at most 256 characters.".to_string());
    }
    if comment.starts_with('-') {
        return Some("The comment can't start with '-'.".to_string());
    }
    None
}

pub fn unique_name(path: &Path, conf: &Conf, existing: &[Share]) -> String {
    let base_raw = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Share");
    let base = clean_name(base_raw);
    let mut name = base.clone();
    let mut n = 1usize;
    while name_problem(&name, conf, existing, &[]).is_some() && n < 1000 {
        n += 1;
        let suffix = n.to_string();
        let take = NAME_MAX.saturating_sub(suffix.len());
        let prefix: String = base.chars().take(take).collect();
        name = format!("{prefix}{suffix}");
    }
    name
}

// ---------------------------------------------------------------------------
// Network hostname & addresses
// ---------------------------------------------------------------------------

pub fn hostname() -> String {
    let raw = env_opt("HOSTNAME").unwrap_or_else(|| {
        let mut buf = [0u8; 256];
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            String::from_utf8_lossy(&buf[..end]).into_owned()
        } else {
            "WORKSTATION".to_string()
        }
    });
    let short = raw.split('.').next().unwrap_or(&raw);
    short.to_ascii_uppercase().chars().take(15).collect()
}

pub fn network_path(name: &str, host: Option<&str>) -> String {
    let h = host
        .map(String::from)
        .unwrap_or_else(hostname);
    format!("\\\\{h}\\{name}")
}

pub fn addresses() -> Vec<String> {
    if let Some(given) = env_raw("ADDRESSES") {
        return given
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
    }
    let Ok(out) = clean_command("ip")
        .args(["-j", "-4", "addr", "show", "up"])
        .output()
    else {
        return Vec::new();
    };
    let Ok(Value::Array(links)) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Vec::new();
    };
    let mut res = Vec::new();
    for link in links {
        let ifname = link.get("ifname").and_then(Value::as_str).unwrap_or("");
        let is_loop = ifname == "lo"
            || link
                .get("flags")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().any(|v| v.as_str() == Some("LOOPBACK")))
                .unwrap_or(false);
        if is_loop {
            continue;
        }
        if let Some(addrs) = link.get("addr_info").and_then(Value::as_array) {
            for a in addrs {
                if a.get("family").and_then(Value::as_str) == Some("inet") {
                    if let Some(local) = a.get("local").and_then(Value::as_str) {
                        if !local.is_empty() {
                            res.push(local.to_string());
                        }
                    }
                }
            }
        }
    }
    res
}

// ---------------------------------------------------------------------------
// Systemd unit states (read-only)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnitInfo {
    pub installed: bool,
    pub active: bool,
    pub enabled: bool,
    pub state: String,
    pub unit_file_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnitStates {
    pub smbd: UnitInfo,
    pub wsdd: UnitInfo,
    pub nmbd: UnitInfo,
}

pub fn unit_states() -> UnitStates {
    let ctl = prog("systemctl", "systemctl");
    let out = clean_command(&ctl)
        .args([
            "show",
            "--no-pager",
            "-p",
            "Id,LoadState,ActiveState,SubState,UnitFileState",
            "smbd.service",
            "wsdd-server.service",
            "nmbd.service",
        ])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();

    let mut by_id: HashMap<String, HashMap<String, String>> = HashMap::new();
    for block in out.trim().split("\n\n") {
        let mut kv = HashMap::new();
        for line in block.lines() {
            if let Some((k, v)) = line.split_once('=') {
                kv.insert(k.to_string(), v.to_string());
            }
        }
        if let Some(id) = kv.get("Id").cloned() {
            by_id.insert(id, kv);
        }
    }

    let parse_unit = |unit_name: &str, prog_opt: Option<(&str, &str)>| -> UnitInfo {
        let kv = by_id.get(unit_name);
        let installed = kv
            .and_then(|m| m.get("LoadState"))
            .map(|s| s == "loaded")
            .unwrap_or(false);
        let active = kv
            .and_then(|m| m.get("ActiveState"))
            .map(|s| s == "active")
            .unwrap_or(false);
        let ufs = kv
            .and_then(|m| m.get("UnitFileState"))
            .cloned()
            .unwrap_or_default();
        let enabled = matches!(ufs.as_str(), "enabled" | "enabled-runtime" | "alias");
        let state = kv
            .and_then(|m| m.get("ActiveState"))
            .cloned()
            .unwrap_or_else(|| "unknown".to_string());
        let program = prog_opt.map(|(key, def)| Path::new(&prog(key, def)).exists());
        UnitInfo {
            installed,
            active,
            enabled,
            state,
            unit_file_state: ufs,
            program,
        }
    };

    UnitStates {
        smbd: parse_unit("smbd.service", Some(("smbd", "/usr/sbin/smbd"))),
        wsdd: parse_unit("wsdd-server.service", Some(("wsdd", "/usr/bin/wsdd"))),
        nmbd: parse_unit("nmbd.service", None),
    }
}

// ---------------------------------------------------------------------------
// Safety rules & bounded sensitive scan
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictLevel {
    Ok,
    Warn,
    Refuse,
}

impl VerdictLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Refuse => "refuse",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Verdict {
    pub level: VerdictLevel,
    pub reasons: Vec<String>,
    pub note: String,
}

impl Verdict {
    pub fn as_json(&self) -> Value {
        json!({
            "level": self.level.as_str(),
            "reasons": self.reasons,
            "note": self.note,
        })
    }
}

fn is_inside(path: &Path, base: &Path) -> bool {
    path == base || path.starts_with(base)
}

pub fn warn_folders() -> Vec<String> {
    let map = nfua_common_rs::config::read(&settings_path());
    let Some(arr) = map.get("warn_folders").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(Value::as_str)
        .map(|s| s.trim().trim_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn scan_sensitive(path: &Path) -> (Vec<String>, bool) {
    let mut hits = Vec::new();
    let mut count = 0usize;
    let deadline = Instant::now() + Duration::from_secs_f64(SCAN_SECONDS);
    let mut level = vec![(path.to_path_buf(), 0usize)];
    let sensitive: HashSet<&str> = SENSITIVE_NAMES.iter().copied().collect();

    while !level.is_empty() {
        let mut next = Vec::new();
        for (dir, dep) in level {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                count += 1;
                if count > SCAN_ENTRIES || Instant::now() > deadline {
                    return (hits, false);
                }
                let fname = entry.file_name();
                let name_str = fname.to_string_lossy();
                let ep = entry.path();
                if sensitive.contains(name_str.as_ref()) {
                    let rel = ep
                        .strip_prefix(path)
                        .unwrap_or(&ep)
                        .to_string_lossy()
                        .into_owned();
                    hits.push(rel);
                    if hits.len() >= 6 {
                        return (hits, true);
                    }
                    continue;
                }
                if dep + 1 < SCAN_DEPTH {
                    if let Ok(ft) = entry.file_type() {
                        if ft.is_dir() && !ft.is_symlink() {
                            next.push((ep, dep + 1));
                        }
                    }
                }
            }
        }
        level = next;
    }
    (hits, true)
}

pub fn check_folder(path: &Path, scan: bool) -> Verdict {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Verdict {
            level: VerdictLevel::Refuse,
            reasons: vec!["Only a folder on this PC can be shared.".to_string()],
            note: String::new(),
        };
    }
    let rp = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !rp.is_dir() {
        return Verdict {
            level: VerdictLevel::Refuse,
            reasons: vec![format!("{} is not a folder.", path.display())],
            note: String::new(),
        };
    }
    let h = home_path();
    if rp == Path::new("/") {
        return Verdict {
            level: VerdictLevel::Refuse,
            reasons: vec!["The whole file system (/) can't be shared.".to_string()],
            note: String::new(),
        };
    }
    if rp == h {
        return Verdict {
            level: VerdictLevel::Refuse,
            reasons: vec![
                "Your home folder itself can't be shared: it holds your keys, passwords and \
                 settings. Share the folders inside it instead (Documents, Pictures...)."
                    .to_string(),
            ],
            note: String::new(),
        };
    }
    if is_inside(&h, &rp) {
        return Verdict {
            level: VerdictLevel::Refuse,
            reasons: vec![format!(
                "{} holds your home folder, with your keys, passwords and settings. It can't be shared.",
                rp.display()
            )],
            note: String::new(),
        };
    }
    for sub in REFUSE_UNDER_HOME {
        if is_inside(&rp, &h.join(sub)) {
            let rel = rp.strip_prefix(&h).unwrap_or(&rp).to_string_lossy();
            return Verdict {
                level: VerdictLevel::Refuse,
                reasons: vec![format!(
                    "~/{rel} holds secrets (keys, passwords, sign-ins) and can't be shared."
                )],
                note: String::new(),
            };
        }
    }
    let media = PathBuf::from(format!("/run/media/{}", me()));
    if !is_inside(&rp, &h) {
        for &sys in SYSTEM_DIRS {
            let sp = Path::new(sys);
            if is_inside(&rp, sp) && !(sys == "/run" && is_inside(&rp, &media) && rp != media) {
                return Verdict {
                    level: VerdictLevel::Refuse,
                    reasons: vec![format!(
                        "{} is a system folder and can't be shared.",
                        rp.display()
                    )],
                    note: String::new(),
                };
            }
        }
    }
    let meta = match fs::metadata(&rp) {
        Ok(m) => m,
        Err(e) => {
            return Verdict {
                level: VerdictLevel::Refuse,
                reasons: vec![format!("{} can't be read: {e}", rp.display())],
                note: String::new(),
            };
        }
    };
    let my_uid = unsafe { libc::getuid() };
    if meta.uid() != my_uid {
        let owner = pw_entry_by_uid(meta.uid())
            .map(|(n, _, _)| n)
            .unwrap_or_else(|| meta.uid().to_string());
        return Verdict {
            level: VerdictLevel::Refuse,
            reasons: vec![format!(
                "Samba lets you share only folders you own; {} belongs to {owner}.",
                rp.display()
            )],
            note: String::new(),
        };
    }

    let mut reasons = Vec::new();
    let mut note = String::new();
    if is_inside(&rp, &h) {
        let rel = rp
            .strip_prefix(&h)
            .unwrap_or(&rp)
            .to_string_lossy()
            .into_owned();
        let top = rel.split('/').next().unwrap_or("");
        if WARN_UNDER_HOME.contains(&top) {
            let what = if top == ".cache" {
                "cached sign-ins and browser data"
            } else {
                "keys, passwords or sign-ins"
            };
            reasons.push(format!("~/{rel} may hold private data ({what})."));
        } else if warn_folders().iter().any(|w| w == top) {
            reasons.push(format!(
                "~/{rel} may hold private data (you marked it as private)."
            ));
        } else if top.starts_with('.') {
            reasons.push(format!(
                "~/{rel} is a hidden settings folder; it may hold passwords or sign-ins."
            ));
        }
    }
    if scan {
        let (hits, complete) = scan_sensitive(&rp);
        if !hits.is_empty() {
            let shown: Vec<&str> = hits.iter().take(4).map(String::as_str).collect();
            let extra = if hits.len() > 4 { " and more" } else { "" };
            reasons.push(format!(
                "This folder holds {}{extra}, which may contain keys or passwords.",
                shown.join(", ")
            ));
        }
        if !complete {
            note = "The folder is large; only part of it was checked for keys and passwords."
                .to_string();
        }
    }
    Verdict {
        level: if reasons.is_empty() {
            VerdictLevel::Ok
        } else {
            VerdictLevel::Warn
        },
        reasons,
        note,
    }
}

// ---------------------------------------------------------------------------
// Strict write gate (agent session / automation / readonly / sandbox)
// ---------------------------------------------------------------------------

/// True if running inside an automated agent session (agent-session env prefixes, see
/// `agent_gate`; `NFUA_AGENT_READONLY`, `NFUA_AUTOMATION`).
pub fn in_automation_session() -> bool {
    paths::in_automation() || nfua_common_rs::agent_gate::current_env_is_agent()
}

/// True if `$HOME` differs from the current user's real passwd home dir.
pub fn is_sandboxed() -> bool {
    let h = home_path();
    let real = fs::canonicalize(real_pw_dir()).unwrap_or_else(|_| real_pw_dir());
    h != real
}

/// Returns `None` if real shares may be written, else a human-readable refusal reason.
/// Test paths (`NFUA_SHARING_SMBCONF` pointing to a private config) are writable unless
/// `NFUA_SHARING_READONLY=1` is explicitly set? Wait: matching Python `shares.write_gate()`:
/// if `!is_real()` returns `None` (so test sandboxes with a private smb.conf can test writes!).
pub fn write_gate() -> Option<String> {
    if !is_real() {
        return None;
    }
    if env_opt("READONLY").as_deref() == Some("1") {
        return Some("Read-only (NFUA_SHARING_READONLY=1).".to_string());
    }
    if in_automation_session() {
        return Some(
            "Opened from an automation session: you can look, not change. Open it from the \
             desktop (right-click the folder) to share."
                .to_string(),
        );
    }
    if is_sandboxed() {
        return Some("Read-only inside a test sandbox.".to_string());
    }
    None
}

// ---------------------------------------------------------------------------
// Usershare mutations (`net usershare`)
// ---------------------------------------------------------------------------

fn run_net(args: &[&str]) -> Result<String, String> {
    let net_bin = prog("net", "net");
    let mut cmd = clean_command(&net_bin);
    if !is_real() {
        cmd.arg("-s").arg(smbconf_path());
    }
    cmd.arg("usershare");
    cmd.args(args);
    let out = cmd
        .output()
        .map_err(|e| format!("net could not run: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let raw = if !stderr.trim().is_empty() {
            stderr
        } else if !stdout.trim().is_empty() {
            stdout
        } else {
            std::borrow::Cow::Borrowed("net usershare failed")
        };
        let msg: String = raw
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(400)
            .collect();
        return Err(msg);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn timestamp_now() -> String {
    let mut t: libc::time_t = 0;
    unsafe {
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

pub fn log_change(what: &str) {
    let d = data_dir();
    if fs::create_dir_all(&d).is_err() {
        return;
    }
    let tag = if is_real() { "" } else { " [test]" };
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(d.join("changes.log"))
    {
        let _ = writeln!(f, "{} {what}{tag}", timestamp_now());
    }
}

/// The folder path as `net usershare add` gets it. A lossy conversion could point Samba at a
/// different folder (one really named with U+FFFD), and a line break would end up inside the
/// usershare file, so both are refused.
pub fn share_path_arg(rp: &Path) -> Result<String, String> {
    let Some(s) = rp.to_str() else {
        return Err("This folder's path isn't valid text (UTF-8), so it can't be shared. \
                    Rename the folder and try again."
            .to_string());
    };
    if s.chars().any(char::is_control) {
        return Err("This folder's path contains a line break or another control character, \
                    so it can't be shared. Rename the folder and try again."
            .to_string());
    }
    Ok(s.to_string())
}

#[allow(clippy::too_many_arguments)]
pub fn add_share(
    name: &str,
    path: &Path,
    acl: &[(String, char)],
    comment: &str,
    guest_ok: bool,
    replace: bool,
    conf: &Conf,
    allow_warned: bool,
) -> Result<(), String> {
    if let Some(why) = write_gate() {
        return Err(why);
    }
    let v = check_folder(path, !allow_warned);
    if v.level == VerdictLevel::Refuse || (v.level == VerdictLevel::Warn && !allow_warned) {
        return Err(v.reasons.join(" "));
    }
    let st = usershare_dir_state(conf);
    if st != "ok" {
        return Err(usershare_problem_text(st).to_string());
    }
    let existing = read_shares(conf);
    let mine = existing
        .iter()
        .any(|s| s.name.eq_ignore_ascii_case(name));
    let own: Vec<&str> = if replace && mine { vec![name] } else { vec![] };
    if let Some(prob) = name_problem(name, conf, &existing, &own) {
        return Err(prob);
    }
    if acl.is_empty() {
        return Err("Choose at least one person to share with.".to_string());
    }
    for (sid, letter) in acl {
        if !matches!(letter, 'R' | 'F' | 'D') || !is_valid_sid(sid) {
            return Err(format!("Bad permission entry {sid}:{letter}"));
        }
    }
    if guest_ok && conf.password_protected() {
        return Err("Password protected sharing is on: guests can't be let in.".to_string());
    }
    if let Some(prob) = comment_problem(comment) {
        return Err(prob);
    }
    let rp = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let rp_str = share_path_arg(&rp)?;
    let acl_s = acl_text(acl);
    let guest_arg = format!("guest_ok={}", if guest_ok { "y" } else { "n" });
    run_net(&["add", name, &rp_str, comment, &acl_s, &guest_arg])?;
    log_change(&format!(
        "share {name} {rp_str} {acl_s} guest_ok={}",
        if guest_ok { "y" } else { "n" }
    ));
    Ok(())
}

pub fn delete_share(name: &str, conf: &Conf) -> Result<(), String> {
    if let Some(why) = write_gate() {
        return Err(why);
    }
    if name.starts_with('-') {
        return Err("A share name can't start with '-'.".to_string());
    }
    if !read_shares(conf)
        .iter()
        .any(|s| s.name.eq_ignore_ascii_case(name))
    {
        return Err(format!("There is no share called {name}."));
    }
    run_net(&["delete", name])?;
    log_change(&format!("stop {name}"));
    Ok(())
}

pub fn stop_sharing(path: &Path, conf: &Conf) -> Result<Vec<String>, String> {
    let names: Vec<String> = shares_for(path, conf).into_iter().map(|s| s.name).collect();
    for n in &names {
        delete_share(n, conf)?;
    }
    Ok(names)
}

pub fn set_guest_flags(guest_ok: bool, conf: &Conf) -> Result<Vec<String>, String> {
    if let Some(why) = write_gate() {
        return Err(why);
    }
    let my_uid = unsafe { libc::getuid() };
    let mut done = Vec::new();
    for s in read_shares(conf) {
        if s.guest_ok == guest_ok {
            continue;
        }
        let Ok(meta) = fs::metadata(&s.file) else {
            continue;
        };
        if meta.uid() != my_uid {
            continue;
        }
        let mut acl = s.acl.clone();
        if guest_ok && !acl.iter().any(|(sid, _)| sid == EVERYONE) {
            acl.push((EVERYONE.to_string(), 'R'));
        }
        let acl_s = acl_text(&acl);
        let guest_arg = format!("guest_ok={}", if guest_ok { "y" } else { "n" });
        if s.name.starts_with('-') {
            return Err("A share name can't start with '-'.".to_string());
        }
        if let Some(prob) = comment_problem(&s.comment) {
            return Err(prob);
        }
        let share_path = Path::new(&s.path);
        let verdict = check_folder(share_path, false);
        if verdict.level == VerdictLevel::Refuse {
            return Err(verdict.reasons.join(" "));
        }
        let canon = fs::canonicalize(share_path)
            .map_err(|e| format!("Share folder {} is no longer accessible: {e}", s.path))?;
        let canon_str = share_path_arg(&canon)?;
        run_net(&["add", &s.name, &canon_str, &s.comment, &acl_s, &guest_arg])?;
        done.push(s.name);
    }
    if !done.is_empty() {
        log_change(&format!(
            "guest_ok={} for {}",
            if guest_ok { "y" } else { "n" },
            done.join(",")
        ));
    }
    Ok(done)
}

/// Returns list of own share network paths (`\\HOST\Share`) that would open to guests.
pub fn own_share_network_paths(conf: &Conf) -> Vec<String> {
    let my_uid = unsafe { libc::getuid() };
    read_shares(conf)
        .into_iter()
        .filter(|s| {
            fs::metadata(&s.file)
                .map(|m| m.uid() == my_uid)
                .unwrap_or(false)
        })
        .map(|s| network_path(&s.name, None))
        .collect()
}

/// Complete state snapshot matching Python `shares.state()`.
/// Whether this computer announces its file sharing on the local network (read-only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MdnsState {
    /// The mDNS daemon's services folder exists.
    pub installed: bool,
    /// The helper's own `_smb._tcp` announcement is in place.
    pub advertised: bool,
    /// A file of the same name that the helper did not write (left alone).
    pub foreign: bool,
}

impl MdnsState {
    pub fn summary(&self) -> &'static str {
        match (self.installed, self.advertised, self.foreign) {
            (false, _, _) => "mDNS daemon not installed",
            (_, true, _) => "on (_smb._tcp, port 445)",
            (_, _, true) => "a service file of its own is in place (left as it is)",
            _ => "off (announced while file sharing is on)",
        }
    }
}

pub fn mdns_state_at(service_file: &Path) -> MdnsState {
    let installed = service_file.parent().is_some_and(Path::is_dir);
    let text = fs::read_to_string(service_file).ok();
    let advertised = text.as_deref().is_some_and(|t| t.contains(MDNS_MARK) && t.contains("_smb._tcp"));
    MdnsState { installed, advertised, foreign: text.is_some() && !advertised }
}

pub fn mdns_state() -> MdnsState {
    mdns_state_at(Path::new(&prog("mdns_smb_service", MDNS_SMB_SERVICE)))
}

pub fn state_json(with_units: bool) -> Value {
    let conf = Conf::load(None);
    let shares: Vec<Value> = read_shares(&conf).iter().map(Share::as_json).collect();
    let mut obj = serde_json::Map::new();
    obj.insert("smb_conf".into(), json!(conf.path.to_string_lossy()));
    obj.insert("real".into(), json!(is_real()));
    obj.insert("include".into(), json!(conf.included));
    obj.insert("usershares".into(), json!(usershare_dir_state(&conf)));
    obj.insert(
        "usershare_dir".into(),
        json!(conf.usershare_dir.to_string_lossy()),
    );
    obj.insert(
        "password_protected".into(),
        json!(conf.password_protected()),
    );
    obj.insert("map_to_guest".into(), json!(conf.map_to_guest));
    obj.insert("hosts_allow".into(), json!(conf.hosts_allow));
    obj.insert("workgroup".into(), json!(conf.workgroup));
    obj.insert("host".into(), json!(hostname()));
    obj.insert("addresses".into(), json!(addresses()));
    obj.insert("service_installed".into(), json!(service_installed()));
    obj.insert("write_gate".into(), json!(write_gate()));
    obj.insert("shares".into(), Value::Array(shares));
    obj.insert("conf_shares".into(), json!(conf.sections));
    if with_units {
        obj.insert("units".into(), serde_json::to_value(unit_states()).unwrap_or(json!({})));
        obj.insert("mdns".into(), serde_json::to_value(mdns_state()).unwrap_or(json!({})));
    }
    Value::Object(obj)
}
