//! `.deb` & `.AppImage` inspection, pure-Rust SHA-256, and `io.github.nfuaos.Install1`
//! D-Bus polkit helper bridge.
//!
//! Strictly refuses any privileged D-Bus write call inside automation sessions (agent-session env).

use std::collections::HashMap;
use std::env;
use std::fs::{self, DirBuilder, File};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

use crate::aptplan;
use crate::catalog::DebRouteSpec;

pub const BUS_NAME: &str = "io.github.nfuaos.Install1";
pub const OBJ_PATH: &str = "/io/github/nfuaos/Install1";
pub const IFACE: &str = "io.github.nfuaos.Install1";
pub const MAX_DEB_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Deb,
    AppImage,
    Unknown,
}

impl FileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deb => "deb",
            Self::AppImage => "appimage",
            Self::Unknown => "unknown",
        }
    }
}

/// Detect `.deb` vs `.AppImage` strictly by leading magic bytes (fallback by extension if unreadable).
pub fn kind_of(path: &Path) -> FileKind {
    if let Ok(mut f) = File::open(path) {
        let mut head = [0u8; 16];
        if let Ok(n) = f.read(&mut head) {
            if n >= 14 && &head[..14] == b"!<arch>\ndebian" {
                return FileKind::Deb;
            }
            if n >= 10 && &head[..4] == b"\x7fELF" && &head[8..10] == b"AI" {
                return FileKind::AppImage;
            }
            return FileKind::Unknown;
        }
    }
    let s = path.to_string_lossy().to_ascii_lowercase();
    if s.ends_with(".deb") {
        FileKind::Deb
    } else if s.ends_with(".appimage") {
        FileKind::AppImage
    } else {
        FileKind::Unknown
    }
}

/// Inspected `.deb` or `.AppImage` metadata.
#[derive(Debug, Clone, Default)]
pub struct FileInspection {
    pub path: String,
    pub kind: String,
    pub name: String,
    pub version: String,
    pub arch: String,
    pub maintainer: String,
    pub summary: String,
    pub description: String,
    pub size: u64,
    pub sha256: String,
    pub installed_version: Option<String>,
    pub problems: Vec<String>,
    pub fields: HashMap<String, String>,
}

impl FileInspection {
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "kind": if self.kind.is_empty() { Value::Null } else { json!(self.kind) },
            "name": if self.name.is_empty() { Value::Null } else { json!(self.name) },
            "version": if self.version.is_empty() { Value::Null } else { json!(self.version) },
            "architecture": self.arch,
            "maintainer": self.maintainer,
            "summary": self.summary,
            "description": self.description,
            "size": self.size,
            "sha256": if self.sha256.is_empty() { Value::Null } else { json!(self.sha256) },
            "installed": self.installed_version,
            "problems": self.problems,
            "fields": self.fields,
        })
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 (zero extra crate dependencies).
#[cfg(test)]
pub fn sha256_bytes(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.as_chunks::<64>().0 {
        sha256_compress(&mut h, chunk);
    }
    format!(
        "{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]
    )
}

fn sha256_compress(state: &mut [u32; 8], block: &[u8]) {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            block[i * 4],
            block[i * 4 + 1],
            block[i * 4 + 2],
            block[i * 4 + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Streaming pure-Rust SHA-256 of a file up to `MAX_DEB_BYTES`.
pub fn sha256_file(path: &Path) -> Result<(u64, String), String> {
    let mut f = File::open(path).map_err(|e| format!("cannot open file: {e}"))?;
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut total: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    let mut rem = Vec::with_capacity(128);
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("read error: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > MAX_DEB_BYTES {
            return Err("the file is too large to be a package".to_string());
        }
        rem.extend_from_slice(&buf[..n]);
        let full = (rem.len() / 64) * 64;
        for chunk in rem[..full].as_chunks::<64>().0 {
            sha256_compress(&mut h, chunk);
        }
        rem.drain(..full);
    }
    let bit_len = total.wrapping_mul(8);
    rem.push(0x80);
    while (rem.len() % 64) != 56 {
        rem.push(0);
    }
    rem.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in rem.as_chunks::<64>().0 {
        sha256_compress(&mut h, chunk);
    }
    Ok((
        total,
        format!(
            "{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
            h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]
        ),
    ))
}

/// Inspect a `.deb` or `.AppImage` file safely (never executes the file!).
pub fn inspect_file(path: &Path) -> FileInspection {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut info = FileInspection {
        path: abs.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let meta = match fs::metadata(&abs) {
        Ok(m) => m,
        Err(e) => {
            info.problems.push(format!("The file cannot be read: {e}."));
            return info;
        }
    };
    if !meta.is_file() {
        info.problems.push("This is not a regular file.".to_string());
        return info;
    }
    info.size = meta.len();
    let kind = kind_of(&abs);
    if kind == FileKind::Unknown {
        info.problems
            .push("This is neither a package file (.deb) nor an AppImage.".to_string());
        return info;
    }
    info.kind = kind.as_str().to_string();
    match sha256_file(&abs) {
        Ok((sz, hex)) => {
            info.size = sz;
            info.sha256 = hex;
        }
        Err(e) => {
            info.problems.push(e);
            return info;
        }
    }

    if kind == FileKind::Deb {
        let fields = read_deb_fields(&abs);
        let pkg = fields.get("Package").cloned().unwrap_or_default();
        let ver = fields.get("Version").cloned().unwrap_or_default();
        if pkg.is_empty() || ver.is_empty() {
            info.problems
                .push("This file is not a valid package (.deb).".to_string());
            return info;
        }
        if !aptplan::valid_package(&pkg) {
            info.problems
                .push("The package name inside the file is not valid.".to_string());
        }
        info.name = pkg;
        info.version = ver;
        info.arch = fields.get("Architecture").cloned().unwrap_or_default();
        info.maintainer = fields.get("Maintainer").cloned().unwrap_or_default();
        let desc = fields.get("Description").cloned().unwrap_or_default();
        let mut lines = desc.lines();
        info.summary = lines.next().unwrap_or("").trim().to_string();
        info.description = lines
            .map(|l| {
                let t = l.trim();
                if t == "." { "" } else { t }
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        info.fields = fields;
    } else {
        let ai = crate::appimage::inspect(&abs);
        if !ai.problems.is_empty() {
            info.problems.extend(ai.problems.clone());
        }
        info.name = if ai.name.is_empty() {
            abs.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "AppImage".to_string())
        } else {
            ai.name.clone()
        };
        info.version = ai.version.clone();
        info.summary = if ai.comment.is_empty() {
            "Single-file AppImage package (runs without a sandbox).".to_string()
        } else {
            ai.comment.clone()
        };
        if !ai.update_info.is_empty() {
            info.fields.insert("UpdateInfo".to_string(), ai.update_info.clone());
        }
    }
    info
}

/// Inspect a `.deb` package file specifically (magic bytes `!<arch>\ndebian`, control fields, SHA-256).
pub fn inspect_deb(path: &Path) -> FileInspection {
    let mut info = inspect_file(path);
    if info.kind != FileKind::Deb.as_str() && info.problems.is_empty() {
        info.problems
            .push("This file is not a valid package (.deb).".to_string());
    }
    info
}

/// Detect the host dpkg architecture (e.g. `"amd64"` or `"arm64"`).
pub fn host_arch() -> String {
    if let Ok(out) = Command::new("dpkg")
        .arg("--print-architecture")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("LC_ALL", "C")
        .output()
    {
        if out.status.success() {
            let a = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !a.is_empty() {
                return a;
            }
        }
    }
    if cfg!(target_arch = "aarch64") {
        "arm64".to_string()
    } else {
        "amd64".to_string()
    }
}

/// Validate a 64-character hexadecimal SHA-256 digest string.
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Extract and validate the lowercase host from a strict `https://` URL.
/// Rejects `http://`, userinfo (`@`), whitespace, control characters, and malformed hosts.
pub fn extract_https_host(url: &str) -> Result<String, String> {
    if url.is_empty() || url.len() > 4096 {
        return Err("Download address is empty or too long.".to_string());
    }
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("Download address contains invalid whitespace or control characters.".to_string());
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(format!("Refusing non-HTTPS download address: {url}"));
    };
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("Malformed HTTPS address: {url}"));
    }
    let host_raw = match authority.split_once(':') {
        Some((h, port)) => {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("Malformed HTTPS port in address: {url}"));
            }
            h
        }
        None => authority,
    };
    let host = host_raw.to_ascii_lowercase();
    if host.is_empty()
        || host.len() > 253
        || host.starts_with('.')
        || host.ends_with('.')
        || host.starts_with('-')
        || host.ends_with('-')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
    {
        return Err(format!("Malformed HTTPS host in address: {url}"));
    }
    Ok(host)
}

/// Strictly validate that `url` is `https://` on one of the maker's listed hosts.
/// Rejects empty host allowlists so callers cannot accidentally bypass host pinning.
pub fn validate_https_url(url: &str, allowed_hosts: &[String]) -> Result<String, String> {
    if allowed_hosts.is_empty() {
        return Err("Refusing download: allowed HTTPS host list is empty.".to_string());
    }
    let host = extract_https_host(url)?;
    if !allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
        return Err(format!(
            "Refusing download from {host}: not one of the maker's listed HTTPS hosts."
        ));
    }
    Ok(host)
}

/// Derive a GitHub Releases API endpoint from a `https://github.com/<owner>/<repo>/releases` URL.
pub fn derive_github_releases_api(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://github.com/")?;
    let trimmed = rest.trim_end_matches('/');
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() < 3 || parts[2] != "releases" {
        return None;
    }
    if parts.len() > 4 || (parts.len() == 4 && parts[3] != "latest") {
        return None;
    }
    let ok_seg = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    if !ok_seg(parts[0]) || !ok_seg(parts[1]) {
        return None;
    }
    Some(format!(
        "https://api.github.com/repos/{}/{}/releases?per_page=10",
        parts[0], parts[1]
    ))
}

/// Parse a `SHA256SUMS` or `<asset>.sha256` file and return the matching 64-hex lowercase digest.
/// Bare single-line hashes are accepted only when `allow_bare` is `true` (per-asset checksum file).
pub fn parse_sha256sums(text: &str, asset_name: &str, allow_bare: bool) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if allow_bare && lines.len() == 1 && is_valid_sha256_hex(lines[0]) {
        return Some(lines[0].to_ascii_lowercase());
    }
    let want_base = Path::new(asset_name)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| asset_name.to_string());
    for line in lines {
        let mut it = line.split_whitespace();
        let Some(dig) = it.next() else { continue };
        let Some(raw_name) = it.next() else { continue };
        if !is_valid_sha256_hex(dig) {
            continue;
        }
        let cleaned = raw_name.trim_start_matches(['*', ' ']);
        let base = Path::new(cleaned)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| cleaned.to_string());
        if base == want_base {
            return Some(dig.to_ascii_lowercase());
        }
    }
    None
}

/// Resolved HTTPS `.deb` download target (direct, `json-sha256`, or GitHub Releases).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDebSource {
    pub download_url: String,
    pub expected_sha256: Option<String>,
    pub checksum_url: Option<String>,
    pub checksum_per_asset: bool,
    pub asset_name: Option<String>,
    pub version: Option<String>,
}

/// Resolve a `json-sha256` maker metadata response (e.g. VS Code update API).
pub fn resolve_json_sha256_source(
    payload: &Value,
    url_key: &str,
    sha_key: &str,
    allowed_hosts: &[String],
) -> Result<ResolvedDebSource, String> {
    let url = payload
        .get(url_key)
        .and_then(Value::as_str)
        .ok_or_else(|| "The maker's version metadata did not include a download URL.".to_string())?;
    validate_https_url(url, allowed_hosts)?;
    let sha = payload
        .get(sha_key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !is_valid_sha256_hex(&sha) {
        return Err("The maker's version metadata did not include a valid SHA-256 checksum.".to_string());
    }
    Ok(ResolvedDebSource {
        download_url: url.to_string(),
        expected_sha256: Some(sha),
        checksum_url: None,
        checksum_per_asset: false,
        asset_name: None,
        version: payload
            .get("productVersion")
            .or_else(|| payload.get("version"))
            .and_then(Value::as_str)
            .map(String::from),
    })
}

fn matches_asset_pattern(name: &str, pattern: Option<&str>) -> bool {
    let low = name.to_ascii_lowercase();
    if !low.ends_with(".deb") {
        return false;
    }
    let Some(pat) = pattern.map(str::trim).filter(|p| !p.is_empty()) else {
        return true;
    };
    let clean = pat.trim_end_matches('$').replace("\\.", ".");
    if clean.eq_ignore_ascii_case(".deb") {
        return true;
    }
    clean
        .split(".*")
        .filter(|seg| !seg.is_empty())
        .all(|seg| low.contains(&seg.to_ascii_lowercase()))
}

/// Resolve the newest compatible `.deb` asset from a GitHub Releases API JSON response.
pub fn resolve_github_release_asset(
    payload: &Value,
    asset_pattern: Option<&str>,
    arch: &str,
    allow_prerelease: bool,
    allowed_hosts: &[String],
) -> Result<ResolvedDebSource, String> {
    let items: Vec<&Value> = if let Some(arr) = payload.as_array() {
        arr.iter().collect()
    } else if payload.is_object() {
        vec![payload]
    } else {
        return Err("GitHub release metadata could not be parsed.".to_string());
    };

    let non_draft: Vec<&Value> = items
        .into_iter()
        .filter(|rel| rel.is_object() && !rel.get("draft").and_then(Value::as_bool).unwrap_or(false))
        .collect();
    let ordered: Vec<&Value> = if allow_prerelease {
        non_draft
    } else {
        let mut stable: Vec<&Value> = non_draft
            .iter()
            .copied()
            .filter(|rel| !rel.get("prerelease").and_then(Value::as_bool).unwrap_or(false))
            .collect();
        stable.extend(
            non_draft
                .iter()
                .copied()
                .filter(|rel| rel.get("prerelease").and_then(Value::as_bool).unwrap_or(false)),
        );
        stable
    };

    let bad_toks: &[&str] = match arch {
        "arm64" => &["amd64", "x86_64", "x64", "armhf", "i386"],
        _ => &["arm64", "aarch64", "armhf", "armel", "riscv64", "ppc64el", "s390x", "i386"],
    };
    let good_toks: &[&str] = match arch {
        "arm64" => &["arm64", "aarch64", "all"],
        _ => &["amd64", "x86_64", "x64", "all"],
    };

    let mut picked: Option<(&Value, &Value)> = None;
    for rel in ordered {
        let Some(assets) = rel.get("assets").and_then(Value::as_array) else {
            continue;
        };
        let mut cands: Vec<(u8, String, &Value)> = Vec::new();
        for a in assets {
            let Some(name) = a.get("name").and_then(Value::as_str) else {
                continue;
            };
            let low = name.to_ascii_lowercase();
            if !matches_asset_pattern(name, asset_pattern) {
                continue;
            }
            if bad_toks.iter().any(|t| low.contains(t)) {
                continue;
            }
            let pref = if good_toks.iter().any(|t| low.contains(t)) { 2 } else { 1 };
            cands.push((pref, name.to_string(), a));
        }
        cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        if let Some((_, _, asset)) = cands.into_iter().next() {
            picked = Some((rel, asset));
            break;
        }
    }

    let (rel, asset) = picked.ok_or_else(|| {
        format!("No compatible {arch} .deb package was found in the GitHub releases.")
    })?;

    let dl_url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .ok_or_else(|| "The selected GitHub release asset has no download URL.".to_string())?;
    validate_https_url(dl_url, allowed_hosts)?;
    let asset_name = asset
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut api_sha: Option<String> = None;
    if let Some(raw_dig) = asset.get("digest").and_then(Value::as_str) {
        let d = raw_dig.trim().to_ascii_lowercase();
        if !d.is_empty() {
            let Some(hex) = d.strip_prefix("sha256:") else {
                return Err("The GitHub release exposed an unsupported asset digest format.".to_string());
            };
            if !is_valid_sha256_hex(hex) {
                return Err("The GitHub release exposed an invalid SHA-256 asset digest.".to_string());
            }
            api_sha = Some(hex.to_string());
        }
    }

    let mut checksum_url: Option<String> = None;
    let mut checksum_per_asset = false;
    if let Some(assets) = rel.get("assets").and_then(Value::as_array) {
        let low_asset = asset_name.to_ascii_lowercase();
        let per_names = [
            format!("{low_asset}.sha256"),
            format!("{low_asset}.sha256sum"),
        ];
        let per = assets.iter().find(|a| {
            a.get("name")
                .and_then(Value::as_str)
                .map(|n| per_names.iter().any(|p| p == &n.to_ascii_lowercase()))
                .unwrap_or(false)
        });
        let multi = assets.iter().find(|a| {
            a.get("name")
                .and_then(Value::as_str)
                .map(|n| {
                    matches!(
                        n.to_ascii_lowercase().as_str(),
                        "sha256sums" | "sha256sums.txt" | "checksums.txt" | "sha256.txt"
                    )
                })
                .unwrap_or(false)
        });
        if let Some(sa) = per.or(multi) {
            if let Some(su) = sa.get("browser_download_url").and_then(Value::as_str) {
                validate_https_url(su, allowed_hosts)?;
                checksum_url = Some(su.to_string());
                checksum_per_asset = per.is_some();
            }
        }
    }

    let version = rel
        .get("tag_name")
        .and_then(Value::as_str)
        .map(|t| t.trim().trim_start_matches(['v', 'V']).to_string())
        .filter(|v| !v.is_empty() && v.len() <= 48);

    Ok(ResolvedDebSource {
        download_url: dl_url.to_string(),
        expected_sha256: api_sha,
        checksum_url,
        checksum_per_asset,
        asset_name: if asset_name.is_empty() { None } else { Some(asset_name) },
        version,
    })
}

/// Verify a downloaded `.deb` file before planning/installing (fail closed on any mismatch).
/// Checks: regular file (not symlink), `.deb` magic bytes (`!<arch>\ndebian`), valid `Package` &
/// `Version`, `Package` matching `expected_pkg` or `allowed_aliases`, `Architecture` matching
/// `arch` or `"all"`, and optional `expected_sha256`.
pub fn verify_downloaded_deb(
    path: &Path,
    expected_pkg: &str,
    allowed_aliases: &[String],
    expected_sha256: Option<&str>,
    arch: &str,
) -> Result<FileInspection, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("Downloaded package file could not be read: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("Downloaded package path is not a regular file.".to_string());
    }
    if meta.len() == 0 {
        return Err("Downloaded package file is empty.".to_string());
    }
    if kind_of(path) != FileKind::Deb {
        return Err("The downloaded file is not a valid Debian package (.deb).".to_string());
    }
    let info = inspect_deb(path);
    if !info.problems.is_empty() {
        return Err(info.problems.join(" "));
    }
    if let Some(want) = expected_sha256 {
        let want_low = want.trim().to_ascii_lowercase();
        if !is_valid_sha256_hex(&want_low) {
            return Err("Expected SHA-256 digest is malformed.".to_string());
        }
        if !info.sha256.eq_ignore_ascii_case(&want_low) {
            return Err(
                "The downloaded file's SHA-256 checksum does not match the maker's digest; it was discarded."
                    .to_string(),
            );
        }
    }
    let mut allowed: Vec<&str> = Vec::new();
    if !expected_pkg.is_empty() {
        allowed.push(expected_pkg);
    }
    for al in allowed_aliases {
        if !al.is_empty() && !allowed.contains(&al.as_str()) {
            allowed.push(al.as_str());
        }
    }
    if allowed.is_empty() || !allowed.iter().any(|p| *p == info.name) {
        return Err(format!(
            "The downloaded file is package '{}', not '{}'; it was discarded.",
            info.name, expected_pkg
        ));
    }
    if info.arch != "all" && info.arch != arch {
        return Err(format!(
            "The downloaded package is for architecture '{}', not '{}'; it was discarded.",
            info.arch, arch
        ));
    }
    Ok(info)
}

/// Parse one `\r`-terminated `curl` progress meter line into `(percent, received, total, speed)`.
pub fn parse_curl_progress_line(line: &str) -> Option<(Option<f32>, String, String, String)> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 12 {
        return None;
    }
    let pct_val = parts[0].parse::<f32>().ok()?;
    let total = parts[1];
    let recv = parts[3];
    let speed = parts[11];
    if recv == "Received" || total == "Total" {
        return None;
    }
    let pct = if total != "0" && (0.0..=100.0).contains(&pct_val) {
        Some(pct_val)
    } else {
        None
    };
    Some((pct, recv.to_string(), total.to_string(), speed.to_string()))
}

fn free_bytes_at(path: &Path) -> Option<u64> {
    let cpath = std::ffi::CString::new(path.to_string_lossy().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } == 0 {
        Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
    } else {
        None
    }
}

/// Create a private `0700` canonicalized staging directory (no symlinks anywhere in path!) under
/// `$XDG_RUNTIME_DIR` (when >= 512 MiB free) or `/tmp`.
pub fn create_private_deb_staging_dir() -> Result<PathBuf, String> {
    const MIN_RUNTIME_FREE: u64 = 512 * 1024 * 1024;
    let base = env::var("XDG_RUNTIME_DIR")
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.is_dir() && free_bytes_at(p).unwrap_or(0) >= MIN_RUNTIME_FREE)
        .unwrap_or_else(env::temp_dir);
    let canon_base = fs::canonicalize(&base).unwrap_or(base);
    let dir = canon_base.join(format!(
        "nfua-install-deb-{}-{}",
        std::process::id(),
        new_token()
    ));
    DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("Could not create private download folder: {e}"))?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    fs::canonicalize(&dir).map_err(|e| format!("Could not canonicalize download folder: {e}"))
}

fn safe_deb_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let stem = cleaned.trim_matches(['.', '-']);
    let stem = if stem.is_empty() { "package" } else { stem };
    if stem.ends_with(".deb") {
        stem.to_string()
    } else {
        format!("{stem}.deb")
    }
}

/// Abort a download that has delivered less than this many bytes per second for
/// [`STALL_SECS`] (network dropped mid-download, captive portal, dead mirror) instead of
/// hanging until the user gives up.
pub(crate) const STALL_BYTES_PER_SEC: &str = "512";
pub(crate) const STALL_SECS: &str = "60";

/// Turn a failed `curl` run into a sentence a person can act on.
///
/// `what` names the thing being downloaded ("Google Chrome", "the Steam client"); `code` is
/// curl's exit code and `detail` its last `curl: (N) ...` stderr line, if any.
pub fn download_error_message(what: &str, code: Option<i32>, detail: &str) -> String {
    let detail = detail.trim();
    let detail = detail
        .strip_prefix("curl:")
        .map(|d| d.trim_start())
        .map(|d| d.strip_prefix('(').and_then(|r| r.split_once(')')).map_or(d, |(_, rest)| rest.trim()))
        .unwrap_or(detail);
    let reason = match code {
        Some(5 | 6) => "the server's address could not be looked up, so this PC looks offline. \
                        Check the network connection (Wi-Fi or cable) and try again."
            .to_string(),
        Some(7) => "the server could not be reached. Check the network connection and try again; \
                    if it keeps failing, the maker's server may be down for a while."
            .to_string(),
        Some(28) => "the connection timed out or stalled. Check the network connection and try again.".to_string(),
        Some(18 | 52 | 55 | 56) => "the connection dropped during the download. Try again.".to_string(),
        Some(35 | 51 | 58 | 59 | 60 | 77 | 83 | 90 | 91) => {
            "a secure connection to the server could not be made. Check that the date and time \
             are correct, then try again."
                .to_string()
        }
        Some(22) => {
            let http = if detail.is_empty() { String::new() } else { format!(" ({detail})") };
            format!(
                "the server refused the download{http}. The file may have moved; try again later \
                 or check App Installer for updates."
            )
        }
        Some(23) => "the file could not be saved. Free some disk space and try again.".to_string(),
        Some(47) => "the server redirected too many times. Try again later.".to_string(),
        Some(63) => "the file is larger than expected and was not downloaded.".to_string(),
        Some(c) => {
            let d = if detail.is_empty() { String::new() } else { format!(": {detail}") };
            format!("the download stopped (error {c}{d}). Check the network connection and try again.")
        }
        None => "the download was interrupted. Try again.".to_string(),
    };
    format!("{what} could not be downloaded: {reason}")
}

pub(crate) fn curl_fetch_text(
    url: &str,
    allowed_hosts: &[String],
    accept_header: Option<&str>,
    max_bytes: u64,
) -> Result<String, String> {
    validate_https_url(url, allowed_hosts)?;
    let mut cmd = Command::new("curl");
    cmd.args([
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "5",
        "--connect-timeout",
        "20",
        "--max-time",
        "60",
        "--max-filesize",
        &max_bytes.to_string(),
        "-A",
        "nfua-install",
    ]);
    if let Some(acc) = accept_header {
        cmd.args(["-H", &format!("Accept: {acc}")]);
    }
    cmd.args(["--", url]);
    let out = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Could not run curl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let last = err.lines().rev().find(|l| l.trim().starts_with("curl:")).unwrap_or("");
        let host = extract_https_host(url).unwrap_or_else(|_| "the server".to_string());
        return Err(download_error_message(&format!("Release information from {host}"), out.status.code(), last));
    }
    if out.stdout.len() as u64 > max_bytes {
        return Err("Metadata response exceeded safety size limit.".to_string());
    }
    String::from_utf8(out.stdout).map_err(|_| "Metadata response was not valid UTF-8.".to_string())
}

/// Result of downloading an official maker `.deb` into a private `0700` staging directory.
#[derive(Debug, Clone)]
pub struct DownloadedDeb {
    pub deb_path: PathBuf,
    pub temp_dir: PathBuf,
    pub expected_sha256: Option<String>,
}

/// Download an official maker `.deb` strictly over HTTPS via `curl` into a private `0700`
/// staging directory, reporting live download progress and supporting immediate cancellation.
pub fn download_maker_deb<F>(
    spec: &DebRouteSpec,
    app_title: &str,
    cancelled: &AtomicBool,
    mut on_progress: F,
) -> Result<DownloadedDeb, String>
where
    F: FnMut(Option<f32>, String) + Send + 'static,
{
    if let Some(why) = aptplan::automation_refusal() {
        return Err(why.to_string());
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err("Download cancelled.".to_string());
    }
    let is_github_route = spec
        .digest
        .as_ref()
        .is_some_and(|d| d.kind == "github-release")
        || (spec.digest.is_none() && derive_github_releases_api(&spec.url).is_some());
    let mut allowed_hosts = spec.hosts.clone();
    if is_github_route && allowed_hosts.is_empty() {
        allowed_hosts = vec![
            "api.github.com".to_string(),
            "github.com".to_string(),
            "objects.githubusercontent.com".to_string(),
            "release-assets.githubusercontent.com".to_string(),
        ];
    }
    validate_https_url(&spec.url, &allowed_hosts)?;

    // Resolve final download URL + optional SHA-256 checksum
    let (dl_url, expected_sha256) = if let Some(ref dig) = spec.digest {
        match dig.kind.as_str() {
            "json-sha256" => {
                on_progress(None, format!("Checking latest {app_title} download metadata..."));
                let raw = curl_fetch_text(&dig.api, &allowed_hosts, None, 2 * 1024 * 1024)?;
                let val: Value = serde_json::from_str(&raw)
                    .map_err(|_| "Could not parse the maker's version metadata.".to_string())?;
                let uk = dig.url_key.as_deref().unwrap_or("url");
                let sk = dig.sha_key.as_deref().unwrap_or("sha256hash");
                let res = resolve_json_sha256_source(&val, uk, sk, &allowed_hosts)?;
                (res.download_url, res.expected_sha256)
            }
            "github-release" => {
                if allowed_hosts.is_empty() {
                    allowed_hosts = vec![
                        "api.github.com".to_string(),
                        "github.com".to_string(),
                        "objects.githubusercontent.com".to_string(),
                        "release-assets.githubusercontent.com".to_string(),
                    ];
                }
                let api_url = if !dig.api.is_empty() {
                    dig.api.clone()
                } else {
                    derive_github_releases_api(&spec.url).ok_or_else(|| {
                        "Could not determine GitHub Releases API address.".to_string()
                    })?
                };
                on_progress(None, format!("Checking latest {app_title} GitHub release..."));
                let raw = curl_fetch_text(
                    &api_url,
                    &allowed_hosts,
                    Some("application/vnd.github+json"),
                    4 * 1024 * 1024,
                )?;
                let val: Value = serde_json::from_str(&raw)
                    .map_err(|_| "Could not parse GitHub release metadata.".to_string())?;
                let arch = host_arch();
                let res = resolve_github_release_asset(
                    &val,
                    dig.asset_pattern.as_deref(),
                    &arch,
                    dig.allow_prerelease,
                    &allowed_hosts,
                )?;
                let mut final_sha = res.expected_sha256.clone();
                if let (Some(cs_url), Some(aname)) = (res.checksum_url.as_deref(), res.asset_name.as_deref()) {
                    let sum_txt = curl_fetch_text(cs_url, &allowed_hosts, None, 256 * 1024)?;
                    let file_sha = parse_sha256sums(&sum_txt, aname, res.checksum_per_asset)
                        .ok_or_else(|| {
                            format!("The release checksum file did not contain a valid SHA-256 for {aname}.")
                        })?;
                    if let Some(ref api_s) = final_sha {
                        if !api_s.eq_ignore_ascii_case(&file_sha) {
                            return Err(
                                "The release checksum file disagrees with the GitHub asset digest."
                                    .to_string(),
                            );
                        }
                    }
                    final_sha = Some(file_sha);
                }
                (res.download_url, final_sha)
            }
            other => {
                return Err(format!("Unsupported maker digest type: {other}"));
            }
        }
    } else if let Some(api_url) = derive_github_releases_api(&spec.url) {
        if allowed_hosts.is_empty() {
            allowed_hosts = vec![
                "api.github.com".to_string(),
                "github.com".to_string(),
                "objects.githubusercontent.com".to_string(),
                "release-assets.githubusercontent.com".to_string(),
            ];
        }
        on_progress(None, format!("Checking latest {app_title} GitHub release..."));
        let raw = curl_fetch_text(
            &api_url,
            &allowed_hosts,
            Some("application/vnd.github+json"),
            4 * 1024 * 1024,
        )?;
        let val: Value = serde_json::from_str(&raw)
            .map_err(|_| "Could not parse GitHub release metadata.".to_string())?;
        let arch = host_arch();
        let res = resolve_github_release_asset(&val, None, &arch, false, &allowed_hosts)?;
        (res.download_url, res.expected_sha256)
    } else {
        (spec.url.clone(), None)
    };

    if cancelled.load(Ordering::Relaxed) {
        return Err("Download cancelled.".to_string());
    }
    let dl_host = validate_https_url(&dl_url, &allowed_hosts)?;
    let temp_dir = create_private_deb_staging_dir()?;
    let fname = safe_deb_filename(if !spec.package.is_empty() {
        &spec.package
    } else {
        app_title
    });
    let final_path = temp_dir.join(&fname);
    let part_path = temp_dir.join(format!("{fname}.part"));

    on_progress(None, format!("Downloading {app_title} from {dl_host}..."));

    let mut child = match Command::new("curl")
        .args([
            "-fL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-redirs",
            "5",
            "--connect-timeout",
            "20",
            "--speed-limit",
            STALL_BYTES_PER_SEC,
            "--speed-time",
            STALL_SECS,
            "--max-filesize",
            &MAX_DEB_BYTES.to_string(),
            "-A",
            "nfua-install",
            "-o",
            &part_path.to_string_lossy(),
            "-w",
            "\n%{url_effective}\n",
            "--",
            &dl_url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_dir_all(&temp_dir);
            return Err(format!("Could not run curl to download {app_title}: {e}"));
        }
    };

    let stdout_handle = child.stdout.take().map(|mut so| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = so.read_to_string(&mut s);
            s
        })
    });

    let title_owned = app_title.to_string();
    let stderr_handle = child.stderr.take().map(|mut se| {
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let mut acc = String::new();
            let mut last_err = String::new();
            while let Ok(n) = se.read(&mut buf) {
                if n == 0 {
                    break;
                }
                acc.push_str(&String::from_utf8_lossy(&buf[..n]));
                while let Some(idx) = acc.find(['\r', '\n']) {
                    let seg = acc[..idx].trim().to_string();
                    acc.drain(..=idx);
                    if seg.is_empty() {
                        continue;
                    }
                    if let Some((pct, recv, total, speed)) = parse_curl_progress_line(&seg) {
                        let status = if let Some(p) = pct {
                            format!(
                                "Downloading {title_owned}... {recv} / {total} ({:.0}%, {speed}/s)",
                                p
                            )
                        } else if recv != "0" {
                            format!("Downloading {title_owned}... {recv} ({speed}/s)")
                        } else {
                            continue;
                        };
                        on_progress(pct, status);
                    } else if seg.starts_with("curl:") {
                        last_err = seg;
                    }
                }
            }
            if acc.trim().starts_with("curl:") {
                last_err = acc.trim().to_string();
            }
            last_err
        })
    });

    let status = loop {
        if cancelled.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(jh) = stderr_handle {
                let _ = jh.join();
            }
            if let Some(jh) = stdout_handle {
                let _ = jh.join();
            }
            let _ = fs::remove_dir_all(&temp_dir);
            return Err("Download cancelled.".to_string());
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_dir_all(&temp_dir);
                return Err(format!("Download interrupted: {e}"));
            }
        }
    };

    let last_err = stderr_handle
        .and_then(|jh| jh.join().ok())
        .unwrap_or_default();
    let eff_stdout = stdout_handle
        .and_then(|jh| jh.join().ok())
        .unwrap_or_default();

    if !status.success() {
        let _ = fs::remove_dir_all(&temp_dir);
        return Err(download_error_message(app_title, status.code(), &last_err));
    }

    // Verify final effective redirect URL stayed strictly HTTPS on allowed hosts
    if let Some(eff_url) = eff_stdout.lines().rev().find(|l| !l.trim().is_empty()) {
        if let Err(e) = validate_https_url(eff_url.trim(), &allowed_hosts) {
            let _ = fs::remove_dir_all(&temp_dir);
            return Err(e);
        }
    }

    if let Err(e) = fs::rename(&part_path, &final_path) {
        let _ = fs::remove_dir_all(&temp_dir);
        return Err(format!("Could not finalize downloaded package file: {e}"));
    }
    let canon_deb = match fs::canonicalize(&final_path) {
        Ok(p) => p,
        Err(e) => {
            let _ = fs::remove_dir_all(&temp_dir);
            return Err(format!("Could not resolve downloaded package path: {e}"));
        }
    };

    Ok(DownloadedDeb {
        deb_path: canon_deb,
        temp_dir,
        expected_sha256,
    })
}

fn read_deb_fields(path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let res = Command::new("dpkg-deb")
        .args([
            "-f",
            "--",
            &path.to_string_lossy(),
            "Package",
            "Version",
            "Architecture",
            "Maintainer",
            "Installed-Size",
            "Depends",
            "Section",
            "Homepage",
            "Description",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("LC_ALL", "C")
        .output();
    let Ok(output) = res else { return out };
    if !output.status.success() {
        return out;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut last_key: Option<String> = None;
    for line in text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(ref k) = last_key {
                if let Some(v) = out.get_mut(k) {
                    v.push('\n');
                    v.push_str(&line[1..]);
                }
            }
        } else if let Some((k, v)) = line.split_once(':') {
            let ks = k.trim().to_string();
            out.insert(ks.clone(), v.trim().to_string());
            last_key = Some(ks);
        }
    }
    out
}

/// Check if the `io.github.nfuaos.Install1` root helper is installed on disk (fast, zero D-Bus call).
pub fn helper_installed() -> bool {
    let pref = crate::dpkg::root_prefix();
    let paths = [
        format!("{pref}/usr/libexec/nfua/nfua-install/nfua-install-helper"),
        format!("{pref}/usr/local/libexec/nfua-install/nfua-install-helper"),
        format!("{pref}/usr/share/dbus-1/system-services/io.github.nfuaos.Install1.service"),
    ];
    paths.iter().any(|p| Path::new(p).is_file())
}

/// Read the helper's `VERSION = "..."` directly from disk (never activates D-Bus).
pub fn helper_version() -> Option<String> {
    let pref = crate::dpkg::root_prefix();
    for p in [
        format!("{pref}/usr/libexec/nfua/nfua-install/nfua-install-helper"),
        format!("{pref}/usr/local/libexec/nfua-install/nfua-install-helper"),
    ] {
        if let Ok(raw) = fs::read_to_string(&p) {
            for ln in raw.lines().take(120) {
                if let Some(rest) = ln.strip_prefix("VERSION = \"") {
                    if let Some(ver) = rest.strip_suffix('"') {
                        return Some(ver.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Generate a 32-hex job token using `/dev/urandom` (fallback to monotonic+pid hash).
pub fn new_token() -> String {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    } else {
        let pid = std::process::id().to_le_bytes();
        buf[..4].copy_from_slice(&pid);
    }
    let mut out = String::with_capacity(32);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Live D-Bus signal emitted by `io.github.nfuaos.Install1` while a job runs.
#[derive(Debug, Clone, PartialEq)]
pub enum HelperSignal {
    Progress {
        phase: String,
        percent: f32,
        text: String,
    },
    Step {
        phase: String,
        package: String,
        percent: f32,
        text: String,
    },
    Output(String),
    /// A package asks something while it is set up (`questions` = the helper's JSON list).
    Question { qid: String, questions: String },
    /// Byte counts of the helper's parallel download (Install1 1.4+).
    Transfer(TransferInfo),
}

/// One `Transfer` signal: real bytes on disk, the rate over the last second, files.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TransferInfo {
    pub done: u64,
    pub total: u64,
    pub rate: u64,
    pub eta: Option<u64>,
    pub files_done: u64,
    pub files_total: u64,
    pub workers: u64,
}

impl TransferInfo {
    /// The signal's JSON; `None` when it is not an object.
    pub fn parse(text: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(text).ok()?;
        let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
        v.is_object().then(|| Self {
            done: n("done"),
            total: n("total"),
            rate: n("rate"),
            eta: v.get("eta").and_then(Value::as_u64),
            files_done: n("files_done"),
            files_total: n("files_total"),
            workers: n("workers"),
        })
    }

    pub fn percent(&self) -> f32 {
        if self.total == 0 { 0.0 } else { (self.done as f64 * 100.0 / self.total as f64).min(100.0) as f32 }
    }

    /// `Downloading 12 of 40 · 312.4 of 820.1 MB · 38.2 MB/s · 13 s left` in the active language.
    pub fn status(&self) -> String {
        self.status_for(nfua_common_rs::i18n::current_locale())
    }

    /// The status line for `locale`.
    pub fn status_for(&self, locale: &str) -> String {
        let mb = |b: u64| format!("{:.1}", b as f64 / 1e6);
        let tr = |en| crate::strings::tr_dyn_locale(locale, en);
        let mut t = tr("Downloading {files_done} of {files_total} · {done} of {total} MB · {rate} MB/s")
            .replace("{files_done}", &self.files_done.to_string())
            .replace("{files_total}", &self.files_total.to_string())
            .replace("{done}", &mb(self.done))
            .replace("{total}", &mb(self.total))
            .replace("{rate}", &mb(self.rate));
        if let Some(e) = self.eta {
            t.push_str(&tr(" · {eta} s left").replace("{eta}", &e.to_string()));
        }
        t
    }
}

/// Parse one GVariant tuple item list from `gdbus monitor` (single-quoted strings and numbers).
fn parse_gvariant_args(inner: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b',' || bytes[i] == b'\t') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            let quote = bytes[i];
            i += 1;
            let mut s = String::new();
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    match bytes[i] {
                        b'n' => s.push('\n'),
                        b't' => s.push('\t'),
                        b'r' => s.push('\r'),
                        b'u' if i + 5 <= bytes.len() && inner.is_char_boundary(i + 5) => {
                            match u32::from_str_radix(&inner[i + 1..i + 5], 16).ok().and_then(char::from_u32) {
                                Some(c) => {
                                    s.push(c);
                                    i += 4;
                                }
                                None => s.push('u'),
                            }
                        }
                        other => s.push(other as char),
                    }
                    i += 1;
                } else if bytes[i] == quote {
                    i += 1;
                    break;
                } else {
                    let ch = inner[i..].chars().next().unwrap_or(' ');
                    s.push(ch);
                    i += ch.len_utf8();
                }
            }
            out.push(s);
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            out.push(inner[start..i].trim().to_string());
        }
    }
    out
}

/// Parse one line from `gdbus monitor --system --dest io.github.nfuaos.Install1 ...`.
pub fn parse_gdbus_signal_line(line: &str, expected_token: &str) -> Option<HelperSignal> {
    let trimmed = line.trim();
    let sig_prefix = format!("{IFACE}.");
    let pos = trimmed.find(&sig_prefix)?;
    let rest = &trimmed[pos + sig_prefix.len()..];
    let lparen = rest.find('(')?;
    let rparen = rest.rfind(')')?;
    if rparen <= lparen {
        return None;
    }
    let name = rest[..lparen].trim();
    let args = parse_gvariant_args(&rest[lparen + 1..rparen]);
    if args.first().map(String::as_str) != Some(expected_token) {
        return None;
    }
    match name {
        "Progress" if args.len() >= 4 => {
            let pct = args[2].parse::<f32>().unwrap_or(0.0);
            Some(HelperSignal::Progress {
                phase: args[1].clone(),
                percent: pct,
                text: args[3].clone(),
            })
        }
        "Step" if args.len() >= 5 => {
            let pct = args[3].parse::<f32>().unwrap_or(0.0);
            Some(HelperSignal::Step {
                phase: args[1].clone(),
                package: args[2].clone(),
                percent: pct,
                text: args[4].clone(),
            })
        }
        "Output" if args.len() >= 2 => Some(HelperSignal::Output(args[1].clone())),
        "Question" if args.len() >= 3 => Some(HelperSignal::Question {
            qid: args[1].clone(),
            questions: args[2].clone(),
        }),
        "Transfer" if args.len() >= 2 => TransferInfo::parse(&args[1]).map(HelperSignal::Transfer),
        _ => None,
    }
}

/// Strictly check if a parsed helper D-Bus reply succeeded (`ok == true`).
pub fn helper_ok(res: &Value) -> bool {
    res.get("ok").and_then(Value::as_bool) == Some(true)
}

/// Extract a human-readable error message from a failed helper D-Bus reply.
pub fn helper_error(res: &Value, fallback: &str) -> String {
    res.get("error")
        .or_else(|| res.get("note"))
        .or_else(|| res.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

/// Strictly parse `gdbus call` output (`('{"ok": true, ...}',)`) into a JSON object.
/// Defaults `ok` to `false` if omitted or invalid, and NEVER fabricates `"ok": true` on parse error.
pub fn parse_gdbus_reply(stdout: &str) -> Value {
    let trimmed = stdout.trim();
    if let Some(inner) = trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        let inner = inner.trim().trim_end_matches(',').trim();
        if inner.starts_with('\'') || inner.starts_with('"') {
            let args = parse_gvariant_args(inner);
            if args.len() == 1 {
                if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&args[0]) {
                    if !matches!(map.get("ok"), Some(Value::Bool(_))) {
                        map.insert("ok".to_string(), json!(false));
                    }
                    return Value::Object(map);
                }
            }
        }
    }
    json!({
        "ok": false,
        "error": "The system helper returned an unreadable reply.",
        "raw": trimmed,
    })
}

/// Call `io.github.nfuaos.Install1.Run` over system D-Bus via `gdbus` (polkit-authorized).
/// Strictly refuses to run in automation sessions!
pub fn call_helper_run(request: &Value) -> Result<Value, String> {
    call_helper_method("Run", request)
}

/// Call any job method (`Run`, `Undo`, `Clean`, `SetAuto`, `Language`, `InstallResolve`) on
/// `io.github.nfuaos.Install1` over system D-Bus via `gdbus`.
/// Strictly refuses to run in automation sessions!
pub fn call_helper_method(method: &str, request: &Value) -> Result<Value, String> {
    let tok = request
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("");
    call_helper_method_streaming(method, request, tok, |_| {})
}

/// Streaming variant of `call_helper_run` that runs `gdbus monitor` alongside `gdbus call`
/// so live `Progress` / `Step` / `Output` D-Bus signals reach the UI worker immediately.
pub fn call_helper_run_streaming<F>(
    request: &Value,
    token: &str,
    on_signal: F,
) -> Result<Value, String>
where
    F: FnMut(HelperSignal) + Send + 'static,
{
    call_helper_method_streaming("Run", request, token, on_signal)
}

/// Streaming variant for any `io.github.nfuaos.Install1` method (`Run`, `Undo`, `Clean`, `SetAuto`,
/// `Language`, `InstallResolve`).
pub fn call_helper_method_streaming<F>(
    method: &str,
    request: &Value,
    token: &str,
    mut on_signal: F,
) -> Result<Value, String>
where
    F: FnMut(HelperSignal) + Send + 'static,
{
    if let Some(why) = aptplan::automation_refusal() {
        return Err(why.to_string());
    }
    if !matches!(
        method,
        "Run" | "Undo" | "Clean" | "SetAuto" | "Language" | "InstallResolve"
    ) {
        return Err(format!("Unsupported helper method: {method}"));
    }
    if !helper_installed() {
        return Err(
            "The system part of App Installer is not installed yet, so it cannot change packages."
                .to_string(),
        );
    }

    // Start `gdbus monitor` before `gdbus call` so early Progress/Output signals are captured.
    let mut monitor_child = if !token.is_empty() {
        Command::new("gdbus")
            .args([
                "monitor",
                "--system",
                "--dest",
                BUS_NAME,
                "--object-path",
                OBJ_PATH,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()
    } else {
        None
    };

    let expected_tok = token.to_string();
    let monitor_reader = monitor_child
        .as_mut()
        .and_then(|c| c.stdout.take())
        .map(|stdout| {
            std::thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for ln in reader.lines().map_while(Result::ok) {
                    if let Some(sig) = parse_gdbus_signal_line(&ln, &expected_tok) {
                        on_signal(sig);
                    }
                }
            })
        });

    let payload = request.to_string();
    let out = Command::new("gdbus")
        .args([
            "call",
            "--system",
            "--timeout",
            "3600",
            "--dest",
            BUS_NAME,
            "--object-path",
            OBJ_PATH,
            "--method",
            &format!("{IFACE}.{method}"),
            &payload,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();

    // Always reap our own `gdbus monitor` child by exact Child handle (never leave orphans).
    if let Some(mut mc) = monitor_child {
        let _ = mc.kill();
        let _ = mc.wait();
    }
    if let Some(jh) = monitor_reader {
        let _ = jh.join();
    }

    let out = out.map_err(|e| format!("could not invoke gdbus: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(translate_dbus_error(&err));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(parse_gdbus_reply(&stdout))
}

/// Answer a `Question` of a running job (`answers` = JSON object of question name to value).
pub fn answer_helper_question(token: &str, qid: &str, answers: &str) -> bool {
    if token.is_empty() || aptplan::automation_refusal().is_some() || !helper_installed() {
        return false;
    }
    Command::new("gdbus")
        .args([
            "call",
            "--system",
            "--timeout",
            "30",
            "--dest",
            BUS_NAME,
            "--object-path",
            OBJ_PATH,
            "--method",
            &format!("{IFACE}.Answer"),
            token,
            qid,
            answers,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("true"))
        .unwrap_or(false)
}

/// Only mirror a job that this caller can stop. Never submit a second Run to reconnect.
pub fn active_helper_job() -> Option<Value> {
    if aptplan::automation_refusal().is_some() || !helper_installed() {
        return None;
    }
    let out = Command::new("gdbus")
        .args(["call", "--system", "--timeout", "3", "--dest", BUS_NAME,
               "--object-path", OBJ_PATH, "--method", &format!("{IFACE}.GetJob")])
        .stdin(Stdio::null())
        .output().ok()?;
    let job = parse_gdbus_reply(&String::from_utf8_lossy(&out.stdout));
    (out.status.success() && job["can_cancel"] == true && job["token"].as_str().is_some_and(|t| !t.is_empty()))
        .then_some(job)
}

pub const BUSY_MESSAGE: &str = "Another package job is running. Try again when it has finished.";

/// Request cancellation of an in-flight `io.github.nfuaos.Install1` job by token.
pub fn cancel_helper_job(token: &str) -> bool {
    if token.is_empty() || aptplan::automation_refusal().is_some() || !helper_installed() {
        return false;
    }
    Command::new("gdbus")
        .args([
            "call",
            "--system",
            "--timeout",
            "10",
            "--dest",
            BUS_NAME,
            "--object-path",
            OBJ_PATH,
            "--method",
            &format!("{IFACE}.Cancel"),
            token,
        ])
        .stdin(Stdio::null())
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "(true,)")
        .unwrap_or(false)
}

pub fn translate_dbus_error(raw: &str) -> String {
    let low = raw.to_ascii_lowercase();
    if low.contains("dismissed") || low.contains("cancelled") || low.contains("canceled") {
        "The password prompt was closed. Nothing was changed.".to_string()
    } else if low.contains("notauthorized") || low.contains("not authorized") || low.contains("polkit") {
        "App Installer was not given permission. Nothing was changed.".to_string()
    } else if low.contains("automationsession") {
        "Packages cannot be changed from an automation session.".to_string()
    } else if low.contains("serviceunknown") || low.contains("not provided by any .service") {
        "The system part of App Installer is not installed yet.".to_string()
    } else if low.contains("busy") {
        BUSY_MESSAGE.to_string()
    } else if raw.is_empty() {
        "The system helper reported an unexpected error.".to_string()
    } else {
        raw.to_string()
    }
}

#[cfg(test)]
mod download_error_tests {
    use super::download_error_message;

    #[test]
    fn offline_and_network_failures_say_what_to_do() {
        let m = download_error_message("Google Chrome", Some(6), "curl: (6) Could not resolve host: dl.google.com");
        assert!(m.starts_with("Google Chrome could not be downloaded:"), "{m}");
        assert!(m.contains("offline") && m.contains("network connection"), "{m}");
        assert!(!m.contains("curl"), "no tool jargon: {m}");

        let m = download_error_message("The Steam client", Some(7), "");
        assert!(m.contains("could not be reached") && m.contains("try again"), "{m}");
        assert!(download_error_message("Discord", Some(28), "").contains("timed out or stalled"));
        assert!(download_error_message("Discord", Some(56), "").contains("dropped"));
        assert!(download_error_message("Discord", Some(60), "").contains("date and time"));
        assert!(download_error_message("Discord", Some(23), "").contains("disk space"));
        assert!(download_error_message("Discord", None, "").contains("interrupted"));
    }

    #[test]
    fn server_errors_keep_the_useful_part_of_the_detail() {
        let m = download_error_message(
            "Epic Games Store",
            Some(22),
            "curl: (22) The requested URL returned error: 404",
        );
        assert!(m.contains("(The requested URL returned error: 404)"), "{m}");
        assert!(m.contains("try again later"), "{m}");
        let m = download_error_message("OBS Studio", Some(92), "curl: (92) HTTP/2 stream 1 was not closed cleanly");
        assert!(m.contains("error 92: HTTP/2 stream 1 was not closed cleanly"), "{m}");
        assert!(!m.contains("curl:"), "{m}");
    }
}
