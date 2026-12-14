//! What the package helper knows about requests, plans and update sets.
//!
//! A request is checked completely before anything runs. The command line of the real job and of its
//! simulation come from one function, so what was checked is what runs. Never built here: a release
//! upgrade, or any switch that changes held, essential or unsigned packages.

use crate::dirfd::Dir;
use crate::error::{HelperError, Result};
use crate::runner::{Io, Output, Runner, Tool};
use crate::{points, read_optional, safety, store, Config};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const APT_ENV: &[(&str, &str)] = &[
    ("LANG", "C.UTF-8"),
    ("LANGUAGE", "C"),
    ("APT_LISTCHANGES_FRONTEND", "none"),
    ("APT_LISTBUGS_FRONTEND", "none"),
    ("NEEDRESTART_MODE", "l"),
];
const REAL_OPTIONS: &[&str] = &[
    "--yes", "-o", "Dpkg::Options::=--force-confdef", "-o", "Dpkg::Options::=--force-confold", "-o", "Dpkg::Use-Pty=0",
    "-o", "APT::Color=0",
];

/// Operations of a request, sorted by name.
pub const OPS: &[&str] = &[
    "autoremove", "change", "deb", "full-upgrade", "install", "purge", "refresh", "reinstall", "remove", "update",
    "update-all",
];
const NEED_PACKAGES: &[&str] = &["install", "remove", "purge", "update", "reinstall"];
pub const MAX_DEB: u64 = 4 << 30;
const MAX_PACKAGES: usize = 500;
const COMPONENTS: &[&str] = &["universe", "multiverse", "restricted"];

/// Removing one of these would end the running session, break booting, or break the way to put it back.
const CRITICAL: &[&str] = &[
    "xserver-xorg-core", "xserver-xorg", "xorg", "lightdm", "xfwm4", "xfconf", "xfce4-session", "python3",
    "python3-minimal", "python3-pyqt6", "python3-gi", "libqt6core6", "libqt6gui6", "libqt6widgets6", "dbus",
    "dbus-daemon", "dbus-system-bus-common", "systemd", "systemd-sysv", "libpam-systemd", "polkitd", "pkexec",
    "sudo", "apt", "dpkg", "libc6", "bash", "coreutils", "login",
    "nfua-shell-rs", "nfua-shell", "nfua-shell-bin", "nfua-dm", "nfua-dm-rs", "nfua-greeter",
    "nfua-greeter-rs", "nfua-wm", "nfua-wm-rs", "nfua-sessiond", "nfua-session-rs", "nfua-helperd",
    "nfua-helperd-rs", "nfua-sched", "nfua-sched-rs", "nfua-lockscreen", "nfua-desktop",
    "nfua-release", "nfua-keyring", "btrfs-progs", "cryptsetup", "cryptsetup-initramfs",
    "initramfs-tools", "shim-signed", "grub-efi-amd64-signed", "grub-efi-amd64-bin", "grub-pc", "grub-pc-bin",
    "grub2-common",
];

const DISTRIBUTION: &str = include_str!("../data/distribution.txt");

/// Values of one kind in the data file.
pub fn facts(kind: &'static str) -> impl Iterator<Item = &'static str> {
    DISTRIBUTION.lines().filter_map(move |l| l.strip_prefix(kind)?.strip_prefix(' ').map(str::trim))
}

fn invalid<T>(m: impl Into<String>) -> Result<T> {
    Err(HelperError::invalid(m))
}

/// The name without its architecture.
pub fn base(name: &str) -> &str {
    name.split(':').next().unwrap_or(name)
}

pub fn check_critical<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let hit: Vec<&str> = names.into_iter().filter(|n| CRITICAL.contains(&base(n))).collect();
    if hit.is_empty() {
        Ok(())
    } else {
        invalid(format!("removing {} would end the running session at once", hit.join(", ")))
    }
}

/// A package name that the package manager cannot read as "remove this one" (`name-`).
fn check_name(n: &str) -> Result<()> {
    safety::check_package(n)?;
    if base(n).ends_with('-') { invalid(format!("not a package name: {n:?}")) } else { Ok(()) }
}

pub fn check_version(v: &str) -> bool {
    (1..=128).contains(&v.len())
        && v.as_bytes()[0].is_ascii_alphanumeric()
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || b".+~:-".contains(&b))
}

// ---------------------------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Accept {
    pub remove: Vec<String>,
    pub downgrade: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Expect {
    pub folder: String,
    pub glob: String,
    pub min: u64,
}

/// One call of the package manager.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Change {
    pub op: String,
    pub packages: Vec<String>,
    /// Optional structured version pins (`package -> version`) for install/reinstall/update/change.
    pub versions: BTreeMap<String, String>,
    /// Removed in the same run (`change`, `undo`).
    pub drop: Vec<String>,
    /// Package files (`deb`, `undo`): the helper's own copies.
    pub files: Vec<String>,
    pub accept: Accept,
    /// Every package file is in the download cache already (verified by the parallel download): the
    /// real run gets `--no-download`, so a missing or wrong file is an error, never a quiet fetch.
    pub no_download: bool,
}

impl Change {
    pub fn corefonts(&self) -> bool {
        matches!(self.op.as_str(), "install" | "reinstall" | "change" | "update")
            && self.packages.iter().any(|p| base(p) == "ttf-mscorefonts-installer")
    }

    pub fn new(op: &str, packages: Vec<String>, accept: Accept) -> Self {
        Self { op: op.into(), packages, accept, ..Self::default() }
    }
    pub fn refresh() -> Self {
        Self::new("refresh", vec![], Accept::default())
    }
}

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub token: String,
    pub change: Change,
    /// Path and the hash the user saw.
    pub deb: Option<(String, String)>,
    pub debconf: bool,
    pub mscorefonts_accepted: bool,
    pub components: Vec<String>,
    pub expect: Option<Expect>,
    pub note: String,
    pub restore_type: Option<String>,
    pub restore_skip: bool,
    /// Full Control: the user typed this kernel's version to remove it although it is protected.
    pub kernel_override: Option<String>,
    /// Per-request download settings (`{"parallel": bool, "workers": 1..8}`).
    pub download: Option<Value>,
}

/// A JSON object with only the known keys, and its token.
pub fn object(text: &str, keys: &[&str]) -> Result<(Map<String, Value>, String)> {
    if text.len() > 4 << 20 {
        return invalid("the request is too large");
    }
    let Ok(Value::Object(m)) = serde_json::from_str(text) else { return invalid("the request must be a JSON object") };
    if let Some(k) = m.keys().find(|k| *k != "token" && !keys.contains(&k.as_str())) {
        return invalid(format!("unknown request key {:?}", k.chars().take(40).collect::<String>()));
    }
    let token = m.get("token").and_then(Value::as_str).unwrap_or("");
    let hex = token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !(16..=64).contains(&token.len()) || !hex {
        return invalid("the job token must be 16 to 64 hex digits");
    }
    let token = token.to_string();
    Ok((m, token))
}

fn texts(v: Option<&Value>, what: &str, max: usize) -> Result<Vec<String>> {
    let Some(v) = v else { return Ok(Vec::new()) };
    let list: Option<Vec<String>> =
        v.as_array().filter(|a| a.len() <= max).and_then(|a| a.iter().map(|x| x.as_str().map(str::to_string)).collect());
    let Some(list) = list else { return invalid(format!("{what} must be a list of at most {max} texts")) };
    if list.iter().collect::<BTreeSet<_>>().len() != list.len() {
        return invalid(format!("{what}: something is named twice"));
    }
    Ok(list)
}

pub fn check_names(v: Option<&Value>, what: &str) -> Result<Vec<String>> {
    let list = texts(v, what, MAX_PACKAGES)?;
    list.iter().try_for_each(|n| check_name(n))?;
    Ok(list)
}

pub fn check_accept(v: Option<&Value>) -> Result<Accept> {
    let empty = Map::new();
    let m = match v {
        None => &empty,
        Some(Value::Object(m)) if m.keys().all(|k| k == "remove" || k == "downgrade") => m,
        _ => return invalid("accept may hold only remove and downgrade lists"),
    };
    let a = Accept {
        remove: check_names(m.get("remove"), "accepted removals")?,
        downgrade: check_names(m.get("downgrade"), "accepted downgrades")?,
    };
    check_critical(a.remove.iter().map(String::as_str))?;
    Ok(a)
}

fn check_deb_path(p: &str) -> Result<()> {
    let plain = p.len() <= 4096
        && p.ends_with(".deb")
        && !p.chars().any(char::is_control)
        && p.strip_prefix('/').is_some_and(|r| r.split('/').all(|s| !matches!(s, "" | "." | "..")));
    if plain { Ok(()) } else { invalid("the package file must be given as a plain, full path to a .deb file") }
}

fn flag(v: Option<&Value>, what: &str) -> Result<bool> {
    match v {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        _ => invalid(format!("{what} is true or false")),
    }
}

fn is_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A `Run` request with every key known and every value checked.
pub fn check_request(text: &str) -> Result<Request> {
    let (m, token) = object(text, &[
        "op", "packages", "versions", "deb", "sha256", "accept", "debconf", "components", "expect", "remove", "note",
        "restore", "kernel_override", "download", "mscorefonts_accepted",
    ])?;
    let op = m.get("op").and_then(Value::as_str).unwrap_or("");
    if !OPS.contains(&op) {
        return invalid(format!("unknown operation {:?}", op.chars().take(40).collect::<String>()));
    }
    let packages = check_names(m.get("packages"), "packages")?;
    if NEED_PACKAGES.contains(&op) && packages.is_empty() {
        return invalid(format!("{op} needs at least one package name"));
    }
    if !NEED_PACKAGES.contains(&op) && op != "change" && !packages.is_empty() {
        return invalid(format!("{op} takes no package names"));
    }
    let mut r = Request { token, ..Request::default() };
    r.change = Change::new(op, packages, check_accept(m.get("accept"))?);
    if let Some(v) = m.get("versions") {
        let Some(obj) = v.as_object().filter(|o| o.len() <= MAX_PACKAGES) else {
            return invalid("versions must be an object mapping package names to versions");
        };
        if !obj.is_empty() && !matches!(op, "install" | "reinstall" | "update" | "change") {
            return invalid("versions may only be given with install, reinstall, update or change");
        }
        for (pkg, ver_v) in obj {
            check_name(pkg)?;
            if !r.change.packages.contains(pkg) {
                return invalid(format!("versions names {pkg:?}, which is not in packages"));
            }
            let Some(ver) = ver_v.as_str().filter(|s| check_version(s)) else {
                return invalid(format!("not a valid package version for {pkg:?}"));
            };
            r.change.versions.insert(pkg.clone(), ver.to_string());
        }
    }
    if m.contains_key("remove") && op != "change" {
        return invalid("only the change operation takes a remove list");
    }
    r.change.drop = check_names(m.get("remove"), "packages to remove")?;
    if op == "change" {
        let both = r.change.packages.iter().any(|p| r.change.drop.iter().any(|d| base(d) == base(p)));
        if both || (r.change.packages.is_empty() && r.change.drop.is_empty()) {
            return invalid("change needs packages to install or to remove, each on one side only");
        }
    }
    check_critical(r.change.drop.iter().map(String::as_str))?;
    if op == "remove" || op == "purge" {
        check_critical(r.change.packages.iter().map(String::as_str))?;
    }
    if let Some(v) = m.get("restore") {
        let types = ["Install", "Update", "Driver"];
        let ok = v.as_object().is_some_and(|o| o.keys().all(|k| k == "type" || k == "skip"));
        let kind = v.get("type").map(|t| t.as_str().filter(|t| types.contains(t)));
        if !ok || kind == Some(None) {
            return invalid("restore: type (Install, Update, Driver) and skip");
        }
        r.restore_type = kind.flatten().map(str::to_string);
        r.restore_skip = flag(v.get("skip"), "restore: skip")?;
    }
    if let Some(v) = m.get("note") {
        let t = v.as_str().filter(|t| t.chars().count() <= 300 && !t.chars().any(char::is_control));
        r.note = t.ok_or_else(|| HelperError::invalid("note: one line of at most 300 characters"))?.to_string();
    }
    r.debconf = flag(m.get("debconf"), "debconf")?;
    r.mscorefonts_accepted = flag(m.get("mscorefonts_accepted"), "mscorefonts_accepted")?;
    if r.mscorefonts_accepted && !(r.debconf && r.change.corefonts()) {
        return invalid("mscorefonts_accepted requires a core fonts install with debconf");
    }
    if let Some(v) = m.get("kernel_override") {
        let ok = v.as_str().filter(|a| (1..=64).contains(&a.len()) && a.bytes().all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b)));
        if !matches!(op, "remove" | "purge") || ok.is_none() {
            return invalid("kernel_override names one kernel version, with remove or purge");
        }
        r.kernel_override = ok.map(str::to_string);
    }
    if let Some(v) = m.get("download") {
        let ok = v.as_object().is_some_and(|o| {
            o.iter().all(|(k, x)| match k.as_str() {
                "parallel" => x.is_boolean(),
                "workers" => x.as_u64().is_some_and(|n| (1..=8).contains(&n)),
                _ => false,
            })
        });
        if !ok {
            return invalid("download: parallel (true or false) and workers (1 to 8)");
        }
        r.download = Some(v.clone());
    }
    if m.contains_key("components") {
        r.components = texts(m.get("components"), "components", COMPONENTS.len())?;
        if op != "install" || r.components.is_empty() || r.components.iter().any(|c| !COMPONENTS.contains(&c.as_str())) {
            return invalid(format!("components: only {}, with an install", COMPONENTS.join(", ")));
        }
    }
    if let Some(v) = m.get("expect") {
        r.expect = Some(check_expect(op, v)?);
    }
    match (op, m.get("deb"), m.get("sha256")) {
        ("deb", Some(Value::String(p)), Some(Value::String(s))) if is_sha(s) => {
            check_deb_path(p)?;
            r.deb = Some((p.clone(), s.clone()));
        }
        ("deb", _, _) => return invalid("a package file needs its full path and the sha256 the user saw"),
        (_, None, None) => {}
        _ => return invalid("only the deb operation takes a file"),
    }
    Ok(r)
}

fn check_expect(op: &str, v: &Value) -> Result<Expect> {
    let keys = v.as_object().is_some_and(|o| o.keys().all(|k| ["folder", "glob", "min"].contains(&k.as_str())));
    let folder = v["folder"].as_str().unwrap_or("");
    let glob = v.get("glob").map_or(Some("*"), Value::as_str).unwrap_or("");
    let min = v.get("min").map_or(Some(1), Value::as_u64).unwrap_or(0);
    let rest = folder.strip_prefix("/usr/share/").unwrap_or("");
    let ok = keys
        && (op == "install" || op == "reinstall")
        && (1..=200).contains(&rest.len())
        && rest.split('/').all(|s| !matches!(s, "." | ".."))
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/+-".contains(&b))
        && (1..=40).contains(&glob.len())
        && glob.bytes().all(|b| b.is_ascii_alphanumeric() || b"*?._-".contains(&b))
        && (1..=10000).contains(&min);
    if ok {
        Ok(Expect { folder: folder.into(), glob: glob.into(), min })
    } else {
        invalid("expect: a folder below /usr/share, a simple pattern and a count of 1 to 10000, with an install")
    }
}

/// `*` and `?` only.
pub fn glob_match(p: &[u8], s: &[u8]) -> bool {
    match (p.first(), s.first()) {
        (None, None) => true,
        (Some(b'*'), _) => glob_match(&p[1..], s) || (!s.is_empty() && glob_match(p, &s[1..])),
        (Some(b'?'), Some(_)) => glob_match(&p[1..], &s[1..]),
        (Some(a), Some(b)) if a == b => glob_match(&p[1..], &s[1..]),
        _ => false,
    }
}

/// A file name in the download cache: `name_version_arch.deb`.
pub fn cache_name(f: &str) -> Option<(String, String)> {
    let mut p = f.strip_suffix(".deb")?.split('_');
    let (name, version, arch) = (p.next()?, p.next()?, p.next()?);
    let version = version.replace("%3a", ":").replace("%3A", ":");
    let arch_ok = !arch.is_empty() && arch.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    (p.next().is_none() && safety::check_package(name).is_ok() && check_version(&version) && arch_ok)
        .then(|| (name.to_string(), version))
}

#[derive(Debug, Clone)]
pub struct Clean {
    pub kernels: Vec<String>,
    pub cache: Vec<String>,
    pub sets: Vec<String>,
}

pub fn check_clean(text: &str) -> Result<(String, Clean)> {
    let (m, token) = object(text, &["kernels", "cache", "sets"])?;
    let c = Clean {
        kernels: check_names(m.get("kernels"), "kernel packages")?,
        cache: texts(m.get("cache"), "cache", 20000)?,
        sets: texts(m.get("sets"), "sets", 100)?,
    };
    if c.kernels.iter().any(|k| !k.starts_with("linux-")) {
        return invalid("only linux-* packages are removed as old kernels");
    }
    if c.cache.iter().any(|f| cache_name(f).is_none()) {
        return invalid("cache entries are plain .deb file names");
    }
    if c.sets.iter().any(|s| !points::is_id(s)) {
        return invalid("sets are update set ids");
    }
    if c.kernels.is_empty() && c.cache.is_empty() && c.sets.is_empty() {
        return invalid("nothing to clean");
    }
    Ok((token, c))
}

// ---------------------------------------------------------------------------------------------
// Command lines and plans
// ---------------------------------------------------------------------------------------------

/// The arguments for `apt-get`.
pub fn command(c: &Change, simulate: bool, status_fd: Option<i32>) -> Result<Vec<String>> {
    let mut a: Vec<String> = if simulate { vec!["-s".into()] } else { REAL_OPTIONS.iter().map(|s| s.to_string()).collect() };
    if let Some(fd) = status_fd {
        a.extend(["-o".into(), format!("APT::Status-Fd={fd}")]);
    }
    let op = c.op.as_str();
    if c.corefonts() {
        a.push("--no-install-recommends".into());
    }
    // The simulation shows removals; the real run stops instead of removing what nobody accepted.
    if !simulate && c.accept.remove.is_empty() && !["refresh", "remove", "purge", "autoremove"].contains(&op) {
        a.push("--no-remove".into());
    }
    if op != "refresh" && !c.accept.downgrade.is_empty() {
        a.push("--allow-downgrades".into());
    }
    if !simulate && c.no_download && op != "refresh" {
        a.push("--no-download".into());
    }
    let words: &[&str] = match op {
        "refresh" => &["update"],
        "install" | "change" | "deb" | "undo" => &["install"],
        "remove" => &["remove"],
        "purge" => &["purge"],
        "update" => &["install", "--only-upgrade"],
        "reinstall" => &["install", "--reinstall"],
        "update-all" => &["upgrade", "--with-new-pkgs"],
        "full-upgrade" => &["full-upgrade"],
        "autoremove" => &["autoremove"],
        _ => return invalid("unknown operation"),
    };
    a.extend(words.iter().map(|s| s.to_string()));
    if c.files.iter().any(|f| !f.starts_with('/') || !f.ends_with(".deb")) || (op == "deb") != (c.files.len() == 1 && op == "deb") {
        return invalid("a package file must be given by its full path");
    }
    a.extend(c.files.iter().cloned());
    for p in &c.packages {
        if let Some(ver) = c.versions.get(p) {
            check_name(p)?;
            if !check_version(ver) {
                return invalid(format!("not a valid package version for {p:?}"));
            }
            a.push(format!("{p}={ver}"));
        } else {
            a.push(p.clone());
        }
    }
    a.extend(c.drop.iter().map(|n| format!("{n}-")));
    Ok(a)
}

/// The words of `apt-get --print-uris` for the same change as the real run (same operation words and
/// packages, `--no-remove` by the same rule, no dpkg options). The hashes printed are SHA-256 from the
/// signed index, never MD5.
pub fn print_uris_command(c: &Change) -> Result<Vec<String>> {
    let mut words = command(c, true, None)?;
    if words.first().map(String::as_str) == Some("-s") {
        words.remove(0);
    }
    let mut a: Vec<String> = ["--print-uris", "-qq", "-o", "Acquire::ForceHash=SHA256"].map(String::from).to_vec();
    if c.accept.remove.is_empty() && !["refresh", "remove", "purge", "autoremove"].contains(&c.op.as_str()) {
        a.push("--no-remove".into());
    }
    a.extend(words);
    Ok(a)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Item {
    pub name: String,
    pub version: String,
    /// The version that is installed now.
    pub from: Option<String>,
    pub arch: String,
    pub origin: String,
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub ok: bool,
    pub rc: Option<i32>,
    pub install: Vec<Item>,
    pub upgrade: Vec<Item>,
    pub downgrade: Vec<Item>,
    pub reinstall: Vec<Item>,
    /// `from` = the version that goes; `origin` = `purge` or empty.
    pub remove: Vec<Item>,
    lists: BTreeMap<&'static str, Vec<String>>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

const SECTIONS: &[(&str, &str)] = &[
    ("will be DOWNGRADED", "downgraded"),
    ("have been kept back", "kept_back"),
    ("deferred due to phasing", "phased"),
    ("no longer required", "autoremovable"),
    ("held packages will be changed", "held_changed"),
    ("essential packages will be removed", "essential_removed"),
    ("Suggested packages", "suggested"),
    ("Recommended packages", "recommended"),
];

/// `name [old] (new origin [arch])`
fn inst_line(l: &str) -> Option<Item> {
    let (name, rest) = l.split_once(' ')?;
    let (from, rest) = match rest.strip_prefix('[') {
        Some(r) => r.split_once("] ").map(|(v, r)| (Some(v.to_string()), r))?,
        None => (None, rest),
    };
    let inner = rest.strip_prefix('(')?;
    let inner = &inner[..inner.find("])")?];
    let (head, arch) = inner.rsplit_once('[')?;
    let (version, origin) = head.split_once(' ').unwrap_or((head, ""));
    (safety::check_package(name).is_ok() && check_version(version)).then(|| Item {
        name: name.into(),
        version: version.into(),
        from,
        arch: arch.split(':').next().unwrap_or("").trim().into(),
        origin: origin.trim().into(),
    })
}

impl Plan {
    /// Read the simulation. A line about a change that is not understood makes the plan an error.
    pub fn parse(text: &str, rc: Option<i32>) -> Self {
        let mut p = Plan { rc, ..Plan::default() };
        let mut section = None;
        let mut changed = Vec::new();
        for raw in text.lines() {
            let l = raw.trim_end();
            if raw.starts_with("  ") && !raw.starts_with("   ") {
                if let Some(key) = section {
                    p.lists.entry(key).or_default().extend(l.split_whitespace().filter(|n| !n.starts_with('(')).map(str::to_string));
                }
                continue;
            }
            section = None;
            if l.ends_with(':') && (l.starts_with("The following") || l.ends_with("packages:")) {
                section = Some(SECTIONS.iter().find(|s| l.contains(s.0)).map_or("other", |s| s.1));
            } else if let Some(r) = l.strip_prefix("Inst ") {
                match inst_line(r) {
                    Some(i) => changed.push(i),
                    None => p.errors.push(format!("the plan could not be read: {l}")),
                }
            } else if let Some((verb, r)) = l.split_once(' ').filter(|x| x.0 == "Remv" || x.0 == "Purg") {
                let mut w = r.split(' ');
                let name = w.next().unwrap_or("").to_string();
                if safety::check_package(&name).is_err() {
                    p.errors.push(format!("the plan could not be read: {l}"));
                }
                let from = w.next().and_then(|v| v.strip_prefix('[')?.strip_suffix(']')).map(str::to_string);
                p.remove.push(Item { name, from, origin: if verb == "Purg" { "purge".into() } else { String::new() }, ..Item::default() });
            } else if let Some(e) = l.strip_prefix("E: ") {
                p.errors.push(e.into());
            } else if let Some(e) = l.strip_prefix("W: ") {
                p.warnings.push(e.into());
            }
        }
        for i in changed {
            let list = match &i.from {
                None => &mut p.install,
                Some(_) if p.lists.get("downgraded").is_some_and(|d| d.contains(&i.name)) => &mut p.downgrade,
                Some(v) if *v == i.version => &mut p.reinstall,
                Some(_) => &mut p.upgrade,
            };
            list.push(i);
        }
        for l in p.lists.values_mut() {
            l.sort();
            l.dedup();
        }
        p.ok = rc == Some(0) && p.errors.is_empty();
        if !p.ok && p.errors.is_empty() {
            let last: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
            p.errors = last[last.len().saturating_sub(3)..].iter().map(|s| s.to_string()).collect();
            if p.errors.is_empty() {
                p.errors.push("the package manager could not plan this".into());
            }
        }
        p
    }

    pub fn list(&self, key: &str) -> &[String] {
        self.lists.get(key).map(Vec::as_slice).unwrap_or_default()
    }

    pub fn empty(&self) -> bool {
        [&self.install, &self.upgrade, &self.downgrade, &self.remove].iter().all(|l| l.is_empty())
    }

    /// A package of the request is not in the lists that were downloaded.
    pub fn missing_candidate(&self) -> bool {
        !self.ok
            && self.errors.iter().map(|e| e.to_lowercase()).any(|e| {
                e.contains("has no installation candidate") || e.contains("unable to locate package")
            })
    }

    pub fn json(&self, c: &Change) -> Value {
        let items = |l: &[Item]| -> Vec<Value> {
            l.iter()
                .map(|i| {
                    let mut v = json!({
                        "name": i.name, "version": i.version, "arch": i.arch, "origin": i.origin,
                        "security": i.origin.contains("-security"),
                    });
                    if let Some(f) = &i.from {
                        v["from"] = json!(f);
                    }
                    v
                })
                .collect()
        };
        let remove: Vec<Value> = self
            .remove
            .iter()
            .map(|i| json!({"name": i.name, "version": i.from.clone().unwrap_or_default(), "purge": i.origin == "purge"}))
            .collect();
        let mut v = json!({
            "ok": self.ok, "rc": self.rc, "op": c.op, "packages": c.packages, "install": items(&self.install),
            "upgrade": items(&self.upgrade), "downgrade": items(&self.downgrade),
            "reinstall": items(&self.reinstall), "remove": remove, "errors": self.errors, "warnings": self.warnings,
        });
        for (_, key) in &SECTIONS[1..] {
            v[*key] = json!(self.list(key));
        }
        v
    }

    /// Refuse what may never happen and what the user did not accept. The second kind is `PlanChanged`
    /// and carries the new plan.
    pub fn check(&self, c: &Change) -> Result<()> {
        if !self.ok {
            return Err(HelperError::failed(self.errors.join("; ")));
        }
        check_critical(self.remove.iter().map(|i| i.name.as_str()))?;
        for key in ["held_changed", "essential_removed"] {
            if !self.list(key).is_empty() {
                return invalid(format!("held or essential packages would change: {}", self.list(key).join(", ")));
            }
        }
        let matches_item = |accepted: &BTreeSet<String>, item: &Item| -> bool {
            if accepted.contains(&item.name) {
                return true;
            }
            if !item.name.contains(':') && !item.arch.is_empty() {
                return accepted.contains(&format!("{}:{}", item.name, item.arch));
            }
            false
        };
        let mut may: BTreeSet<String> = c.accept.remove.iter().cloned().collect();
        if c.op == "remove" || c.op == "purge" {
            may.extend(c.packages.iter().cloned());
        }
        let down: BTreeSet<String> = c.accept.downgrade.iter().cloned().collect();
        let out = |l: &[Item], ok: &BTreeSet<String>| -> Vec<String> {
            l.iter().filter(|i| !matches_item(ok, i)).map(|i| i.name.clone()).collect()
        };
        let (remove, downgrade) = (out(&self.remove, &may), out(&self.downgrade, &down));
        let differs = c.op == "autoremove"
            && (self.remove.len() != c.accept.remove.len()
                || !c.accept.remove.iter().all(|a| {
                    self.remove.iter().any(|i| {
                        i.name == *a || (!i.name.contains(':') && !i.arch.is_empty() && format!("{}:{}", i.name, i.arch) == *a)
                    })
                }));
        if remove.is_empty() && downgrade.is_empty() && !differs {
            return Ok(());
        }
        let mut bad = json!({"remove": remove, "downgrade": downgrade});
        if differs {
            bad["autoremove_list_differs"] = json!(true);
        }
        Err(HelperError::new(
            crate::error::Kind::PlanChanged,
            json!({"unaccepted": bad, "plan": self.json(c)}).to_string(),
        ))
    }
}

/// How the restore point made before this job is called: `(type, description)`.
pub fn restore_label(c: &Change, plan: &Plan, note: &str) -> (Option<&'static str>, String) {
    let few = |l: Vec<&str>| {
        let more = if l.len() > 4 { format!(" and {} more", l.len() - 4) } else { String::new() };
        l.iter().take(4).copied().collect::<Vec<_>>().join(", ") + &more
    };
    fn of(l: &[Item]) -> Vec<&str> {
        l.iter().map(|i| i.name.as_str()).collect()
    }
    let asked: Vec<&str> = c.packages.iter().map(String::as_str).collect();
    let new = [of(&plan.upgrade), of(&plan.install)].concat();
    let text = match c.op.as_str() {
        _ if !note.is_empty() => note.to_string(),
        "update" => format!("Update: {}", few(new)),
        "update-all" | "full-upgrade" if new.len() <= 4 => format!("Update: {}", few(new)),
        "update-all" | "full-upgrade" => format!("Update: {} packages", new.len()),
        "remove" | "purge" => format!("Remove: {}", few(asked)),
        "autoremove" => format!("Remove unneeded packages: {}", few(of(&plan.remove))),
        "reinstall" => format!("Install again: {}", few(asked)),
        "deb" => format!("Install a package file: {}", few(of(&plan.install))),
        "change" => format!("Install: {}; remove: {}", few(asked), few(of(&plan.remove))),
        _ => format!("Install: {}", few(asked)),
    };
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
    (c.op.contains("up").then_some("Update").filter(|_| ["update", "update-all", "full-upgrade"].contains(&c.op.as_str())), text)
}

// ---------------------------------------------------------------------------------------------
// The package manager and its files
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Installed {
    pub version: String,
    pub arch: String,
    pub status: String,
    pub bytes: u64,
}

const CACHE: &str = "/var/cache/apt/archives";
const SOURCES: &str = "/etc/apt/sources.list.d";
const STORE: &str = "rollback";

pub struct Apt {
    pub cfg: Config,
    pub runner: Arc<dyn Runner>,
    /// State folder of the package helper.
    pub state: PathBuf,
}

/// A host of the distribution's own archive.
fn own_host(uri: &str) -> bool {
    let rest = uri.strip_prefix("http://").or_else(|| uri.strip_prefix("https://")).unwrap_or("");
    let host = rest.split(['/', ':']).next().unwrap_or("").to_ascii_lowercase();
    facts("archive").any(|h| host == h || host.strip_suffix(h).is_some_and(|p| p.ends_with('.')))
}

/// Fields of one paragraph of a `.sources` file; a line that starts with a space goes on.
fn paragraph(p: &str) -> BTreeMap<String, String> {
    let (mut out, mut last) = (BTreeMap::<String, String>::new(), String::new());
    for l in p.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
        if l.starts_with([' ', '\t']) && !last.is_empty() {
            let v = out.entry(last.clone()).or_default();
            *v = format!("{v} {}", l.trim());
        } else if let Some((k, v)) = l.split_once(':') {
            last = k.trim().into();
            out.insert(last.clone(), v.trim().into());
        }
    }
    out
}

/// The components of an enabled entry of the distribution's own archive.
fn entry_components(f: &BTreeMap<String, String>) -> Option<Vec<&str>> {
    let get = |k: &str| f.get(k).map(String::as_str).unwrap_or("");
    let on = get("Types").split_whitespace().any(|t| t == "deb")
        && !get("Enabled").eq_ignore_ascii_case("no")
        && (get("URIs").split_whitespace().any(own_host) || facts("keyring").any(|k| get("Signed-By").contains(k)));
    on.then(|| get("Components").split_whitespace().collect())
}

/// The same for a line of a `.list` file.
fn line_components(l: &str) -> Option<Vec<&str>> {
    let w: Vec<&str> = l.split('#').next()?.split_whitespace().collect();
    if w.first() != Some(&"deb") {
        return None;
    }
    let uri = w.iter().position(|x| x.contains("://"))?;
    own_host(w[uri]).then(|| w.get(uri + 2..).unwrap_or_default().to_vec())
}

fn add_component(text: &str, comp: &str, sources: bool) -> String {
    let missing = |c: Option<Vec<&str>>| c.is_some_and(|c| c.contains(&"main") && !c.contains(&comp));
    if sources {
        let edit = |p: &str| {
            if !missing(entry_components(&paragraph(p))) {
                return p.to_string();
            }
            let l: Vec<String> = p
                .split('\n')
                .map(|l| if l.starts_with("Components:") { format!("{} {comp}", l.trim_end()) } else { l.into() })
                .collect();
            l.join("\n")
        };
        return text.split("\n\n").map(edit).collect::<Vec<_>>().join("\n\n");
    }
    let edit = |l: &str| {
        if !missing(line_components(l)) {
            return l.to_string();
        }
        let (code, note) = l.split_once('#').map_or((l, String::new()), |(a, b)| (a, format!(" #{b}")));
        format!("{} {comp}{note}", code.trim_end())
    };
    text.split('\n').map(edit).collect::<Vec<_>>().join("\n")
}

/// A refresh that failed only because an optional server could not be reached. Anything about
/// signatures, certificates or checksums, and the distribution's own archive, is never tolerated.
pub fn partial_refresh_ok(lines: &[String]) -> bool {
    const NEVER: &[&str] = &[
        "hash sum mismatch", "unexpected size", "size mismatch", "certificate", "handshake", "gpg error",
        "clearsigned", "signature", "badsig", "expkeysig", "revkeysig", "no_pubkey", "errsig", "uses weak",
        "not signed", "does not have a release file", "tls", "ssl",
    ];
    let low: Vec<String> = lines.iter().map(|l| l.to_lowercase()).collect();
    if low.iter().any(|l| NEVER.iter().any(|n| l.contains(n))) {
        return false;
    }
    let fetch = |l: &&String| ["err:", "e: failed to fetch", "w: failed to fetch"].iter().any(|p| l.starts_with(p));
    let failed: Vec<&String> = low.iter().filter(fetch).collect();
    !failed.is_empty()
        && !failed.iter().any(|l| l.split_whitespace().any(own_host))
        && !low.iter().any(|l| {
            l.starts_with("e: ") && !fetch(&l) && !l.starts_with("e: some index files failed to download")
        })
}

impl Apt {
    fn run(&self, tool: Tool, args: &[&str]) -> Result<Output> {
        self.runner.run_io(tool, args, Io { env: APT_ENV, ..Io::default() }).map_err(HelperError::failed)
    }

    pub fn simulate(&self, c: &Change) -> Result<Plan> {
        let a = command(c, true, None)?;
        let words: Vec<&str> = a.iter().map(String::as_str).collect();
        let o = self.run(Tool::AptGet, &words)?;
        Ok(Plan::parse(&format!("{}\n{}", o.stdout, o.stderr), o.code))
    }

    /// Every installed package by `name:arch`, and by its plain name (the computer's own
    /// architecture, when there are two).
    pub fn installed(&self) -> Result<BTreeMap<String, Installed>> {
        let form = "${Package}\t${Architecture}\t${Version}\t${db:Status-Status}\t${Installed-Size}\n";
        let o = self.run(Tool::DpkgQuery, &["-W", "-f", form])?;
        if !o.ok {
            return Err(HelperError::failed(format!("the list of installed packages could not be read: {}", o.why())));
        }
        let mut out: BTreeMap<String, Installed> = BTreeMap::new();
        let own = |a: &str| ["amd64", "arm64", "all"].contains(&a);
        for l in o.stdout.lines() {
            let [name, arch, version, status, size] = l.split('\t').collect::<Vec<_>>()[..] else { continue };
            if !["installed", "half-configured", "unpacked", "triggers-awaited", "triggers-pending"].contains(&status) {
                continue;
            }
            let p = Installed {
                version: version.into(),
                arch: arch.into(),
                status: status.into(),
                bytes: size.parse::<u64>().unwrap_or(0) * 1024,
            };
            if own(arch) || out.get(name).is_none_or(|o| !own(&o.arch)) {
                out.insert(name.into(), p.clone());
            }
            out.insert(format!("{name}:{arch}"), p);
        }
        Ok(out)
    }

    pub fn lists_empty(&self) -> bool {
        !safety::list(&self.cfg.path("/var/lib/apt/lists"))
            .iter()
            .any(|p| p.is_file() && p.file_name().and_then(OsStr::to_str).is_some_and(|n| n.contains("_Packages")))
    }

    /// Package, version and architecture a package file says it is.
    pub fn deb_fields(&self, file: &Path) -> Option<(String, String, String)> {
        let o = self.run(Tool::DpkgDeb, &["-f", file.to_str()?, "Package", "Version", "Architecture"]).ok().filter(|o| o.ok)?;
        let get = |k: &str| o.stdout.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(": ")).map(|v| v.trim().to_string());
        let (p, v, a) = (get("Package")?, get("Version")?, get("Architecture")?);
        (check_name(&p).is_ok() && check_version(&v)).then_some((p, v, a))
    }

    pub fn needs_i386(&self, c: &Change, deb: Option<&str>) -> bool {
        ["install", "reinstall", "change", "deb"].contains(&c.op.as_str())
            && c.packages.iter().map(|p| base(p)).chain(deb).any(|p| {
                facts("i386").any(|f| f.strip_suffix('*').map_or(f == p, |start| p.starts_with(start)))
            })
    }

    // --- package sources

    pub fn source_files(&self) -> Vec<(PathBuf, String)> {
        let mut files = safety::list(&self.cfg.path(SOURCES));
        files.retain(|p| p.extension().is_some_and(|e| e == "sources" || e == "list"));
        files.push(self.cfg.path("/etc/apt/sources.list"));
        files.into_iter().filter_map(|p| Some((p.clone(), read_optional(&p).ok()??))).collect()
    }

    pub fn components(&self) -> BTreeSet<String> {
        let mut on = BTreeSet::new();
        for (p, t) in self.source_files() {
            if p.extension().is_some_and(|e| e == "sources") {
                for f in t.split("\n\n").map(paragraph) {
                    on.extend(entry_components(&f).unwrap_or_default().into_iter().map(str::to_string));
                }
            } else {
                on.extend(t.lines().filter_map(line_components).flatten().map(str::to_string));
            }
        }
        on
    }

    /// The source files that must change to switch components on.
    pub fn with_components(&self, want: &[String]) -> Vec<store::Change> {
        self.source_files()
            .into_iter()
            .filter_map(|(p, old)| {
                let sources = p.extension().is_some_and(|e| e == "sources");
                let new = want.iter().fold(old.clone(), |t, c| add_component(&t, c, sources));
                (new != old).then(|| store::Change::write(p, new))
            })
            .collect()
    }

    // --- update sets

    fn store(&self) -> PathBuf {
        self.state.join(STORE)
    }

    pub fn set_dir(&self, id: &str) -> Result<PathBuf> {
        if points::is_id(id) { Ok(self.store().join(id)) } else { invalid("not an update set id") }
    }

    pub fn read_set(&self, id: &str) -> Option<Value> {
        let text = fs::read(self.set_dir(id).ok()?.join("set.json")).ok()?;
        serde_json::from_slice::<Value>(&text).ok().filter(|v| v["id"] == id)
    }

    pub fn write_set(&self, set: &Value) -> Result<()> {
        let f = self.set_dir(set["id"].as_str().unwrap_or(""))?.join("set.json");
        store::write_atomic(&f, set.to_string().as_bytes(), 0o644)
            .map_err(|e| HelperError::failed(format!("the update set was not recorded: {e}")))
    }

    fn set_ids(&self) -> Vec<String> {
        safety::list(&self.store())
            .iter()
            .filter_map(|p| p.file_name()?.to_str().filter(|n| points::is_id(n)).map(str::to_string))
            .collect()
    }

    /// Bytes of a set that was deleted.
    pub fn delete_set(&self, id: &str) -> u64 {
        let Ok(dir) = self.set_dir(id) else { return 0 };
        let size = safety::list(&dir).iter().filter_map(|p| fs::symlink_metadata(p).ok()).filter(|m| m.is_file()).map(|m| m.len()).sum();
        match Dir::open(&self.store()) {
            Ok(d) if d.remove_tree(OsStr::new(id)).is_empty() => size,
            _ => 0,
        }
    }

    /// Delete the oldest sets beyond `keep`.
    pub fn prune(&self, keep: usize, but: &str) {
        let all = self.set_ids();
        for id in &all[..all.len().saturating_sub(keep)] {
            if id != but {
                self.delete_set(id);
            }
        }
    }

    /// The cached package file of one version, checked by what the file itself says.
    fn cached(&self, name: &str, version: &str, arch: &str) -> Option<PathBuf> {
        let start = format!("{name}_{}_", version.replace(':', "%3a"));
        safety::list(&self.cfg.path(CACHE)).into_iter().find(|p| {
            let n = p.file_name().and_then(OsStr::to_str).unwrap_or("");
            n.starts_with(&start)
                && n.ends_with(".deb")
                && fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
                && self.is_deb(p, name, version, arch)
        })
    }

    fn is_deb(&self, p: &Path, name: &str, version: &str, arch: &str) -> bool {
        self.deb_fields(p).is_some_and(|(n, v, a)| n == name && v == version && (arch.is_empty() || a == arch || a == "all"))
    }

    /// Versions the configured sources still offer; `None` = could not be asked.
    fn offered(&self, names: &BTreeSet<String>) -> Option<BTreeSet<(String, String)>> {
        let mut out = BTreeSet::new();
        for part in names.iter().collect::<Vec<_>>().chunks(200) {
            let mut a = vec!["madison", "--"];
            a.extend(part.iter().map(|s| s.as_str()));
            let o = self.run(Tool::AptCache, &a).ok().filter(|o| o.ok)?;
            for l in o.stdout.lines() {
                if let [n, v, from, ..] = l.split('|').map(str::trim).collect::<Vec<_>>()[..] {
                    if !from.ends_with("Sources") {
                        out.insert((n.to_string(), v.to_string()));
                    }
                }
            }
        }
        Some(out)
    }

    fn download(&self, name: &str, version: &str, dir: &Path) -> Option<PathBuf> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        // Download inside an isolated staging subdirectory accessible to `_apt` when running as
        // root so `apt-get download` keeps its `_apt` sandbox instead of running as root.
        let stage_name = format!(".dl-{}-{}", std::process::id(), store::unix_now_f64().to_bits());
        let stage = dir.join(&stage_name);
        fs::DirBuilder::new().mode(0o700).create(&stage).ok()?;
        struct StageCleanup<'a> {
            parent: &'a Path,
            name: String,
        }
        impl Drop for StageCleanup<'_> {
            fn drop(&mut self) {
                if let Ok(d) = Dir::open(self.parent) {
                    let _ = d.remove_tree(OsStr::new(&self.name));
                }
            }
        }
        let _cleanup = StageCleanup { parent: dir, name: stage_name };
        // SAFETY: `geteuid` has no preconditions.
        let is_root = unsafe { libc::geteuid() } == 0;
        if is_root {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
            // The thread-safe lookup (this runs inside the multi-threaded daemon).
            if let Some(apt_uid) = crate::fetch::apt_user() {
                let _ = std::os::unix::fs::chown(&stage, Some(apt_uid), Some(0));
            }
        }
        let what = format!("{name}={version}");
        let a = ["download", &what];
        self.runner
            .run_io(Tool::AptGet, &a, Io { env: APT_ENV, dir: Some(&stage), ..Io::default() })
            .ok()
            .filter(|o| o.ok)?;
        let found: Vec<PathBuf> = safety::list(&stage)
            .into_iter()
            .filter(|p| {
                p.extension().is_some_and(|e| e == "deb")
                    && fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
            })
            .collect();
        if found.len() != 1 {
            return None;
        }
        let downloaded = &found[0];
        let fname = downloaded.file_name()?;
        let staged_out = dir.join(format!(".got-{}", fname.to_string_lossy()));
        fs::rename(downloaded, &staged_out).ok()?;
        if is_root {
            let _ = std::os::unix::fs::chown(&staged_out, Some(0), Some(0));
            let _ = fs::set_permissions(&staged_out, fs::Permissions::from_mode(0o644));
        }
        Some(staged_out)
    }

    /// Keep the old version of everything the plan replaces or removes, so it can be undone.
    pub fn prepare_set(
        &self,
        plan: &Plan,
        inst: &BTreeMap<String, Installed>,
        c: &Change,
        uid: u32,
        note: &str,
        progress: &dyn Fn(f64, &str),
    ) -> Result<Option<Value>> {
        if plan.empty() {
            return Ok(None);
        }
        let fail = |e: std::io::Error| HelperError::failed(format!("the old versions could not be kept: {e}"));
        store::ensure_dir(&self.store(), 0o755).map_err(fail)?;
        let stamp = store::local_stamp(store::unix_now());
        let id = (1..1000)
            .map(|n| if n == 1 { stamp.clone() } else { format!("{stamp}-{n}") })
            .find(|i| fs::create_dir(self.store().join(i)).is_ok())
            .ok_or_else(|| HelperError::failed("no update set could be made"))?;
        let dir = self.store().join(&id);
        let mut changes: Vec<Value> = Vec::new();
        let groups = [(&plan.upgrade, "upgrade"), (&plan.downgrade, "downgrade"), (&plan.install, "install"), (&plan.remove, "remove")];
        for (list, action) in groups {
            for i in list {
                let now = inst.get(&i.name);
                let own = i.name.split_once(':').map(|x| x.1).unwrap_or(&i.arch);
                let arch = if own.is_empty() { now.map(|n| n.arch.as_str()).unwrap_or("") } else { own };
                let from = match action {
                    "install" => None,
                    _ => i.from.clone().or_else(|| now.map(|n| n.version.clone())),
                };
                let to = (action != "remove").then_some(&i.version);
                changes.push(json!({
                    "name": i.name, "base": base(&i.name), "arch": arch, "from": from, "to": to, "action": action,
                    "deb": null,
                }));
            }
        }
        let text = |v: &Value| v.as_str().unwrap_or("").to_string();
        let found: Vec<Option<PathBuf>> = changes
            .iter()
            .map(|c| c["from"].as_str().and_then(|v| self.cached(&text(&c["base"]), v, &text(&c["arch"]))))
            .collect();
        let open = || changes.iter().zip(&found).filter(|(c, f)| f.is_none() && c["from"].is_string());
        let names: BTreeSet<String> = open().flat_map(|(c, _)| [text(&c["name"]), text(&c["base"])]).collect();
        let offered = if names.is_empty() { None } else { self.offered(&names) };
        let (total, mut missing) = (changes.len(), Vec::new());
        for (n, (c, cached)) in changes.iter_mut().zip(found).enumerate() {
            let Some(from) = c["from"].as_str().map(str::to_string).filter(|v| check_version(v)) else { continue };
            let (name, plain, arch) = (text(&c["name"]), text(&c["base"]), text(&c["arch"]));
            progress(100.0 * n as f64 / total as f64, &format!("Keeping {name} {from} for Undo"));
            let file = format!("{plain}_{}_{}.deb", from.replace(':', "%3a"), if arch.is_empty() { "all" } else { &arch });
            let dest = dir.join(&file);
            let there = match cached {
                Some(src) => fs::hard_link(&src, &dest).or_else(|_| fs::copy(&src, &dest).map(drop)).is_ok(),
                // No use in asking a server for a version it does not have any more.
                None if offered.as_ref().is_some_and(|o| ![&name, &plain].iter().any(|n| o.contains(&((*n).clone(), from.clone())))) => false,
                None => self.download(&name, &from, &dir).is_some_and(|got| fs::rename(got, &dest).is_ok()),
            };
            let sha = fs::File::open(&dest).ok().filter(|_| there).and_then(|f| crate::hash::sha256_read(f).ok());
            match sha {
                Some(sha) if self.is_deb(&dest, &plain, &from, &arch) => {
                    c["deb"] = json!(file);
                    c["sha256"] = json!(sha);
                }
                _ => {
                    let _ = fs::remove_file(&dest);
                    missing.push(name);
                }
            }
        }
        let set = json!({
            "id": id, "time": store::unix_now_f64(), "uid": uid, "source": "manual", "op": c.op,
            "packages": c.packages, "changes": changes, "missing": missing, "state": "prepared", "rc": null,
            "hooks_pending": false, "reason": note,
        });
        if let Err(e) = self.write_set(&set) {
            self.delete_set(&id);
            return Err(e);
        }
        Ok(Some(set))
    }

    /// What puts a set back: the kept package files (each one checked) and the packages to remove.
    pub fn undo_parts(&self, set: &Value, inst: &BTreeMap<String, Installed>) -> Result<(Vec<String>, Vec<String>)> {
        let no = |why: String| HelperError::invalid(format!("this update cannot be undone: {why}"));
        let failed = match set["state"].as_str() {
            Some("installed") => false,
            Some("failed") => true,
            Some("undone") => return Err(no("already undone".into())),
            _ => return Err(no("the update did not run".into())),
        };
        if let Some(m) = set["missing"].as_array().and_then(|m| m.first()) {
            return Err(no(format!("no copy of the old version of {}", m.as_str().unwrap_or("?"))));
        }
        let dir = self.set_dir(set["id"].as_str().unwrap_or(""))?;
        let (mut debs, mut drop) = (Vec::new(), Vec::new());
        for c in set["changes"].as_array().ok_or_else(|| no("its record is damaged".into()))? {
            let name = c["name"].as_str().unwrap_or("");
            check_name(name)?;
            let now = inst.get(name).map(|i| i.version.as_str());
            let (from, to) = (c["from"].as_str(), c["to"].as_str());
            if now != to && !(failed && now == from) {
                return Err(no(format!("{name} changed since ({} now)", now.unwrap_or("not installed"))));
            }
            if c["action"] == "install" {
                if now.is_some() {
                    drop.push(name.to_string());
                }
            } else if now != from {
                let file = c["deb"].as_str().filter(|f| cache_name(f).is_some()).ok_or_else(|| no(format!("no copy of {name}")))?;
                let path = dir.join(file);
                let sha = fs::symlink_metadata(&path)
                    .ok()
                    .filter(|m| m.is_file())
                    .and_then(|_| crate::hash::sha256_read(fs::File::open(&path).ok()?).ok());
                if sha.as_deref() != c["sha256"].as_str() || sha.is_none() {
                    return Err(HelperError::failed(format!("the kept copy {file} does not match its checksum")));
                }
                debs.push(path.to_str().unwrap_or("").to_string());
            }
        }
        check_critical(drop.iter().map(String::as_str))?;
        Ok((debs, drop))
    }

    // --- what "remove old" may delete (kernels: `crate::kernels`)

    /// Cached package files that are not the installed version (those are needed for the next undo).
    pub fn old_cache(&self, inst: &BTreeMap<String, Installed>) -> BTreeMap<String, u64> {
        safety::list(&self.cfg.path(CACHE))
            .iter()
            .filter_map(|p| {
                let m = fs::symlink_metadata(p).ok().filter(|m| m.is_file())?;
                let file = p.file_name()?.to_str()?;
                let (name, version) = cache_name(file)?;
                (inst.get(&name).map(|i| &i.version) != Some(&version)).then(|| (file.to_string(), m.len()))
            })
            .collect()
    }

    pub fn delete_cached(&self, file: &str) -> bool {
        Dir::open_below(&self.cfg.root, CACHE).and_then(|d| d.unlink(OsStr::new(file))).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Kind;

    const T: &str = "0123456789abcdef";

    fn check(v: Value) -> Result<Request> {
        let mut v = v;
        v["token"] = json!(T);
        check_request(&v.to_string())
    }

    #[test]
    fn requests_are_checked_completely() {
        for v in [
            json!({"op": "install", "packages": ["hello", "libc6:i386", "g++"], "debconf": true, "note": "why"}),
            json!({"op": "refresh"}),
            json!({"op": "deb", "deb": "/home/u/a b.deb", "sha256": "a".repeat(64)}),
            json!({"op": "change", "packages": ["a1"], "remove": ["b1"], "accept": {"remove": ["b1"]}}),
            json!({"op": "install", "packages": ["f1"], "expect": {"folder": "/usr/share/fonts", "min": 3}}),
            json!({"op": "install", "packages": ["f1"], "components": ["universe"], "restore": {"type": "Driver", "skip": true}}),
        ] {
            assert!(check(v.clone()).is_ok(), "{v}");
        }
        for v in [
            json!({"op": "dist-upgrade"}), json!({"op": "install"}), json!({"op": "refresh", "packages": ["a1"]}),
            json!({"op": "install", "packages": ["--purge"]}), json!({"op": "install", "packages": ["bash-"]}),
            json!({"op": "install", "packages": ["a1", "a1"]}), json!({"op": "install", "packages": "a1"}),
            json!({"op": "install", "packages": ["/tmp/x.deb"]}), json!({"op": "install", "packages": ["a1=1.0"]}),
            json!({"op": "install", "packages": ["a1"], "surprise": 1}),
            json!({"op": "remove", "packages": ["sudo"]}), json!({"op": "purge", "packages": ["apt:amd64"]}),
            json!({"op": "install", "packages": ["a1"], "accept": {"remove": ["systemd"]}}),
            json!({"op": "install", "packages": ["a1"], "accept": {"other": []}}),
            json!({"op": "change", "packages": ["a1"], "remove": ["a1:i386"]}),
            json!({"op": "install", "packages": ["a1"], "remove": ["b1"]}),
            json!({"op": "deb", "deb": "/home/u/a.deb"}), json!({"op": "deb", "deb": "a.deb", "sha256": "a".repeat(64)}),
            json!({"op": "deb", "deb": "/home/../a.deb", "sha256": "a".repeat(64)}),
            json!({"op": "deb", "deb": "/home//a.deb", "sha256": "a".repeat(64)}),
            json!({"op": "deb", "deb": "/a\n.deb", "sha256": "a".repeat(64)}),
            json!({"op": "deb", "deb": "/a.deb", "sha256": "A".repeat(64)}),
            json!({"op": "install", "packages": ["a1"], "deb": "/a.deb"}),
            json!({"op": "install", "packages": ["a1"], "expect": {"folder": "/usr/share/../x"}}),
            json!({"op": "install", "packages": ["a1"], "expect": {"folder": "/etc"}}),
            json!({"op": "install", "packages": ["a1"], "components": ["main"]}),
            json!({"op": "install", "packages": ["a1"], "restore": {"type": "Other"}}),
            json!({"op": "install", "packages": ["a1"], "note": "a\nb"}),
        ] {
            assert_eq!(check(v.clone()).unwrap_err().kind, Kind::Invalid, "{v}");
        }
        for no in ["", "[]", "{", r#"{"op":"refresh"}"#, r#"{"op":"refresh","token":"../../x/y/z/a/b/c"}"#] {
            assert!(check_request(no).is_err(), "{no}");
        }
        assert!(check_clean(&json!({"token": T, "cache": ["a1_1%3a2_all.deb"]}).to_string()).is_ok());
        for v in [json!({"cache": ["../a_1_all.deb"]}), json!({"kernels": ["bash"]}), json!({"sets": [".."]}), json!({})] {
            let mut v = v;
            v["token"] = json!(T);
            assert!(check_clean(&v.to_string()).is_err(), "{v}");
        }
    }

    #[test]
    fn simulation_and_real_run_differ_only_in_the_switches() {
        let c = Change::new("install", vec!["a1".into()], Accept::default());
        assert_eq!(command(&c, true, None).unwrap(), ["-s", "install", "a1"]);
        let real = command(&c, false, Some(7)).unwrap();
        assert!(real.contains(&"--no-remove".to_string()) && real.contains(&"APT::Status-Fd=7".to_string()));
        assert!(real.ends_with(&["install".into(), "a1".into()]));
        for op in OPS {
            let mut c = Change::new(op, vec![], Accept { remove: vec!["x1".into()], downgrade: vec!["y1".into()] });
            if *op == "deb" {
                assert!(command(&c, false, None).is_err());
                c.files = vec!["/s/a.deb".into()];
            }
            let a = command(&c, false, None).unwrap().join(" ");
            for never in ["dist-upgrade", "held", "essential", "unauthenticated", "force-yes", "insecure"] {
                assert!(!a.contains(never), "{a}");
            }
        }
        assert!(command(&Change { files: vec!["a.deb".into()], ..c }, false, None).is_err());
    }

    const SIM: &str = "\
The following packages will be REMOVED:
  old1
The following packages will be DOWNGRADED:
  down1
The following packages have been kept back:
  kept1 kept2
Inst new1 (1.0 Main:1/x [amd64])
Inst up1 [1.0] (2.0 Main:1/x-security, Main:1/x-updates [amd64]) []
Inst down1 [3.0] (2.0 Main:1/x [all])
Inst same1 [1.0] (1.0 Main:1/x [amd64])
Remv old1 [0.9]
Conf new1 (1.0 Main:1/x [amd64])
W: careful
";

    #[test]
    fn plans_are_read_and_compared_with_what_was_accepted() {
        let p = Plan::parse(SIM, Some(0));
        assert!(p.ok);
        assert_eq!((p.install.len(), p.upgrade.len(), p.downgrade.len(), p.reinstall.len(), p.remove.len()), (1, 1, 1, 1, 1));
        assert_eq!((p.upgrade[0].from.as_deref(), p.list("kept_back").len()), (Some("1.0"), 2));
        let mut c = Change::new("install", vec!["new1".into()], Accept::default());
        let e = p.check(&c).unwrap_err();
        assert_eq!(e.kind, Kind::PlanChanged);
        let v: Value = serde_json::from_str(&e.message).unwrap();
        assert_eq!(v["unaccepted"], json!({"remove": ["old1"], "downgrade": ["down1"]}));
        assert_eq!((&v["plan"]["upgrade"][0]["security"], &v["plan"]["remove"][0]["version"]), (&json!(true), &json!("0.9")));
        c.accept = Accept { remove: vec!["old1".into()], downgrade: vec!["down1".into()] };
        assert!(p.check(&c).is_ok());
        c.op = "autoremove".into();
        c.accept.remove.push("more1".into());
        assert_eq!(p.check(&c).unwrap_err().kind, Kind::PlanChanged);
        // A line about a change that is not understood is never skipped.
        for l in ["Inst new1 what", "Inst -x (1 a [all])", "Remv ;x", "E: broken"] {
            assert!(!Plan::parse(l, Some(0)).ok, "{l}");
        }
        assert!(!Plan::parse("", None).ok && !Plan::parse("x", Some(100)).ok);
        let held = Plan::parse("The following held packages will be changed:\n  h1\n", Some(0));
        assert_eq!(held.check(&c).unwrap_err().kind, Kind::Invalid);
        let crit = Plan::parse("Remv sudo [1]\n", Some(0));
        assert_eq!(crit.check(&c).unwrap_err().kind, Kind::Invalid);
        assert!(Plan::parse("E: Unable to locate package x1", Some(100)).missing_candidate());
    }

    #[test]
    fn only_harmless_refresh_failures_are_tolerated() {
        let t = |l: &[&str]| partial_refresh_ok(&l.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let host = facts("archive").next().unwrap();
        assert!(t(&["Err:1 https://example.org/x stable", "E: Failed to fetch https://example.org/x  Connection failed", "E: Some index files failed to download."]));
        assert!(!t(&[]) && !t(&["E: other"]));
        assert!(!t(&[&format!("Err:1 http://de.{host}/x stable")]) && !t(&[&format!("Err:1 http://{host}/x stable")]));
        for bad in ["Hash Sum mismatch", "NO_PUBKEY 1", "The certificate is NOT trusted", "The repository is not signed.", "W: GPG error: x"] {
            assert!(!t(&["Err:1 https://example.org/x stable", bad]), "{bad}");
        }
    }

    #[test]
    fn components_are_added_only_to_the_own_archive() {
        let host = facts("archive").next().unwrap();
        let text = format!("Types: deb\nURIs: http://{host}/d/\nSuites: x\nComponents: main\n\nTypes: deb\nURIs: https://example.org/\nComponents: main\n");
        let new = add_component(&text, "universe", true);
        assert_eq!(new, text.replacen("Components: main\n", "Components: main universe\n", 1));
        assert_eq!(add_component(&new, "universe", true), new);
        let l = format!("deb [arch=amd64] http://{host}/d x main # a\ndeb https://example.org/ x main\n# deb http://{host}/d x main\n");
        assert_eq!(add_component(&l, "universe", false), l.replacen("x main # a", "x main universe # a", 1));
        assert!(!own_host(&format!("http://{host}.example.org/")) && !own_host(&format!("http://x{host}/")));
    }

    #[test]
    fn patterns_are_simple() {
        assert!(glob_match(b"*.ttf", b"a.ttf") && glob_match(b"a?c", b"abc") && !glob_match(b"*.ttf", b"a.txt"));
        assert!(cache_name("a1_1%3a2-3_amd64.deb").is_some_and(|x| x.1 == "1:2-3"));
        for no in ["a1.deb", "../a_1_all.deb", "a1_1_all.deb/x", "a1_1_all_x.deb", "A1_1_all.deb"] {
            assert!(cache_name(no).is_none(), "{no}");
        }
    }

    #[test]
    fn critical_and_structured_versions_are_enforced() {
        for pkg in [
            "nfua-shell-rs", "nfua-shell", "nfua-shell-bin", "nfua-dm", "nfua-wm", "nfua-sessiond",
            "nfua-helperd", "nfua-greeter", "nfua-sched", "nfua-lockscreen", "nfua-desktop",
            "nfua-release", "nfua-keyring", "btrfs-progs", "cryptsetup",
            "cryptsetup-initramfs", "initramfs-tools", "shim-signed", "grub-efi-amd64-signed",
            "grub-efi-amd64-bin", "grub-pc", "grub-pc-bin", "grub2-common",
        ] {
            assert_eq!(check(json!({"op": "remove", "packages": [pkg]})).unwrap_err().kind, Kind::Invalid, "{pkg}");
            assert_eq!(
                check(json!({"op": "install", "packages": ["curl"], "accept": {"remove": [pkg]}})).unwrap_err().kind,
                Kind::Invalid,
                "{pkg}"
            );
        }
        let ok_req = check(json!({
            "op": "install",
            "packages": ["curl:amd64", "old-helper:amd64"],
            "versions": {"curl:amd64": "8.10.0-1", "old-helper:amd64": "1.2-1"},
            "accept": {"downgrade": ["curl"]}
        }))
        .unwrap();
        let argv = command(&ok_req.change, true, None).unwrap();
        assert!(argv.contains(&"curl:amd64=8.10.0-1".to_string()), "{argv:?}");
        assert!(argv.contains(&"old-helper:amd64=1.2-1".to_string()), "{argv:?}");
        for bad in [
            json!({"op": "install", "packages": ["curl"], "versions": {"other": "1.0"}}),
            json!({"op": "install", "packages": ["curl"], "versions": {"curl": "-bad"}}),
            json!({"op": "install", "packages": ["curl"], "versions": {"curl": "1.0;id"}}),
            json!({"op": "remove", "packages": ["curl"], "versions": {"curl": "1.0"}}),
        ] {
            assert_eq!(check(bad.clone()).unwrap_err().kind, Kind::Invalid, "{bad}");
        }
    }

    #[test]
    fn plan_check_preserves_package_architecture() {
        let p = Plan::parse("Remv libfoo [1.0]\n", Some(0));
        let c_i386 = Change::new(
            "install",
            vec!["bar".into()],
            Accept { remove: vec!["libfoo:i386".into()], downgrade: vec![] },
        );
        assert_eq!(p.check(&c_i386).unwrap_err().kind, Kind::PlanChanged);
        let p_i386 = Plan::parse("Remv libfoo:i386 [1.0]\n", Some(0));
        let c_native = Change::new(
            "install",
            vec!["bar".into()],
            Accept { remove: vec!["libfoo".into()], downgrade: vec![] },
        );
        assert_eq!(p_i386.check(&c_native).unwrap_err().kind, Kind::PlanChanged);
        assert!(p_i386.check(&c_i386).is_ok());
    }
}
