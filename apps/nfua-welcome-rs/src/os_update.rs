//! Step 3 "Apps & Updates": the live NFUA OS update card.
//!
//! The check is read-only and needs no password: installed versions from `dpkg-query`, the
//! newest ones from the NFUA OS APT index (`curl`, 6 s limit), compared with
//! `dpkg --compare-versions` (pure-Rust Debian ordering when dpkg is missing).
//! The update itself runs on Finish through the App Installer's signed APT helper
//! (`io.github.nfuaos.Install1.Run` on the system bus, polkit asks for the password):
//! `refresh` (apt-get update), then `update` (apt-get install --only-upgrade ...).

use crate::safety::{self, Refused};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

/// The packages that make up an NFUA OS build.
pub const OS_PACKAGES: &[&str] = &["nfua-shell-rs", "nfua-release", "linux-gamecapture"];
pub const INDEX_URL: &str = "https://dl.nfuaos.org/apt-rust/dists/resolute/main/binary-amd64/Packages";
pub const FETCH_TIMEOUT_SECS: u64 = 6;

const HELPER_BUS: &str = "io.github.nfuaos.Install1";
const HELPER_PATH: &str = "/io/github/nfuaos/Install1";
const HELPER_FILES: &[&str] = &[
    "/usr/libexec/nfua/nfua-install/nfua-install-helper",
    "/usr/local/libexec/nfua-install/nfua-install-helper",
    "/usr/share/dbus-1/system-services/io.github.nfuaos.Install1.service",
];

// ------------------------------------------------------------------------ Debian versions

fn order(c: Option<char>) -> i32 {
    match c {
        None => 0,
        Some('~') => -1,
        Some(c) if c.is_ascii_digit() => 0,
        Some(c) if c.is_ascii_alphabetic() => c as i32,
        Some(c) => c as i32 + 256,
    }
}

/// dpkg's `verrevcmp` for one part (upstream or revision).
fn cmp_part(a: &str, b: &str) -> Ordering {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() || j < b.len() {
        // Non-digit run, character by character.
        while (i < a.len() && !a[i].is_ascii_digit()) || (j < b.len() && !b[j].is_ascii_digit()) {
            let ac = order(a.get(i).copied().filter(|c| !c.is_ascii_digit()));
            let bc = order(b.get(j).copied().filter(|c| !c.is_ascii_digit()));
            if ac != bc {
                return ac.cmp(&bc);
            }
            if i < a.len() && !a[i].is_ascii_digit() {
                i += 1;
            }
            if j < b.len() && !b[j].is_ascii_digit() {
                j += 1;
            }
        }
        // Digit run, as numbers (leading zeros do not count).
        while i < a.len() && a[i] == '0' {
            i += 1;
        }
        while j < b.len() && b[j] == '0' {
            j += 1;
        }
        let si = i;
        while i < a.len() && a[i].is_ascii_digit() {
            i += 1;
        }
        let sj = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        let (na, nb) = (&a[si..i], &b[sj..j]);
        match na.len().cmp(&nb.len()).then_with(|| na.cmp(nb)) {
            Ordering::Equal => {}
            o => return o,
        }
    }
    Ordering::Equal
}

fn split_version(v: &str) -> (u64, &str, &str) {
    let v = v.trim();
    let (epoch, rest) = match v.split_once(':') {
        Some((e, r)) if e.chars().all(|c| c.is_ascii_digit()) && !e.is_empty() => (e.parse().unwrap_or(0), r),
        _ => (0, v),
    };
    match rest.rsplit_once('-') {
        Some((up, rev)) => (epoch, up, rev),
        None => (epoch, rest, ""),
    }
}

/// Debian version ordering (`epoch:upstream-revision`, `~` sorts before everything).
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let (ea, ua, ra) = split_version(a);
    let (eb, ub, rb) = split_version(b);
    ea.cmp(&eb).then_with(|| cmp_part(ua, ub)).then_with(|| cmp_part(ra, rb))
}

/// `remote > local`, asked of `dpkg --compare-versions` (read-only) when it is there.
pub fn version_gt(remote: &str, local: &str) -> bool {
    if safety::which("dpkg").is_some() {
        if let Ok(r) = safety::run(&["dpkg", "--compare-versions", remote, "gt", local], 5, true) {
            match r.code {
                0 => return true,
                1 => return false,
                _ => {}
            }
        }
    }
    compare_versions(remote, local) == Ordering::Greater
}

// ---------------------------------------------------------------------------- parsers

/// `dpkg-query -W -f='${db:Status-Abbrev}\t${Package}\t${Version}\n' ...` -> package -> version.
/// Only fully installed, not held packages (`ii`) count: a removed package keeps its version in
/// dpkg (`rc`), and APT never upgrades a held one (`hi`), so both would be ghost updates.
/// The two-column form (`${Package}\t${Version}`) is still accepted; empty versions (not
/// installed) are left out.
pub fn parse_dpkg_query(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let cols: Vec<&str> = l.split('\t').map(str::trim).collect();
            let (p, v) = match cols.as_slice() {
                [st, p, v] => {
                    if !st.starts_with("ii") {
                        return None;
                    }
                    (*p, *v)
                }
                [p, v] => (*p, *v),
                _ => return None,
            };
            (!p.is_empty() && !v.is_empty()).then(|| (p.to_string(), v.to_string()))
        })
        .collect()
}

/// One stanza of an APT `Packages` index.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Stanza {
    pub package: String,
    pub version: String,
    pub architecture: String,
    /// Download size in bytes.
    pub size: u64,
}

/// Parse an APT `Packages` index (RFC 822 stanzas split by blank lines; continuation lines
/// start with a space). Stanzas without `Package` or `Version` are dropped.
pub fn parse_packages_index(text: &str) -> Vec<Stanza> {
    let mut out = Vec::new();
    let mut cur = Stanza::default();
    let flush = |cur: &mut Stanza, out: &mut Vec<Stanza>| {
        let s = std::mem::take(cur);
        if !s.package.is_empty() && !s.version.is_empty() {
            out.push(s);
        }
    };
    for line in text.lines() {
        if line.trim().is_empty() {
            flush(&mut cur, &mut out);
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        let v = v.trim();
        match k.trim() {
            "Package" => cur.package = v.to_string(),
            "Version" => cur.version = v.to_string(),
            "Architecture" => cur.architecture = v.to_string(),
            "Size" => cur.size = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    flush(&mut cur, &mut out);
    out
}

/// The newest stanza of `package` for this machine (`amd64` or `all`).
pub fn latest_for<'a>(stanzas: &'a [Stanza], package: &str) -> Option<&'a Stanza> {
    stanzas
        .iter()
        .filter(|s| s.package == package && matches!(s.architecture.as_str(), "" | "all" | "amd64"))
        .max_by(|a, b| compare_versions(&a.version, &b.version))
}

/// `38_500_000 -> "38.5 MB"`, `850_000 -> "850 kB"`.
pub fn format_size(bytes: u64) -> String {
    if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{} kB", bytes / 1_000)
    } else {
        format!("{bytes} B")
    }
}

// ------------------------------------------------------------------------------- check

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateItem {
    pub package: String,
    pub installed: String,
    pub latest: String,
    pub size: u64,
}

/// Result of the background check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdateCheck {
    Checking,
    Available { items: Vec<UpdateItem>, size: u64 },
    UpToDate { installed: BTreeMap<String, String> },
    /// The index could not be fetched (no network, server down, timeout).
    Offline { why: String },
    /// This system was not installed from the NFUA OS packages (developer build).
    NotInstalled,
}

#[cfg(test)]
impl UpdateCheck {
    /// Short line for the card / status.
    pub fn headline(&self) -> String {
        match self {
            UpdateCheck::Checking => "Checking for the newest NFUA OS build...".into(),
            UpdateCheck::Available { size, .. } => format!("NFUA OS update available ({})", format_size(*size)),
            UpdateCheck::UpToDate { .. } => "NFUA OS is up to date".into(),
            UpdateCheck::Offline { .. } => "Offline \u{2014} you can update anytime in Settings > Updates".into(),
            UpdateCheck::NotInstalled => "Not installed via APT package \u{2014} nothing to update here".into(),
        }
    }
}

/// Compare installed against the index (pure; `gt` decides "newer").
pub fn compare_with<F: Fn(&str, &str) -> bool>(
    installed: &BTreeMap<String, String>,
    stanzas: &[Stanza],
    gt: F,
) -> UpdateCheck {
    if !installed.contains_key(OS_PACKAGES[0]) {
        return UpdateCheck::NotInstalled;
    }
    let mut items = Vec::new();
    for pkg in OS_PACKAGES {
        let (Some(local), Some(remote)) = (installed.get(*pkg), latest_for(stanzas, pkg)) else {
            continue;
        };
        if gt(&remote.version, local) {
            items.push(UpdateItem {
                package: pkg.to_string(),
                installed: local.clone(),
                latest: remote.version.clone(),
                size: remote.size,
            });
        }
    }
    if items.is_empty() {
        UpdateCheck::UpToDate { installed: installed.clone() }
    } else {
        let size = items.iter().map(|i| i.size).sum();
        UpdateCheck::Available { items, size }
    }
}

fn installed_versions() -> BTreeMap<String, String> {
    let mut argv = vec!["dpkg-query", "-W", "-f=${db:Status-Abbrev}\t${Package}\t${Version}\n"];
    argv.extend_from_slice(OS_PACKAGES);
    match safety::run(&argv, 5, true) {
        // Exit 1 = some of them are not installed; the others are still listed.
        Ok(r) if r.code == 0 || r.code == 1 => parse_dpkg_query(&r.stdout),
        _ => BTreeMap::new(),
    }
}

/// `curl URL.gz | gzip -dc` without a temp file (both programs checked like `safety::run`).
fn fetch_gz(url: &str) -> Result<String, String> {
    let curl = safety::which("curl").ok_or("curl is not installed")?;
    let gzip = safety::which("gzip").ok_or("gzip is not installed")?;
    safety::check_program(&curl).map_err(|e| e.0)?;
    safety::check_program(&gzip).map_err(|e| e.0)?;
    let mut c = Command::new(curl)
        .args(["-fsSL", "--max-time", &FETCH_TIMEOUT_SECS.to_string(), url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let pipe = c.stdout.take().ok_or("no pipe")?;
    let mut g = Command::new(gzip)
        .args(["-dc"])
        .stdin(Stdio::from(pipe))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut out = String::new();
    if let Some(mut so) = g.stdout.take() {
        let _ = so.read_to_string(&mut out);
    }
    let cs = c.wait().map_err(|e| e.to_string())?;
    let _ = g.wait();
    if !cs.success() || out.trim().is_empty() {
        return Err("could not download the package index".into());
    }
    Ok(out)
}

fn fetch_index() -> Result<String, String> {
    let t = FETCH_TIMEOUT_SECS.to_string();
    match safety::run(&["curl", "-fsSL", "--max-time", &t, INDEX_URL], FETCH_TIMEOUT_SECS + 2, true) {
        Ok(r) if r.code == 0 && !r.stdout.trim().is_empty() => Ok(r.stdout),
        Ok(r) if r.code == 127 => Err("curl is not installed".into()),
        Ok(_) | Err(_) => fetch_gz(&format!("{INDEX_URL}.gz")),
    }
}

/// The whole read-only check (runs on a background thread; at most ~14 s offline).
pub fn check() -> UpdateCheck {
    let installed = installed_versions();
    if !installed.contains_key(OS_PACKAGES[0]) {
        return UpdateCheck::NotInstalled;
    }
    match fetch_index() {
        Ok(text) => compare_with(&installed, &parse_packages_index(&text), version_gt),
        Err(why) => UpdateCheck::Offline { why },
    }
}

// ------------------------------------------------------------------------ choice & apply

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OsUpdateChoice {
    /// Packages to upgrade (a subset of [`OS_PACKAGES`]; empty = all of them).
    #[serde(default)]
    pub packages: Vec<String>,
}

pub fn normal(c: &OsUpdateChoice) -> Result<OsUpdateChoice, String> {
    let mut pkgs: Vec<String> = Vec::new();
    for p in &c.packages {
        for p in p.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            if !OS_PACKAGES.contains(&p) {
                return Err(format!("not an NFUA OS package: {p} (only {})", OS_PACKAGES.join(", ")));
            }
            if !pkgs.iter().any(|x| x == p) {
                pkgs.push(p.to_string());
            }
        }
    }
    if pkgs.is_empty() {
        pkgs = OS_PACKAGES.iter().map(|s| s.to_string()).collect();
    }
    Ok(OsUpdateChoice { packages: pkgs })
}

fn helper_installed() -> bool {
    HELPER_FILES.iter().any(|p| Path::new(p).exists())
}

/// The helper job requests Finish sends, in order.
pub fn helper_requests(c: &OsUpdateChoice, token: &str) -> Vec<Value> {
    let accept = json!({ "remove": [], "downgrade": [] });
    vec![
        json!({ "op": "refresh", "packages": [], "accept": accept, "token": format!("{token}-r") }),
        json!({ "op": "update", "packages": c.packages, "accept": accept, "token": format!("{token}-u") }),
    ]
}

pub fn gdbus_argv(request: &Value) -> Vec<String> {
    [
        "gdbus", "call", "--system", "--timeout", "3600", "--dest", HELPER_BUS, "--object-path", HELPER_PATH,
        "--method",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([format!("{HELPER_BUS}.Run"), request.to_string()])
    .collect()
}

pub fn plan(c: &OsUpdateChoice) -> Value {
    json!({
        "packages": c.packages,
        "helper": helper_installed(),
        "steps": [
            "refresh the package lists (apt-get update)",
            format!("upgrade {} (apt-get install --only-upgrade)", c.packages.join(", ")),
            "tell the session to read its settings again (nfua-sessiond --reload)",
        ],
        "red": ["NFUA OS update: asks for the administrator password (signed NFUA OS packages through App Installer)."],
    })
}

/// Parse one GVariant `(s,)` tuple printed by `gdbus call` strictly into a JSON object.
pub fn parse_gdbus_reply(out: &str) -> Option<Value> {
    let trimmed = out.trim();
    let inner = trimmed
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))?
        .trim()
        .trim_end_matches(',')
        .trim();
    let b = inner.as_bytes();
    if b.len() < 2 || (b[0] != b'\'' && b[0] != b'"') {
        return None;
    }
    let quote = b[0];
    let mut i = 1usize;
    let mut decoded = String::new();
    let mut closed = false;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 1;
            match b[i] {
                b'n' => decoded.push('\n'),
                b't' => decoded.push('\t'),
                b'r' => decoded.push('\r'),
                other => decoded.push(other as char),
            }
            i += 1;
        } else if b[i] == quote {
            i += 1;
            closed = true;
            break;
        } else {
            let ch = inner[i..].chars().next()?;
            decoded.push(ch);
            i += ch.len_utf8();
        }
    }
    if !closed || !inner[i..].trim().is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(&decoded) {
        Ok(Value::Object(m)) => Some(Value::Object(m)),
        _ => None,
    }
}

fn friendly_error(raw: &str) -> String {
    let low = raw.to_ascii_lowercase();
    if low.contains("dismissed") || low.contains("cancel") {
        "The password prompt was closed. NFUA OS was not updated.".into()
    } else if low.contains("notauthorized") || low.contains("not authorized") {
        "No permission was given. NFUA OS was not updated.".into()
    } else if low.contains("busy") {
        "Another package job is running. Update later in Settings > Updates.".into()
    } else if raw.trim().is_empty() {
        "The update helper reported an unexpected error.".into()
    } else {
        raw.trim().lines().last().unwrap_or(raw).to_string()
    }
}

fn token() -> String {
    let mut buf = [0u8; 12];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Upgrade the NFUA OS packages through the App Installer helper (polkit password).
/// Refused from an automation session; never runs from a unit test.
pub fn apply<F: FnMut(&str)>(c: &OsUpdateChoice, mut note: F) -> Result<Value, Refused> {
    safety::require()?;
    if !helper_installed() && !safety::in_harness() {
        return Ok(json!({
            "ok": false,
            "error": "App Installer's system helper is not installed; update in Settings > Updates.",
        }));
    }
    let reqs = helper_requests(c, &token());
    let notes = [
        "NFUA OS update: refreshing package lists (waiting for the administrator password)...",
        "NFUA OS update: downloading and installing the newest build...",
    ];
    for (req, msg) in reqs.iter().zip(notes) {
        note(msg);
        let argv = gdbus_argv(req);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let r = safety::run(&argv, 3600, false)?;
        if r.code != 0 {
            return Ok(json!({ "ok": false, "error": friendly_error(&r.stderr), "op": req["op"] }));
        }
        let Some(v) = parse_gdbus_reply(&r.stdout) else {
            return Ok(json!({
                "ok": false,
                "error": friendly_error("The system update helper returned an unreadable reply."),
                "op": req["op"],
            }));
        };
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            let e = v.get("error").or_else(|| v.get("message")).and_then(Value::as_str).unwrap_or("");
            return Ok(json!({ "ok": false, "error": friendly_error(e), "op": req["op"] }));
        }
    }
    note("NFUA OS update: reloading the session settings...");
    let reloaded = matches!(safety::run(&["nfua-sessiond", "--reload"], 10, false), Ok(r) if r.code == 0);
    Ok(json!({
        "ok": true,
        "packages": c.packages,
        "session_reloaded": reloaded,
        "note": "Updated. Programs that were running pick up the new build the next time they start (sign out and in to be sure).",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = "\
Package: nfua-shell-rs
Version: 3.5.0-1
Architecture: amd64
Size: 38000000
Description: NFUA OS shell
 continuation line: Version: 99.0

Package: nfua-shell-rs
Version: 3.4.9-1
Architecture: amd64
Size: 37000000

Package: nfua-release
Version: 35.0~beta2
Architecture: all
Size: 500000

Package: linux-gamecapture
Version: 1.2.0
Architecture: arm64
Size: 1

Package: linux-gamecapture
Version: 1.1.0
Architecture: amd64
Size: 4000

Version: 1.0
Size: 3
";

    #[test]
    fn packages_index_stanzas() {
        let st = parse_packages_index(INDEX);
        assert_eq!(st.len(), 5, "the stanza without Package is dropped");
        assert_eq!(st[0], Stanza { package: "nfua-shell-rs".into(), version: "3.5.0-1".into(), architecture: "amd64".into(), size: 38_000_000 });
        assert_eq!(latest_for(&st, "nfua-shell-rs").unwrap().version, "3.5.0-1");
        assert_eq!(latest_for(&st, "linux-gamecapture").unwrap().version, "1.1.0", "other arches are ignored");
        assert!(latest_for(&st, "missing").is_none());
        assert!(parse_packages_index("").is_empty());
        // CRLF-free trailing stanza without a final blank line is kept
        assert_eq!(parse_packages_index("Package: a\nVersion: 1").len(), 1);
    }

    #[test]
    fn debian_version_ordering() {
        use Ordering::*;
        let c = compare_versions;
        assert_eq!(c("1.0", "1.0"), Equal);
        assert_eq!(c("1.10", "1.9"), Greater);
        assert_eq!(c("1.0~rc1", "1.0"), Less, "~ sorts before the release");
        assert_eq!(c("1.0~beta2", "1.0~beta10"), Less);
        assert_eq!(c("1:0.9", "2.0"), Greater, "epoch wins");
        assert_eq!(c("2.0-2", "2.0-10"), Less);
        assert_eq!(c("2.0-1", "2.0"), Greater);
        assert_eq!(c("1.0a", "1.0"), Greater);
        assert_eq!(c("1.0+b1", "1.0a"), Greater, "non-letters sort after letters");
        assert_eq!(c("001.02", "1.2"), Equal, "leading zeros do not count");
        assert_eq!(c("3.5.0-1", "3.4.9-1"), Greater);
    }

    #[test]
    fn installed_versions_and_comparison() {
        let q = "nfua-shell-rs\t3.4.9-1\nnfua-release\t35.0~beta1\nlinux-gamecapture\t\n";
        let inst = parse_dpkg_query(q);
        assert_eq!(inst.len(), 2, "no version = not installed");
        let st = parse_packages_index(INDEX);
        let gt = |a: &str, b: &str| compare_versions(a, b) == Ordering::Greater;
        match compare_with(&inst, &st, gt) {
            UpdateCheck::Available { items, size } => {
                assert_eq!(items.iter().map(|i| i.package.as_str()).collect::<Vec<_>>(), vec!["nfua-shell-rs", "nfua-release"]);
                assert_eq!(items[0].installed, "3.4.9-1");
                assert_eq!(items[0].latest, "3.5.0-1");
                assert_eq!(size, 38_500_000);
                assert_eq!(UpdateCheck::Available { items, size }.headline(), "NFUA OS update available (38.5 MB)");
            }
            other => panic!("{other:?}"),
        }
        let mut newest = inst.clone();
        newest.insert("nfua-shell-rs".into(), "3.5.0-1".into());
        newest.insert("nfua-release".into(), "35.0".into());
        assert!(matches!(compare_with(&newest, &st, gt), UpdateCheck::UpToDate { .. }));
        assert_eq!(compare_with(&BTreeMap::new(), &st, gt), UpdateCheck::NotInstalled, "dev build without the deb");
        assert_eq!(UpdateCheck::NotInstalled.headline(), "Not installed via APT package \u{2014} nothing to update here");
        assert!(UpdateCheck::Offline { why: "x".into() }.headline().contains("Settings > Updates"));
    }

    #[test]
    fn removed_or_held_packages_are_not_offered() {
        let q = "ii \tnfua-shell-rs\t3.4.9-1\nrc \tnfua-release\t35.0~beta1\nhi \tlinux-gamecapture\t1.0.0\nun \tother\t\n";
        let m = parse_dpkg_query(q);
        assert_eq!(m.len(), 1);
        assert_eq!(m["nfua-shell-rs"], "3.4.9-1");
        let st = parse_packages_index(
            "Package: nfua-release\nVersion: 36.0\nArchitecture: all\n\n\
             Package: linux-gamecapture\nVersion: 2.0.0\nArchitecture: amd64\n\n\
             Package: nfua-shell-rs\nVersion: 3.4.9-1\nArchitecture: amd64\n",
        );
        let gt = |a: &str, b: &str| compare_versions(a, b) == std::cmp::Ordering::Greater;
        assert!(matches!(compare_with(&m, &st, gt), UpdateCheck::UpToDate { .. }), "no ghost update");
        // `~` pre-releases are older than the release.
        assert!(!gt("26.04~beta3.6", "26.04"));
    }

    #[test]
    fn sizes_choice_and_helper_requests() {
        assert_eq!(format_size(38_500_000), "38.5 MB");
        assert_eq!(format_size(850_000), "850 kB");
        assert_eq!(format_size(12), "12 B");

        assert_eq!(normal(&OsUpdateChoice::default()).unwrap().packages, OS_PACKAGES);
        assert_eq!(
            normal(&OsUpdateChoice { packages: vec!["nfua-release,nfua-shell-rs".into(), "nfua-release".into()] }).unwrap().packages,
            vec!["nfua-release", "nfua-shell-rs"]
        );
        assert!(normal(&OsUpdateChoice { packages: vec!["bash".into()] }).is_err(), "only NFUA OS packages");

        let c = normal(&OsUpdateChoice::default()).unwrap();
        let reqs = helper_requests(&c, "t0");
        assert_eq!(reqs[0]["op"], "refresh");
        assert_eq!(reqs[1]["op"], "update", "apt-get install --only-upgrade");
        assert_eq!(reqs[1]["packages"], json!(OS_PACKAGES));
        let argv = gdbus_argv(&reqs[1]);
        assert_eq!(&argv[..3], ["gdbus", "call", "--system"]);
        assert!(argv.contains(&"io.github.nfuaos.Install1.Run".to_string()));
        assert!(argv.last().unwrap().starts_with('{'));

        let reply = parse_gdbus_reply("('{\"ok\": false, \"error\": \"busy\"}',)\n").unwrap();
        assert_eq!(reply["ok"], json!(false));
        assert!(parse_gdbus_reply("()").is_none());
        assert!(friendly_error("GDBus.Error:org.freedesktop.PolicyKit1.Error.Dismissed").contains("password prompt"));
    }
}
