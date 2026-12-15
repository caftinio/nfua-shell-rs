//! Firewall data model, strict agent-session/automation/harness read-only gate,
//! `zbus` D-Bus client for `io.github.nfuaos.Firewall1`, read-only `/etc/ufw` fallback,
//! network/listener inspection, validation, Turn-on plan, and `--list`/`--scan` JSON.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fs;
use std::future::Future;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use zbus::blocking::Connection;
use zbus::proxy::MethodFlags;
use zbus::zvariant::Value as ZValue;

pub const APP_NAME: &str = "nfua-firewall";
pub const FILES_APP: &str = "firewall";
pub const BUS_NAME: &str = "io.github.nfuaos.Firewall1";
pub const OBJ_PATH: &str = "/io/github/nfuaos/Firewall1";
pub const IFACE_NAME: &str = "io.github.nfuaos.Firewall1";
pub const ERR_PREFIX: &str = "io.github.nfuaos.Firewall1.Error.";
pub const STATE_DIR: &str = "/var/lib/nfua-firewall";

pub const LAN_ONLY_PROFILES: &[&str] = &[
    "File and Printer Sharing",
    "Network Discovery",
    "Game Store Streaming",
    "Game Store LAN Transfers",
    "NFUA Phone Link",
];

pub const LOG_LEVELS: &[&str] = &["off", "low", "medium", "high", "full"];

pub const HARNESS_VARS: &[&str] = &[
    "NFUA_HARNESS",
    "NFUA_HIDDEN_DISPLAY",
    "NFUA_HIDDEN_PID",
    "NFUA_COMMON_RESTART_TEST",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceError {
    pub kind: String,
    pub message: String,
}

impl ServiceError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.kind)
    }
}

pub fn fw_env(suffix: &str) -> Option<String> {
    env::var(format!("NFUA_FIREWALL_{suffix}"))
        .ok()
        .filter(|v| !v.is_empty())
}

pub fn stand_in_bus() -> Option<String> {
    fw_env("BUS_ADDRESS")
}

pub fn mock_state_path() -> Option<PathBuf> {
    fw_env("MOCK_STATE").map(PathBuf::from)
}

pub fn in_harness() -> bool {
    HARNESS_VARS
        .iter()
        .any(|k| env::var(k).map(|v| !v.is_empty()).unwrap_or(false))
}

/// Detect whether the current process or any ancestor up to depth 64 carries an agent-session
/// (see `agent_gate`) or automation marker variable. Fails closed on read-only operations.
pub fn in_agent_or_automation_env() -> bool {
    if paths::in_automation() {
        return true;
    }
    if nfua_common_rs::agent_gate::current_env_is_agent() {
        return true;
    }
    // Check parent process chain via /proc/<pid>/environ (depth-bounded)
    let mut pid = unsafe { libc::getppid() };
    for _ in 0..64 {
        if pid <= 1 {
            break;
        }
        if let Ok(raw) = fs::read(format!("/proc/{pid}/environ")) {
            for entry in raw.split(|&b| b == 0) {
                if let Some(eq) = entry.iter().position(|&b| b == b'=') {
                    let k = &entry[..eq];
                    let v = &entry[eq + 1..];
                    if (!v.is_empty()
                        && (nfua_common_rs::agent_gate::is_agent_env_key(k) || k == b"NFUA_AUTOMATION"))
                        || nfua_common_rs::agent_gate::is_agent_env_pair(k, v)
                    {
                        return true;
                    }
                }
            }
        }
        pid = read_ppid(pid).unwrap_or(0);
    }
    false
}

fn read_ppid(pid: i32) -> Option<i32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let rest = stat.get(rparen + 2..)?;
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse::<i32>().ok()
}

#[cfg(test)]
thread_local! {
    static TEST_FORCE_READONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Strict read-only change gate matching `nfua-firewall/model.py::gate()`.
/// Returns `None` when a mutating D-Bus call may be sent, or `Some(reason)` when blocked.
pub fn change_gate() -> Option<String> {
    #[cfg(test)]
    if TEST_FORCE_READONLY.with(|c| c.get()) {
        return Some("read-only mode (test gate): nothing is changed".into());
    }
    if stand_in_bus().is_some() {
        return None;
    }
    if fw_env("READONLY").is_some() {
        return Some("read-only mode ($NFUA_FIREWALL_READONLY): nothing is changed".into());
    }
    if in_harness() {
        return Some("inside a test harness only the stand-in service may be changed".into());
    }
    if in_agent_or_automation_env() {
        return Some(
            "Started from an automation session: this window only shows the firewall. \
             To change something, open NFUA Firewall from the Start menu or Control Panel."
                .into(),
        );
    }
    None
}

// ---------------------------------------------------------------------------
// Data structs matching `GetState` / `--list --json` / `--scan --json`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Defaults {
    #[serde(default = "default_drop")]
    pub incoming: String,
    #[serde(default = "default_accept")]
    pub outgoing: String,
    #[serde(default = "default_drop")]
    pub routed: String,
}

/// Same values as the per-field serde defaults (ufw's own: deny in, allow out, deny routed), so a
/// state without a `defaults` object never shows empty policies ("Block outbound" by accident).
impl Default for Defaults {
    fn default() -> Self {
        Self {
            incoming: default_drop(),
            outgoing: default_accept(),
            routed: default_drop(),
        }
    }
}

fn default_drop() -> String {
    "drop".into()
}
fn default_accept() -> String {
    "accept".into()
}
fn default_true() -> bool {
    true
}
fn default_active() -> String {
    "active".into()
}
fn default_in() -> String {
    "in".into()
}
fn default_allow() -> String {
    "allow".into()
}
fn default_any() -> String {
    "any".into()
}
fn default_public() -> String {
    "public".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NetworkItem {
    pub name: String,
    #[serde(default)]
    pub state: String,
    #[serde(default = "default_public")]
    pub category: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BlockAll {
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub public: bool,
}

impl BlockAll {
    pub fn get(&self, prof: &str) -> bool {
        match prof {
            "private" => self.private,
            "public" => self.public,
            _ => false,
        }
    }

    pub fn any(&self) -> bool {
        self.private || self.public
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KillSwitch {
    #[serde(default)]
    pub active: bool,
    #[serde(default = "default_true")]
    pub allow_lan: bool,
    #[serde(default)]
    pub vpn_name: String,
    #[serde(default)]
    pub interfaces: Vec<String>,
    #[serde(default)]
    pub endpoints: Vec<String>,
    #[serde(default)]
    pub was_enabled: bool,
}

impl Default for KillSwitch {
    fn default() -> Self {
        Self {
            active: false,
            allow_lan: true,
            vpn_name: String::new(),
            interfaces: Vec::new(),
            endpoints: Vec::new(),
            was_enabled: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppProfile {
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub ports: String,
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub ours: bool,
    #[serde(default)]
    pub lan_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BuiltinRule {
    pub name: String,
    #[serde(default = "default_any")]
    pub protocol: String,
    #[serde(default)]
    pub local_ports: String,
    #[serde(default)]
    pub remote_ports: String,
    #[serde(default)]
    pub family: u8,
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub raw: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FwRule {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_in")]
    pub direction: String,
    #[serde(default = "default_allow")]
    pub action: String,
    #[serde(default = "default_any")]
    pub protocol: String,
    #[serde(default)]
    pub local_ports: String,
    #[serde(default)]
    pub remote_ports: String,
    #[serde(default)]
    pub local_addresses: Vec<String>,
    #[serde(default)]
    pub remote_addresses: Vec<String>,
    #[serde(default)]
    pub profiles: Vec<String>,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub program: String,
    #[serde(default)]
    pub interface: String,
    #[serde(default)]
    pub origin: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_active")]
    pub status: String,
    #[serde(default)]
    pub route: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirewallState {
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub logging: String,
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default = "default_true")]
    pub ipv6: bool,
    #[serde(default)]
    pub networks: Vec<NetworkItem>,
    #[serde(default)]
    pub categories: HashMap<String, String>,
    #[serde(default)]
    pub rules: Option<Vec<FwRule>>,
    #[serde(default)]
    pub builtin: Vec<BuiltinRule>,
    #[serde(default)]
    pub profiles: Vec<AppProfile>,
    #[serde(default)]
    pub block_all: BlockAll,
    #[serde(default)]
    pub kill_switch: KillSwitch,
    #[serde(default)]
    pub note: String,
}

impl Default for FirewallState {
    fn default() -> Self {
        Self {
            service: None,
            enabled: false,
            status: "inactive".into(),
            logging: "low".into(),
            defaults: Defaults::default(),
            ipv6: true,
            networks: Vec::new(),
            categories: HashMap::new(),
            rules: None,
            builtin: Vec::new(),
            profiles: Vec::new(),
            block_all: BlockAll::default(),
            kill_switch: KillSwitch::default(),
            note: String::new(),
        }
    }
}

/// The live firewall state as far as it could be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveStatus {
    /// The ruleset is loaded in the kernel.
    Active,
    /// The service answered: no ruleset loaded, incoming connections are not filtered.
    Off,
    /// The state could not be read (no service, no permission, no answer). Never shown as Off.
    Unknown,
}

impl FirewallState {
    /// True only when live kernel firewall state is `"active"`.
    pub fn is_live_active(&self) -> bool {
        self.status == "active"
    }

    /// `active` and `inactive` come only from the service; anything else (`unknown`,
    /// `unknown: <reason>`, a fallback read from files) means the state is not known.
    pub fn live_status(&self) -> LiveStatus {
        match self.status.as_str() {
            "active" => LiveStatus::Active,
            "inactive" => LiveStatus::Off,
            _ => LiveStatus::Unknown,
        }
    }

    /// The state is unknown because reading it was refused (D-Bus policy or polkit, e.g. an app
    /// started outside the user's session).
    pub fn read_denied(&self) -> bool {
        if self.live_status() != LiveStatus::Unknown {
            return false;
        }
        let t = format!("{} {}", self.status, self.note).to_ascii_lowercase();
        ["(denied)", "(notauthorized)", "accessdenied", "access denied", "permission denied", "not authorized", "not permitted"]
            .iter()
            .any(|k| t.contains(k))
    }
}

/// One row of the Inbound / Outbound Rules table (`model.py::row`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleRow {
    pub id: String,
    pub name: String,
    pub group: String,
    pub profile: String,
    pub enabled: String,
    pub action: String,
    pub program: String,
    pub local_address: String,
    pub remote_address: String,
    pub protocol: String,
    pub local_port: String,
    pub remote_port: String,
    pub interface: String,
    pub origin: String,
    pub status: String,
    pub note: String,
    pub kind: String,
    pub readonly: bool,
}

/// One row of the Allowed apps list (`model.py::allowed_apps`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowedAppRow {
    pub key: String,
    pub name: String,
    pub profile: String,
    #[serde(default)]
    pub lan_only: bool,
    pub private: bool,
    pub public: bool,
    pub description: String,
    pub ports: String,
    pub file: String,
    pub ours: bool,
    pub restricted: Vec<String>,
    pub rules: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
}

/// Network interface detail from `ip -j addr` + `ip -j route show default`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NetInfo {
    pub name: String,
    #[serde(default)]
    pub networks: Vec<String>,
    #[serde(default)]
    pub addresses: Vec<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub gateway: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListeningSocket {
    pub proto: String,
    pub address: String,
    pub port: u16,
    pub process: String,
    pub pid: Option<u32>,
    pub scope: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocketVerdict {
    pub proto: String,
    pub address: String,
    pub port: u16,
    pub process: String,
    pub pid: Option<u32>,
    pub scope: String,
    pub verdict: String,
    pub why: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanItem {
    pub key: String,
    pub title: String,
    pub why: String,
    pub on: bool,
    pub exists: bool,
    pub fields: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub also: Option<Value>,
    pub commands: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllowPortSpec {
    pub proto: String,
    pub port: String,
    pub name: String,
    pub program: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[derive(Default)]
pub struct FilterSettings {
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub group: String,
}


#[derive(Debug, Clone)]
pub struct Settings {
    pub theme: String,
    pub actions_pane: bool,
    pub notify_private: bool,
    pub notify_public: bool,
    pub filters: FilterSettings,
    pub trusted_hosts: Vec<(String, String)>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "follow".into(),
            actions_pane: true,
            notify_private: true,
            notify_public: true,
            filters: FilterSettings::default(),
            trusted_hosts: Vec::new(),
        }
    }
}

pub fn settings_path() -> PathBuf {
    paths::config_dir(FILES_APP)
        .unwrap_or_else(|_| paths::home_dir().join(".config/nfua/firewall"))
        .join("settings.json")
}

pub fn data_dir() -> PathBuf {
    paths::app_dir(XdgKind::Data, FILES_APP)
        .unwrap_or_else(|_| paths::home_dir().join(".local/share/nfua/firewall"))
}

pub fn log_change(what: &str, result: &str, detail: &str) {
    let dir = data_dir();
    let _ = fs::create_dir_all(&dir);
    let log_path = dir.join("changes.log");
    let ts = format_timestamp();
    let mut opts = fs::OpenOptions::new();
    opts.create(true).append(true);
    {
        use std::os::unix::fs::OpenOptionsExt;
        // The change history is private to the user (new files only; an existing log keeps its mode).
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(log_path) {
        let _ = f.write_all(format_log_line(&ts, what, result, detail).as_bytes());
    }
}

/// One tab-separated `changes.log` line. Tabs, CR and LF inside the fields become spaces, so a
/// rule name or service message can never forge extra columns or extra log lines.
pub fn format_log_line(ts: &str, what: &str, result: &str, detail: &str) -> String {
    fn clean(s: &str) -> String {
        s.chars()
            .map(|c| if c == '\t' || c == '\n' || c == '\r' { ' ' } else { c })
            .collect()
    }
    let detail = clean(detail);
    if detail.is_empty() {
        format!("{ts}\t{}\t{}\n", clean(what), clean(result))
    } else {
        format!("{ts}\t{}\t{}\t{detail}\n", clean(what), clean(result))
    }
}

/// Largest policy file Import accepts (a real export is a few hundred KiB at most).
pub const POLICY_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Read a policy file as text, refusing anything over `max_bytes` without loading it.
pub fn read_text_capped(path: &Path, max_bytes: u64) -> Result<String, String> {
    use std::io::Read;
    let f = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    f.take(max_bytes + 1).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    if buf.len() as u64 > max_bytes {
        return Err(format!("the file is larger than {} MiB", max_bytes / (1024 * 1024)));
    }
    String::from_utf8(buf).map_err(|_| "the file is not UTF-8 text".to_string())
}

fn format_timestamp() -> String {
    unsafe {
        let mut t: libc::time_t = 0;
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

impl Settings {
    pub fn load() -> Self {
        let map = config::read(&settings_path());
        Self::from_map(&map)
    }

    pub fn from_map(map: &Map<String, Value>) -> Self {
        let mut s = Self::default();
        if let Some(t) = map.get("theme").and_then(Value::as_str) {
            if matches!(t, "follow" | "dark" | "light") {
                s.theme = t.to_string();
            }
        }
        if let Some(b) = map.get("actions_pane").and_then(Value::as_bool) {
            s.actions_pane = b;
        }
        if let Some(b) = map.get("notify_private").and_then(Value::as_bool) {
            s.notify_private = b;
        }
        if let Some(b) = map.get("notify_public").and_then(Value::as_bool) {
            s.notify_public = b;
        }
        if let Some(f) = map.get("filters").and_then(Value::as_object) {
            if let Some(p) = f.get("profile").and_then(Value::as_str) {
                s.filters.profile = p.to_string();
            }
            if let Some(st) = f.get("state").and_then(Value::as_str) {
                s.filters.state = st.to_string();
            }
            if let Some(g) = f.get("group").and_then(Value::as_str) {
                s.filters.group = g.to_string();
            }
        }
        if let Some(arr) = map.get("trusted_hosts").and_then(Value::as_array) {
            for item in arr {
                if let Some(pair) = item.as_array() {
                    if pair.len() == 2 {
                        if let (Some(a), Some(b)) = (pair[0].as_str(), pair[1].as_str()) {
                            s.trusted_hosts.push((a.to_string(), b.to_string()));
                        }
                    }
                }
            }
        }
        s
    }

    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("theme".into(), json!(self.theme));
        m.insert("actions_pane".into(), json!(self.actions_pane));
        m.insert("notify_private".into(), json!(self.notify_private));
        m.insert("notify_public".into(), json!(self.notify_public));
        m.insert(
            "filters".into(),
            json!({
                "profile": self.filters.profile,
                "state": self.filters.state,
                "group": self.filters.group,
            }),
        );
        let th: Vec<Value> = self
            .trusted_hosts
            .iter()
            .map(|(a, b)| json!([a, b]))
            .collect();
        m.insert("trusted_hosts".into(), Value::Array(th));
        m
    }

    pub fn save(&self) {
        let _ = config::atomic_write_json(&settings_path(), &self.to_map());
    }
}

// ---------------------------------------------------------------------------
// Validation helpers matching `fwservice.py`
// ---------------------------------------------------------------------------

pub fn check_ports(raw: &str) -> Result<String, String> {
    let s: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if s.is_empty() || s.eq_ignore_ascii_case("any") || s.eq_ignore_ascii_case("all") {
        return Ok(String::new());
    }
    let s = s.replace('-', ":");
    let mut count = 0usize;
    let mut norm = Vec::new();
    for part in s.split(',') {
        if part.is_empty() {
            return Err(format!("invalid port specification: {raw:?}"));
        }
        if let Some((a, b)) = part.split_once(':') {
            let lo: u32 = a
                .parse()
                .map_err(|_| format!("ports must be numbers or ranges: {part:?}"))?;
            let hi: u32 = b
                .parse()
                .map_err(|_| format!("ports must be numbers or ranges: {part:?}"))?;
            if !(1..=65535).contains(&lo) || !(1..=65535).contains(&hi) {
                return Err(format!("ports run from 1 to 65535: {part:?}"));
            }
            if lo >= hi {
                return Err(format!("a range must go up: {part:?}"));
            }
            count += 2;
            norm.push(format!("{lo}:{hi}"));
        } else {
            let p: u32 = part
                .parse()
                .map_err(|_| format!("ports must be numbers or ranges: {part:?}"))?;
            if !(1..=65535).contains(&p) {
                return Err(format!("ports run from 1 to 65535: {part:?}"));
            }
            count += 1;
            norm.push(p.to_string());
        }
    }
    if count > 15 {
        return Err("one rule takes at most 15 ports (a range counts as 2)".into());
    }
    Ok(norm.join(","))
}

pub fn check_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 80 {
        return Err("a rule needs a name (1-80 characters)".into());
    }
    if trimmed.starts_with('-') {
        return Err("rule name cannot start with '-'".into());
    }
    if trimmed
        .chars()
        .any(|c| (c as u32) < 0x20 || c == '\x7f' || c == '\'')
    {
        return Err("rule name cannot contain control characters or '".into());
    }
    Ok(trimmed.to_string())
}

pub fn check_addresses(raw: &str) -> Result<Vec<String>, String> {
    let s: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if s.is_empty() || s.eq_ignore_ascii_case("any") {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in s.split(',') {
        if part.is_empty() {
            continue;
        }
        let norm = normalize_cidr_or_ip(part)?;
        if norm != "any" && !out.contains(&norm) {
            out.push(norm);
        }
    }
    if out.len() > 10 {
        return Err("at most 10 addresses in one rule".into());
    }
    Ok(out)
}

fn normalize_cidr_or_ip(s: &str) -> Result<String, String> {
    if s.eq_ignore_ascii_case("any") || s == "0.0.0.0/0" || s == "::/0" {
        return Ok("any".into());
    }
    if let Some((ip_s, prefix_s)) = s.split_once('/') {
        let ip: IpAddr = ip_s
            .parse()
            .map_err(|_| format!("not an IP address or network: {s:?}"))?;
        let prefix: u8 = prefix_s
            .parse()
            .map_err(|_| format!("invalid prefix length: {s:?}"))?;
        match ip {
            IpAddr::V4(v4) => {
                if prefix > 32 {
                    return Err(format!("invalid IPv4 prefix: {s:?}"));
                }
                if prefix == 32 {
                    return Ok(v4.to_string());
                }
                let mask = if prefix == 0 {
                    0u32
                } else {
                    !0u32 << (32 - prefix)
                };
                let net = Ipv4Addr::from(u32::from(v4) & mask);
                Ok(format!("{net}/{prefix}"))
            }
            IpAddr::V6(v6) => {
                if prefix > 128 {
                    return Err(format!("invalid IPv6 prefix: {s:?}"));
                }
                if prefix == 128 {
                    return Ok(v6.to_string());
                }
                let mask = if prefix == 0 {
                    0u128
                } else {
                    !0u128 << (128 - prefix)
                };
                let net = Ipv6Addr::from(u128::from(v6) & mask);
                Ok(format!("{net}/{prefix}"))
            }
        }
    } else {
        let ip: IpAddr = s
            .parse()
            .map_err(|_| format!("not an IP address or network: {s:?}"))?;
        Ok(ip.to_string())
    }
}

pub fn parse_allow_port(raw: &str, name: &str, program: &str) -> Result<AllowPortSpec, String> {
    let (proto_raw, port_raw) = raw
        .split_once('/')
        .ok_or_else(|| "--allow-port is PROTO/PORT with PROTO tcp, udp or any".to_string())?;
    let proto = proto_raw.to_ascii_lowercase();
    if !matches!(proto.as_str(), "tcp" | "udp" | "any") {
        return Err("--allow-port is PROTO/PORT with PROTO tcp, udp or any".into());
    }
    let port = check_ports(port_raw)?;
    if port.is_empty() {
        return Err("--allow-port needs a port".into());
    }
    if !name.is_empty() {
        check_name(name).map_err(|_| "--name: up to 80 characters, no control characters, no '".to_string())?;
    }
    if !program.is_empty() && !program.starts_with('/') {
        return Err("--program needs a full path".into());
    }
    Ok(AllowPortSpec {
        proto,
        port,
        name: name.to_string(),
        program: program.to_string(),
    })
}

// ---------------------------------------------------------------------------
// D-Bus client (`zbus::blocking`) + fallback state
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
pub struct FwClient {
    pub address: Option<String>,
}

impl FwClient {
    pub fn new() -> Self {
        Self {
            address: stand_in_bus(),
        }
    }

    fn connect(&self) -> Result<Connection, ServiceError> {
        let builder = if let Some(ref addr) = self.address {
            zbus::blocking::connection::Builder::address(addr.as_str())
                .map_err(|e| ServiceError::new("Bus", e.to_string()))?
        } else {
            if in_harness() {
                return Err(ServiceError::new(
                    "Refused",
                    "inside a test harness the real system bus is not used",
                ));
            }
            zbus::blocking::connection::Builder::system()
                .map_err(|e| ServiceError::new("Bus", e.to_string()))?
        };
        // Plain calls (reads, live polls) never wait longer than READ_TIMEOUT.
        builder
            .method_timeout(READ_TIMEOUT)
            .build()
            .map_err(|e| ServiceError::new("Bus", e.to_string()))
    }

    pub fn installed(&self) -> bool {
        if mock_state_path().is_some() || crate::live::mock_live() {
            return true;
        }
        let Ok(conn) = self.connect() else {
            return false;
        };
        if let Ok(reply) = conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(BUS_NAME,),
        ) {
            if let Ok(has) = reply.body().deserialize::<bool>() {
                if has {
                    return true;
                }
            }
        }
        if let Ok(reply) = conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListActivatableNames",
            &(),
        ) {
            if let Ok(names) = reply.body().deserialize::<Vec<String>>() {
                return names.iter().any(|n| n == BUS_NAME);
            }
        }
        false
    }

    fn call_dbus<B, R>(&self, method: &str, body: &B, interactive: bool) -> Result<R, ServiceError>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
    {
        if interactive {
            if let Some(reason) = change_gate() {
                return Err(ServiceError::new("AutomationSession", reason));
            }
        }
        let conn = self.connect()?;
        let reply = if interactive {
            let proxy = zbus::blocking::Proxy::new(&conn, BUS_NAME, OBJ_PATH, IFACE_NAME)
                .map_err(map_zbus_err)?;
            let call = proxy.inner().call_with_flags::<_, _, R>(
                method,
                MethodFlags::AllowInteractiveAuth.into(),
                body,
            );
            with_deadline(call, CHANGE_TIMEOUT)
                .ok_or_else(change_timed_out)?
                .map_err(map_zbus_err)?
                .ok_or_else(|| ServiceError::new("NoReply", "empty D-Bus reply"))?
        } else {
            let msg = conn
                .call_method(Some(BUS_NAME), OBJ_PATH, Some(IFACE_NAME), method, body)
                .map_err(map_zbus_err)?;
            msg.body().deserialize::<R>().map_err(map_zbus_err)?
        };
        Ok(reply)
    }

    fn call_dbus_void<B>(&self, method: &str, body: &B, interactive: bool) -> Result<(), ServiceError>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        if interactive {
            if let Some(reason) = change_gate() {
                return Err(ServiceError::new("AutomationSession", reason));
            }
        }
        let conn = self.connect()?;
        if interactive {
            let proxy = zbus::blocking::Proxy::new(&conn, BUS_NAME, OBJ_PATH, IFACE_NAME)
                .map_err(map_zbus_err)?;
            let call = proxy.inner().call_with_flags::<_, _, ()>(
                method,
                MethodFlags::AllowInteractiveAuth.into(),
                body,
            );
            let _: Option<()> = with_deadline(call, CHANGE_TIMEOUT)
                .ok_or_else(change_timed_out)?
                .map_err(map_zbus_err)?;
        } else {
            conn.call_method(Some(BUS_NAME), OBJ_PATH, Some(IFACE_NAME), method, body)
                .map_err(map_zbus_err)?;
        }
        Ok(())
    }

    pub fn get_state(&self) -> Result<FirewallState, ServiceError> {
        if let Some(path) = mock_state_path() {
            let text = fs::read_to_string(&path)
                .map_err(|e| ServiceError::new("Failed", format!("mock state {}: {e}", path.display())))?;
            return serde_json::from_str::<FirewallState>(&text)
                .map_err(|e| ServiceError::new("Failed", format!("mock JSON: {e}")));
        }
        if crate::live::mock_live() {
            return Ok(demo_mock_state(true));
        }
        let raw: String = self.call_dbus("GetState", &(), false)?;
        serde_json::from_str::<FirewallState>(&raw)
            .map_err(|e| ServiceError::new("Failed", format!("invalid state JSON: {e}")))
    }

    pub fn get_ruleset(&self) -> Result<String, ServiceError> {
        if mock_state_path().is_some() {
            return Ok(
                "Status: active\nLogging: on (low)\nDefault: deny (incoming), allow (outgoing), disabled (routed)\n\n\
                 To                         Action      From\n\
                 --                         ------      ----\n\
                 52145/tcp on enp1s0        ALLOW IN    Anywhere                   # Torrent Client\n\
                 52145/udp on enp1s0        ALLOW IN    Anywhere                   # Torrent Client\n"
                    .into(),
            );
        }
        self.call_dbus("GetRuleset", &(), false)
    }

    pub fn export_policy(&self) -> Result<String, ServiceError> {
        if let Some(path) = mock_state_path() {
            return fs::read_to_string(&path)
                .map_err(|e| ServiceError::new("Failed", e.to_string()));
        }
        self.call_dbus("ExportPolicy", &(), false)
    }

    pub fn set_enabled(&self, on: bool, add_first: &[Value]) -> Result<(), ServiceError> {
        let variants: Vec<HashMap<String, zbus::zvariant::OwnedValue>> =
            add_first.iter().map(json_to_variant_map).collect();
        self.call_dbus_void("SetEnabled", &(on, variants), true)
    }

    pub fn set_block_all(&self, profile: &str, on: bool) -> Result<(), ServiceError> {
        self.call_dbus_void("SetBlockAll", &(profile, on), true)
    }

    pub fn set_network_category(&self, iface: &str, category: &str) -> Result<(), ServiceError> {
        self.call_dbus_void("SetNetworkCategory", &(iface, category), true)
    }

    pub fn set_logging(&self, level: &str) -> Result<(), ServiceError> {
        self.call_dbus_void("SetLogging", &(level,), true)
    }

    pub fn set_allowed_app(&self, key: &str, private: bool, public: bool) -> Result<(), ServiceError> {
        self.call_dbus_void("SetAllowedApp", &(key, private, public), true)
    }

    pub fn add_rule(&self, fields: &Value) -> Result<String, ServiceError> {
        let map = json_to_variant_map(fields);
        self.call_dbus("AddRule", &(map,), true)
    }

    pub fn update_rule(&self, rid: &str, fields: &Value) -> Result<String, ServiceError> {
        let map = json_to_variant_map(fields);
        self.call_dbus("UpdateRule", &(rid, map), true)
    }

    pub fn set_rules_enabled(&self, ids: &[String], enabled: bool) -> Result<(), ServiceError> {
        self.call_dbus_void("SetRulesEnabled", &(ids, enabled), true)
    }

    pub fn delete_rules(&self, ids: &[String]) -> Result<(), ServiceError> {
        self.call_dbus_void("DeleteRules", &(ids,), true)
    }

    pub fn set_vpn_kill_switch(&self, on: bool) -> Result<(), ServiceError> {
        let empty: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
        self.call_dbus_void("SetVpnKillSwitch", &(on, empty), true)
    }

    pub fn update_app_profile(&self, name: &str, ports: &str) -> Result<(), ServiceError> {
        self.call_dbus_void("UpdateAppProfile", &(name, ports), true)
    }

    pub fn restore_defaults(&self) -> Result<String, ServiceError> {
        self.call_dbus("RestoreDefaults", &(), true)
    }

    pub fn import_policy(&self, policy_json: &str) -> Result<String, ServiceError> {
        self.call_dbus("ImportPolicy", &(policy_json,), true)
    }
}

// ---------------------------------------------------------------------------
// App Guard (per-app outbound rules in the kernel)
// ---------------------------------------------------------------------------

/// `a{sv}` options of the App Guard methods (texts, flags and lists of texts).
pub fn guard_options(v: &Value) -> HashMap<String, zbus::zvariant::OwnedValue> {
    json_to_variant_map(v)
}

impl FwClient {
    /// A system bus connection kept open by the caller: live view sessions belong to the unique
    /// bus name that opened them.
    pub fn open_connection(&self) -> Result<Connection, ServiceError> {
        self.connect()
    }

    pub fn get_app_guard(&self) -> Result<String, ServiceError> {
        if crate::live::mock_live() {
            return Ok(crate::live::demo_status_json());
        }
        self.call_dbus("GetAppGuard", &(), false)
    }

    pub fn list_app_rules(&self) -> Result<String, ServiceError> {
        if crate::live::mock_live() {
            return Ok(crate::live::demo_rules_json());
        }
        self.call_dbus("ListAppRules", &(), false)
    }

    pub fn identify_program(&self, path: &str) -> Result<String, ServiceError> {
        if crate::live::mock_live() {
            return Ok(json!({"path": path, "display": path.rsplit('/').next().unwrap_or(path), "exists": true}).to_string());
        }
        self.call_dbus("IdentifyProgram", &(path,), false)
    }

    pub fn set_app_verdict(&self, path: &str, verdict: &str, opts: &Value) -> Result<String, ServiceError> {
        self.call_dbus("SetAppVerdict", &(path, verdict, guard_options(opts)), true)
    }

    pub fn add_app_net_rule(&self, path: &str, fields: &Value) -> Result<String, ServiceError> {
        self.call_dbus("AddAppNetRule", &(path, guard_options(fields)), true)
    }

    pub fn close_connections(&self, socks: &[(u64, u64)]) -> Result<u32, ServiceError> {
        let list: Vec<(u64, u64, String)> = socks.iter().map(|(c, s)| (*c, *s, String::new())).collect();
        self.call_dbus("CloseConnections", &(list,), true)
    }

    pub fn set_app_guard_options(&self, opts: &Value) -> Result<u64, ServiceError> {
        self.call_dbus("SetAppGuardOptions", &(guard_options(opts),), true)
    }

    pub fn confirm_generation(&self, generation: u64) -> Result<(), ServiceError> {
        self.call_dbus_void("ConfirmGeneration", &(generation,), true)
    }

    pub fn undo_app_guard(&self) -> Result<u64, ServiceError> {
        self.call_dbus("UndoAppGuard", &(), true)
    }
}

/// Reads and live polls: the helper answers these from memory.
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Changes may wait on the password prompt: bounded, but long enough to type it.
pub const CHANGE_TIMEOUT: Duration = Duration::from_secs(120);

fn change_timed_out() -> ServiceError {
    ServiceError::new(
        "NoReply",
        format!("no reply from the firewall service within {} s", CHANGE_TIMEOUT.as_secs()),
    )
}

/// Shared between a [`Deadline`] and its sleeper thread.
#[derive(Default)]
struct DeadlineState {
    waker: Option<Waker>,
    /// The race is over (the call answered or the deadline fired): the sleeper leaves.
    done: bool,
}

/// A future that becomes ready after `limit`. One sleeper thread per deadline, woken early
/// (and gone) as soon as the deadline is dropped, so a quick reply leaves nothing behind.
struct Deadline {
    at: Instant,
    shared: Arc<(Mutex<DeadlineState>, Condvar)>,
    started: bool,
}

impl Deadline {
    fn new(limit: Duration) -> Self {
        Self { at: Instant::now() + limit, shared: Arc::default(), started: false }
    }
}

impl Future for Deadline {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if Instant::now() >= self.at {
            return Poll::Ready(());
        }
        if let Ok(mut st) = self.shared.0.lock() {
            st.waker = Some(cx.waker().clone());
        }
        if !self.started {
            self.started = true;
            let shared = Arc::clone(&self.shared);
            let at = self.at;
            std::thread::spawn(move || {
                let (lock, cv) = &*shared;
                let Ok(mut st) = lock.lock() else { return };
                loop {
                    if st.done {
                        return;
                    }
                    let now = Instant::now();
                    if now >= at {
                        break;
                    }
                    match cv.wait_timeout(st, at - now) {
                        Ok((g, _)) => st = g,
                        Err(_) => return,
                    }
                }
                if let Some(w) = st.waker.take() {
                    w.wake();
                }
            });
        }
        Poll::Pending
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.done = true;
            st.waker = None;
        }
        cv.notify_all();
    }
}

/// Run `fut` to completion unless `limit` passes first (`None`).
pub(crate) fn with_deadline<F: Future>(fut: F, limit: Duration) -> Option<F::Output> {
    let mut fut = std::pin::pin!(fut);
    let mut deadline = std::pin::pin!(Deadline::new(limit));
    zbus::block_on(std::future::poll_fn(move |cx| {
        if let Poll::Ready(v) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(v));
        }
        if deadline.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        Poll::Pending
    }))
}

fn map_zbus_err(e: zbus::Error) -> ServiceError {
    if let zbus::Error::InputOutput(io) = &e {
        if io.kind() == std::io::ErrorKind::TimedOut {
            return ServiceError::new("NoReply", "no reply from the firewall service in time");
        }
    }
    if let zbus::Error::MethodError(name, detail, _) = &e {
        let n = name.as_str();
        let msg = detail.clone().unwrap_or_else(|| e.to_string());
        if let Some(kind) = n.strip_prefix(ERR_PREFIX) {
            return ServiceError::new(kind, msg);
        }
        if n == "org.freedesktop.DBus.Error.AccessDenied"
            || n == "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired"
        {
            return ServiceError::new("Denied", msg);
        }
        if n == "org.freedesktop.DBus.Error.ServiceUnknown"
            || n == "org.freedesktop.DBus.Error.NameHasNoOwner"
        {
            return ServiceError::new(
                "NotInstalled",
                "the firewall service is not installed (re-run the NFUA OS system setup)",
            );
        }
        if n == "org.freedesktop.DBus.Error.NoReply" || n.contains("Timeout") {
            return ServiceError::new("NoReply", msg);
        }
        return ServiceError::new("Bus", msg);
    }
    ServiceError::new("Bus", e.to_string())
}

fn json_to_variant_map(v: &Value) -> HashMap<String, zbus::zvariant::OwnedValue> {
    let mut out = HashMap::new();
    let Some(obj) = v.as_object() else {
        return out;
    };
    for (k, val) in obj {
        let ov: Option<zbus::zvariant::OwnedValue> = match val {
            Value::Bool(b) => ZValue::Bool(*b).try_into().ok(),
            Value::String(s) => ZValue::Str(s.as_str().into()).try_into().ok(),
            Value::Array(arr) => {
                let strs: Vec<String> = arr
                    .iter()
                    .map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string()))
                    .collect();
                zbus::zvariant::OwnedValue::try_from(ZValue::from(strs)).ok()
            }
            other => ZValue::Str(other.to_string().into()).try_into().ok(),
        };
        if let Some(ov) = ov {
            out.insert(k.clone(), ov);
        }
    }
    out
}

/// Read state from D-Bus service (or mock), falling back to world-readable `/etc/nfua-firewall`
/// (with `/etc/ufw` compat fallback) files.
pub fn read_state(client: &FwClient) -> (FirewallState, Option<String>) {
    match client.get_state() {
        Ok(st) => (st, None),
        Err(e) => (
            fallback_state(&format!("{} ({})", e.message, e.kind)),
            Some(e.kind),
        ),
    }
}

pub fn fallback_state(note: &str) -> FirewallState {
    fallback_state_from(
        note,
        Path::new("/etc/ufw/ufw.conf"),
        Path::new("/etc/default/ufw"),
        Path::new("/sys/class/net"),
        Path::new("/etc/ufw/applications.d"),
        Path::new("/var/lib/nfua-firewall/state.json"),
    )
}

fn read_persisted_categories(state_json: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(text) = fs::read_to_string(state_json) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return out;
    };
    if let Some(nets) = val.get("networks").and_then(Value::as_object) {
        for (k, v) in nets {
            if let Some(cat) = v.as_str() {
                if cat == "private" || cat == "public" {
                    out.insert(k.clone(), cat.to_string());
                }
            }
        }
    }
    out
}

fn norm_policy_name(raw: &str, default: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "allow" | "accept" => "accept".into(),
        "deny" | "drop" => "drop".into(),
        "reject" => "reject".into(),
        _ => default.into(),
    }
}

pub fn fallback_state_from(
    note: &str,
    ufw_conf: &Path,
    ufw_defaults: &Path,
    sys_net: &Path,
    apps_dir: &Path,
    state_json: &Path,
) -> FirewallState {
    let sibling_nfua_conf = ufw_conf
        .parent()
        .and_then(Path::parent)
        .map(|p| p.join("nfua-firewall/config.json"))
        .unwrap_or_else(|| PathBuf::from("/etc/nfua-firewall/config.json"));
    let sibling_nfua_apps = apps_dir
        .parent()
        .and_then(Path::parent)
        .map(|p| p.join("nfua-firewall/applications.d"));
    let mut dirs: Vec<&Path> = Vec::new();
    if let Some(ref d) = sibling_nfua_apps {
        if d != apps_dir {
            dirs.push(d.as_path());
        }
    }
    dirs.push(apps_dir);
    fallback_state_from_all(
        note,
        &sibling_nfua_conf,
        ufw_conf,
        ufw_defaults,
        sys_net,
        &dirs,
        state_json,
    )
}

pub fn fallback_state_from_all(
    note: &str,
    nfua_conf: &Path,
    ufw_conf: &Path,
    ufw_defaults: &Path,
    sys_net: &Path,
    apps_dirs: &[&Path],
    state_json: &Path,
) -> FirewallState {
    let nfua_json = fs::read_to_string(nfua_conf)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(Value::is_object);
    let conf = read_kv(ufw_conf);
    let dflt = read_kv(ufw_defaults);
    let nets = read_interfaces(sys_net);
    let saved_cats = read_persisted_categories(state_json);
    let (enabled, logging, defaults, ipv6) = if let Some(ref v) = nfua_json {
        let enabled = v.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let logging = v
            .get("loglevel")
            .and_then(Value::as_str)
            .filter(|l| LOG_LEVELS.contains(l))
            .unwrap_or("low")
            .to_string();
        let defaults = Defaults {
            incoming: v
                .get("default_input")
                .and_then(Value::as_str)
                .map(|s| norm_policy_name(s, "drop"))
                .unwrap_or_else(|| "drop".into()),
            outgoing: v
                .get("default_output")
                .and_then(Value::as_str)
                .map(|s| norm_policy_name(s, "accept"))
                .unwrap_or_else(|| "accept".into()),
            routed: v
                .get("default_forward")
                .and_then(Value::as_str)
                .map(|s| norm_policy_name(s, "drop"))
                .unwrap_or_else(|| "drop".into()),
        };
        let ipv6 = v.get("ipv6").and_then(Value::as_bool).unwrap_or(true);
        (enabled, logging, defaults, ipv6)
    } else {
        let enabled = conf.get("ENABLED").map(|s| s == "yes").unwrap_or(false);
        let logging = conf.get("LOGLEVEL").cloned().unwrap_or_else(|| "low".into());
        let defaults = Defaults {
            incoming: dflt
                .get("DEFAULT_INPUT_POLICY")
                .map(|s| norm_policy_name(s, "drop"))
                .unwrap_or_else(|| "drop".into()),
            outgoing: dflt
                .get("DEFAULT_OUTPUT_POLICY")
                .map(|s| norm_policy_name(s, "accept"))
                .unwrap_or_else(|| "accept".into()),
            routed: dflt
                .get("DEFAULT_FORWARD_POLICY")
                .map(|s| norm_policy_name(s, "drop"))
                .unwrap_or_else(|| "drop".into()),
        };
        let ipv6 = dflt.get("IPV6").map(|s| s == "yes").unwrap_or(true);
        (enabled, logging, defaults, ipv6)
    };
    let mut categories = saved_cats.clone();
    let mut networks = Vec::new();
    for (name, st) in nets {
        let cat = saved_cats
            .get(&name)
            .cloned()
            .unwrap_or_else(|| "public".to_string());
        categories.insert(name.clone(), cat.clone());
        networks.push(NetworkItem {
            name,
            state: st,
            category: cat,
        });
    }
    let mut profiles = Vec::new();
    let mut seen_profiles = BTreeSet::new();
    for dir in apps_dirs {
        for p in read_app_profiles(dir) {
            if seen_profiles.insert(p.name.clone()) {
                profiles.push(p);
            }
        }
    }
    FirewallState {
        service: None,
        enabled,
        // Never fabricate "active" from config files when Firewall1 live status is unreachable.
        status: "unknown".into(),
        logging,
        defaults,
        ipv6,
        networks,
        categories,
        rules: None,
        builtin: Vec::new(),
        profiles,
        block_all: BlockAll::default(),
        kill_switch: KillSwitch::default(),
        note: if note.is_empty() {
            "the rules need the firewall service (re-run the NFUA OS system setup): nftables ruleset access is root-only".into()
        } else {
            note.to_string()
        },
    }
}

pub fn read_kv(path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return out;
    };
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = l.split_once('=') {
            let val = v.trim().trim_matches('"').trim_matches('\'');
            out.insert(k.trim().to_string(), val.to_string());
        }
    }
    out
}

fn read_interfaces(sys_net: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(sys_net) else {
        return out;
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n != "lo")
        .collect();
    names.sort();
    for name in names {
        let st = fs::read_to_string(sys_net.join(&name).join("operstate"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".into());
        out.push((name, st));
    }
    out
}

pub fn read_app_profiles(apps_dir: &Path) -> Vec<AppProfile> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(apps_dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    paths.sort();
    for path in paths {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let ours = fname.starts_with("nfua-fw-");
        let mut cur_sec: Option<String> = None;
        let mut kvs: HashMap<String, String> = HashMap::new();
        let flush = |sec: Option<String>, kvs: &mut HashMap<String, String>, out: &mut Vec<AppProfile>| {
            if let Some(name) = sec {
                let title = kvs.remove("title").unwrap_or_else(|| name.clone());
                let description = kvs.remove("description").unwrap_or_default();
                let ports = kvs.remove("ports").unwrap_or_default();
                let lan_only = LAN_ONLY_PROFILES.contains(&name.as_str());
                out.push(AppProfile {
                    name,
                    title,
                    description,
                    ports,
                    file: fname.clone(),
                    ours,
                    lan_only,
                });
            }
            kvs.clear();
        };
        for line in text.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') || l.starts_with(';') {
                continue;
            }
            if l.starts_with('[') && l.ends_with(']') {
                flush(cur_sec.take(), &mut kvs, &mut out);
                cur_sec = Some(l[1..l.len() - 1].trim().to_string());
            } else if let Some((k, v)) = l.split_once('=') {
                kvs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        flush(cur_sec.take(), &mut kvs, &mut out);
    }
    out
}

// ---------------------------------------------------------------------------
// Network info, listeners, verdicts & Turn-on plan
// ---------------------------------------------------------------------------

pub fn network_info() -> HashMap<String, NetInfo> {
    if let Some(path) = fw_env("NETINFO") {
        if let Ok(text) = fs::read_to_string(path) {
            if let Ok(map) = serde_json::from_str::<HashMap<String, NetInfo>>(&text) {
                return map;
            }
        }
    }
    let mut out: HashMap<String, NetInfo> = HashMap::new();
    let addr_json = run_ip_json(&["addr"]);
    for link in addr_json {
        let Some(name) = link.get("ifname").and_then(Value::as_str) else {
            continue;
        };
        if name.is_empty() || name == "lo" {
            continue;
        }
        let mut nets = Vec::new();
        let mut addrs = Vec::new();
        if let Some(arr) = link.get("addr_info").and_then(Value::as_array) {
            for a in arr {
                if a.get("family").and_then(Value::as_str) == Some("inet") {
                    if let (Some(local), Some(plen)) = (
                        a.get("local").and_then(Value::as_str),
                        a.get("prefixlen").and_then(Value::as_u64),
                    ) {
                        addrs.push(local.to_string());
                        if let Ok(v4) = local.parse::<Ipv4Addr>() {
                            let p = (plen as u8).min(32);
                            let mask = if p == 0 { 0u32 } else { !0u32 << (32 - p) };
                            let net = Ipv4Addr::from(u32::from(v4) & mask);
                            nets.push(format!("{net}/{p}"));
                        }
                    }
                }
            }
        }
        let state = link
            .get("operstate")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        out.insert(
            name.to_string(),
            NetInfo {
                name: name.to_string(),
                networks: nets,
                addresses: addrs,
                state,
                gateway: String::new(),
            },
        );
    }
    for r in run_ip_json(&["route", "show", "default"]) {
        if let Some(dev) = r.get("dev").and_then(Value::as_str) {
            if let Some(entry) = out.get_mut(dev) {
                entry.gateway = r
                    .get("gateway")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
            }
        }
    }
    out
}

fn run_ip_json(args: &[&str]) -> Vec<Value> {
    let mut cmd = Command::new("ip");
    cmd.arg("-j").args(args);
    let Ok(out) = cmd.output() else {
        return Vec::new();
    };
    serde_json::from_slice::<Vec<Value>>(&out.stdout).unwrap_or_default()
}

pub fn private_lan(
    state: &FirewallState,
    info: &HashMap<String, NetInfo>,
) -> (Option<String>, Option<String>) {
    for n in &state.networks {
        if n.category == "private" && n.state == "up" {
            let lan = info
                .get(&n.name)
                .and_then(|i| i.networks.first().cloned());
            return (Some(n.name.clone()), lan);
        }
    }
    (None, None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListeningApp {
    pub exe: String,
    pub name: String,
    pub ports: Vec<(String, u16)>,
    pub summary: String,
}

/// Group non-loopback listening sockets owned by the user's own readable processes into apps.
pub fn listening_apps() -> Vec<ListeningApp> {
    let mut by_exe: BTreeMap<String, (String, BTreeSet<(String, u16)>)> = BTreeMap::new();
    for s in listeners() {
        if s.scope == "loopback" {
            continue;
        }
        let Some(pid) = s.pid else {
            continue;
        };
        let Ok(exe_pb) = fs::read_link(format!("/proc/{pid}/exe")) else {
            continue;
        };
        let exe = exe_pb.to_string_lossy().to_string();
        if exe.is_empty() {
            continue;
        }
        let name = if s.process.is_empty() {
            exe_pb
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| exe.clone())
        } else {
            s.process.clone()
        };
        let entry = by_exe.entry(exe).or_insert_with(|| (name, BTreeSet::new()));
        entry.1.insert((s.proto.to_ascii_lowercase(), s.port));
    }
    by_exe
        .into_iter()
        .map(|(exe, (name, pset))| {
            let ports: Vec<(String, u16)> = pset.into_iter().collect();
            let summary = ports
                .iter()
                .map(|(pr, pt)| format!("{} {pt}", pr.to_ascii_uppercase()))
                .collect::<Vec<_>>()
                .join(", ");
            ListeningApp {
                exe,
                name,
                ports,
                summary,
            }
        })
        .collect()
}

/// Collapse a list of `(proto, port)` pairs into `(protocol_key, comma_separated_ports)`.
pub fn summarize_proto_ports(pairs: &[(String, u16)]) -> (String, String) {
    if pairs.is_empty() {
        return ("any".into(), String::new());
    }
    let mut protos: BTreeSet<&str> = BTreeSet::new();
    let mut ports: BTreeSet<u16> = BTreeSet::new();
    for (pr, pt) in pairs {
        let p = pr.to_ascii_lowercase();
        if p == "tcp" {
            protos.insert("tcp");
        } else if p == "udp" {
            protos.insert("udp");
        }
        ports.insert(*pt);
    }
    let proto = if protos.len() == 1 {
        (*protos.iter().next().unwrap()).to_string()
    } else {
        "any".to_string()
    };
    let csv = ports
        .into_iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    (proto, csv)
}

/// Look up currently listening non-loopback ports for an executable path (or basename).
pub fn program_ports(exe_path: &str) -> (String, String) {
    let want = exe_path.trim();
    if want.is_empty() {
        return ("any".into(), String::new());
    }
    let want_canon = fs::canonicalize(want)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| want.to_string());
    let apps = listening_apps();
    for app in &apps {
        let app_canon = fs::canonicalize(&app.exe)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| app.exe.clone());
        if app.exe == want || app_canon == want_canon {
            return summarize_proto_ports(&app.ports);
        }
    }
    let base = Path::new(want)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if !base.is_empty() {
        for app in &apps {
            if app.name.eq_ignore_ascii_case(base) {
                return summarize_proto_ports(&app.ports);
            }
        }
    }
    ("any".into(), String::new())
}

pub fn listeners() -> Vec<ListeningSocket> {
    let text = if let Some(path) = fw_env("LISTENERS") {
        fs::read_to_string(path).unwrap_or_default()
    } else {
        Command::new("ss")
            .args(["-H", "-l", "-n", "-t", "-u", "-p"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    };
    parse_ss_listeners(&text)
}

pub fn parse_ss_listeners(text: &str) -> Vec<ListeningSocket> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<(String, u16, String, String)> = BTreeSet::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 5 {
            continue;
        }
        let proto = parts[0].to_string();
        let local = parts[4];
        let Some((addr_raw, port_raw)) = local.rsplit_once(':') else {
            continue;
        };
        if port_raw == "*" {
            continue;
        }
        let Ok(port) = port_raw.parse::<u16>() else {
            continue;
        };
        let addr = addr_raw
            .trim_start_matches('[')
            .trim_end_matches(']')
            .split('%')
            .next()
            .unwrap_or(addr_raw)
            .to_string();

        let rest = parts.get(6..).map(|s| s.join(" ")).unwrap_or_default();
        let (process, pid) = parse_ss_users(&rest);
        let scope = if let Ok(ip) = addr.parse::<IpAddr>() {
            if ip.is_loopback() {
                "loopback"
            } else if ip.is_multicast() {
                "multicast"
            } else {
                "network"
            }
        } else {
            "network"
        }
        .to_string();

        let key = (proto.clone(), port, scope.clone(), process.clone());
        if seen.insert(key) {
            out.push(ListeningSocket {
                proto,
                address: addr,
                port,
                process,
                pid,
                scope,
            });
        }
    }
    out
}

fn parse_ss_users(s: &str) -> (String, Option<u32>) {
    let Some(q1) = s.find('"') else {
        return (String::new(), None);
    };
    let after = &s[q1 + 1..];
    let Some(q2) = after.find('"') else {
        return (String::new(), None);
    };
    let name = after[..q2].to_string();
    let pid = after[q2 + 1..]
        .find("pid=")
        .and_then(|idx| {
            let tail = &after[q2 + 1 + idx + 4..];
            let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u32>().ok()
        });
    (name, pid)
}

pub fn profile_ports(profiles: &[AppProfile], name: &str) -> Vec<(String, String)> {
    let Some(p) = profiles.iter().find(|x| x.name == name) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for part in p.ports.split('|') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (num, proto) = part.split_once('/').unwrap_or((part, "any"));
        if !num.is_empty() {
            out.push((num.to_string(), proto.to_string()));
        }
    }
    out
}

pub fn ports_contain(spec: &str, port: u16) -> bool {
    if spec.is_empty() {
        return true;
    }
    for part in spec.split(',') {
        let (a, b) = part.split_once(':').unwrap_or((part, part));
        if let (Ok(lo), Ok(hi)) = (a.trim().parse::<u16>(), b.trim().parse::<u16>()) {
            if port >= lo && port <= hi {
                return true;
            }
        }
    }
    false
}

fn rule_matches_in_port(rule: &FwRule, proto: &str, port: u16, profiles: &[AppProfile]) -> bool {
    if rule.direction != "in" {
        return false;
    }
    if !rule.app.is_empty() {
        return profile_ports(profiles, &rule.app)
            .iter()
            .any(|(num, pp)| (pp == proto || pp == "any") && ports_contain(num, port));
    }
    if rule.protocol != "any" && rule.protocol != proto {
        return false;
    }
    ports_contain(&rule.local_ports, port)
}

fn rule_lets_in(rule: &FwRule, proto: &str, port: u16, profiles: &[AppProfile]) -> bool {
    matches!(rule.action.as_str(), "allow" | "limit")
        && rule_matches_in_port(rule, proto, port, profiles)
}

fn rule_blocks_in(rule: &FwRule, proto: &str, port: u16, profiles: &[AppProfile]) -> bool {
    matches!(rule.action.as_str(), "deny" | "reject")
        && !rule.id.starts_with("block-all-")
        && rule_matches_in_port(rule, proto, port, profiles)
}

fn is_unrestricted_remote(r: &FwRule) -> bool {
    r.remote_addresses.is_empty()
        || r.remote_addresses
            .iter()
            .any(|a| matches!(a.as_str(), "0.0.0.0/0" | "::/0"))
}

fn rule_covers_profile(r: &FwRule, profile: &str) -> bool {
    r.profiles.is_empty() || r.profiles.iter().any(|p| p == profile)
}

pub fn verdicts(state: &FirewallState, socks: &[ListeningSocket]) -> Vec<SocketVerdict> {
    let live_active = state.is_live_active();
    let default_open = matches!(state.defaults.incoming.as_str(), "allow" | "accept");
    let active_rules: Vec<&FwRule> = state
        .rules
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|r| r.enabled && matches!(r.status.as_str(), "active" | ""))
        .collect();
    let block_priv =
        state.block_all.private || active_rules.iter().any(|r| r.id == "block-all-private");
    let block_pub =
        state.block_all.public || active_rules.iter().any(|r| r.id == "block-all-public");
    let has_priv = state.networks.iter().any(|n| n.category == "private");
    let has_pub = state.networks.iter().any(|n| n.category != "private");
    let open_priv = has_priv && !block_priv;
    // Unknown/absent networks default to public (hotplug-safe).
    let open_pub = (has_pub || !has_priv) && !block_pub;
    let all_blocked = !open_priv && !open_pub;

    let mut out = Vec::with_capacity(socks.len());
    for s in socks {
        let (verdict, why) = if s.scope == "loopback" {
            (
                "not affected".to_string(),
                "only this PC can reach it (loopback)".to_string(),
            )
        } else if !live_active {
            if state.status == "inactive" {
                ("allowed".to_string(), "the firewall is off".to_string())
            } else {
                (
                    "unknown".to_string(),
                    "firewall live status could not be verified".to_string(),
                )
            }
        } else if matches!((s.proto.as_str(), s.port), ("udp", 68 | 546)) {
            // DHCP / DHCPv6 client rules sit strictly above block-all-* in chain input.
            (
                "allowed".to_string(),
                before_rule_reason(&s.proto, s.port)
                    .unwrap_or("DHCP client")
                    .to_string(),
            )
        } else if all_blocked {
            (
                "blocked".to_string(),
                "Block all incoming connections is on".to_string(),
            )
        } else {
            // Explicit inbound deny/reject rules take strict precedence over allow/limit and default_open.
            let uncond_denies: Vec<&FwRule> = active_rules
                .iter()
                .copied()
                .filter(|r| {
                    rule_blocks_in(r, &s.proto, s.port, &state.profiles)
                        && r.interface.is_empty()
                        && r.remote_addresses.is_empty()
                })
                .collect();
            let deny_priv_rule = uncond_denies.iter().copied().find(|r| rule_covers_profile(r, "private"));
            let deny_pub_rule = uncond_denies.iter().copied().find(|r| rule_covers_profile(r, "public"));
            let eff_open_priv = open_priv && deny_priv_rule.is_none();
            let eff_open_pub = open_pub && deny_pub_rule.is_none();

            if !eff_open_priv && !eff_open_pub {
                let first = deny_priv_rule.or(deny_pub_rule).or_else(|| uncond_denies.first().copied());
                (
                    "blocked".to_string(),
                    match first {
                        Some(r) => format!("blocked by the rule \u{201c}{}\u{201d}", r.name),
                        None => "Block all incoming connections is on".to_string(),
                    },
                )
            } else if default_open {
                (
                    "allowed".to_string(),
                    "default incoming policy allows connections".to_string(),
                )
            } else if let Some(bwhy) = before_rule_reason(&s.proto, s.port) {
                ("allowed".to_string(), bwhy.to_string())
            } else {
                let hit: Vec<&FwRule> = active_rules
                    .iter()
                    .copied()
                    .filter(|r| {
                        rule_lets_in(r, &s.proto, s.port, &state.profiles)
                            && ((eff_open_priv && rule_covers_profile(r, "private"))
                                || (eff_open_pub && rule_covers_profile(r, "public")))
                    })
                    .collect();
                let open_all: Vec<&FwRule> = hit
                    .iter()
                    .copied()
                    .filter(|r| is_unrestricted_remote(r))
                    .collect();
                if let Some(first) = open_all.first() {
                    (
                        "allowed".to_string(),
                        format!("by the rule \u{201c}{}\u{201d}", first.name),
                    )
                } else if !hit.is_empty() {
                    let list: Vec<String> = hit
                        .iter()
                        .take(3)
                        .map(|r| {
                            format!(
                                "{} (\u{201c}{}\u{201d})",
                                r.remote_addresses.join(", "),
                                r.name
                            )
                        })
                        .collect();
                    (
                        "blocked, except from some addresses".to_string(),
                        format!("allowed only from {}", list.join("; ")),
                    )
                } else {
                    (
                        "blocked".to_string(),
                        format!("no rule allows {} {} in", s.proto.to_ascii_uppercase(), s.port),
                    )
                }
            }
        };
        out.push(SocketVerdict {
            proto: s.proto.clone(),
            address: s.address.clone(),
            port: s.port,
            process: s.process.clone(),
            pid: s.pid,
            scope: s.scope.clone(),
            verdict,
            why,
        });
    }
    out
}

fn before_rule_reason(proto: &str, port: u16) -> Option<&'static str> {
    match (proto, port) {
        ("udp", 5353) => Some("mDNS (built-in rule)"),
        ("udp", 68) => Some("DHCP client (built-in rule)"),
        ("udp", 1900) => Some("SSDP multicast (built-in rule)"),
        ("udp", 546) => Some("DHCPv6 client (built-in rule)"),
        _ => None,
    }
}

pub fn turn_on_plan(
    state: &FirewallState,
    trusted: &[(String, String)],
    info: &HashMap<String, NetInfo>,
) -> Vec<PlanItem> {
    let (iface, lan) = private_lan(state, info);
    let prof_names: BTreeSet<&str> = state.profiles.iter().map(|p| p.name.as_str()).collect();
    // Never fall back to ["private", "public"] on Public Wi-Fi: keep LAN/peer rules scoped to Private.
    let lan_profile: Vec<String> = vec!["private".into()];
    let on_clause = iface
        .as_deref()
        .map(|i| format!("in on {i} "))
        .unwrap_or_default();

    let mut plan = Vec::new();
    if prof_names.contains("Torrent Client") {
        let port_str = profile_ports(&state.profiles, "Torrent Client")
            .first()
            .map(|(n, _)| n.clone())
            .unwrap_or_else(|| "51413".into());
        let fields = json!({
            "name": "Torrent Client",
            "group": "Allowed apps",
            "app": "Torrent Client",
            "profiles": lan_profile,
            "description": format!("Incoming torrent peers (TCP and UDP {port_str})")
        });
        let exists = has_equivalent(state, "in", "allow", "any", "", "", "Torrent Client", &[]);
        plan.push(PlanItem {
            key: "torrent".into(),
            title: format!("Torrent client: incoming TCP and UDP {port_str} from anywhere (its peers)"),
            why: "Without it other peers cannot connect to you; downloads still work, slower.".into(),
            on: iface.is_some(),
            exists,
            fields,
            also: None,
            commands: vec![format!("ufw allow {on_clause}to any app 'Torrent Client' comment 'Torrent Client'")],
        });
    }
    if let Some(ref lan_cidr) = lan {
        let fields = json!({
            "name": "UPnP SSDP multicast discovery",
            "group": "Network discovery",
            "protocol": "udp",
            "local_ports": "1900",
            "local_addresses": "239.255.255.250",
            "remote_addresses": lan_cidr,
            "profiles": lan_profile,
        });
        let exists = has_equivalent(
            state,
            "in",
            "allow",
            "udp",
            "1900",
            "",
            "",
            std::slice::from_ref(lan_cidr),
        );
        plan.push(PlanItem {
            key: "upnp".into(),
            title: format!(
                "UPnP / SSDP multicast discovery: incoming UDP 1900 from {lan_cidr} to 239.255.255.250"
            ),
            why: "Scoped strictly to SSDP multicast destination port 1900; ufw before.rules already covers multicast discovery on most LANs.".into(),
            on: false,
            exists,
            fields,
            also: None,
            commands: vec![format!(
                "ufw allow {on_clause}proto udp from {lan_cidr} to 239.255.255.250 port 1900 comment 'UPnP SSDP multicast discovery'"
            )],
        });
        for (name, addr) in trusted {
            let fields = json!({
                "name": name,
                "group": "Trusted LAN hosts",
                "remote_addresses": addr,
                "profiles": lan_profile,
            });
            let exists = has_equivalent(
                state,
                "in",
                "allow",
                "any",
                "",
                "",
                "",
                std::slice::from_ref(addr),
            );
            plan.push(PlanItem {
                key: format!("host:{addr}"),
                title: format!("{name} ({addr}): all incoming \u{2014} the whole host, every port and protocol"),
                why: format!("Everything {name} starts towards this PC is let in."),
                on: true,
                exists,
                fields,
                also: None,
                commands: vec![format!("ufw allow {on_clause}from {addr} to any comment '{name}'")],
            });
        }
        if prof_names.contains("Game Store Streaming") {
            let fields = json!({
                "name": "Game Store Streaming",
                "group": "Allowed apps",
                "app": "Game Store Streaming",
                "remote_addresses": lan_cidr,
                "profiles": lan_profile,
            });
            let also = if prof_names.contains("Game Store LAN Transfers") {
                Some(json!({
                    "name": "Game Store LAN Transfers",
                    "group": "Allowed apps",
                    "app": "Game Store LAN Transfers",
                    "remote_addresses": lan_cidr,
                    "profiles": lan_profile,
                }))
            } else {
                None
            };
            let exists = has_equivalent(
                state,
                "in",
                "allow",
                "any",
                "",
                "",
                "Game Store Streaming",
                std::slice::from_ref(lan_cidr),
            );
            let mut cmds = vec![format!(
                "ufw allow {on_clause}from {lan_cidr} to any app 'Game Store Streaming' comment 'Game Store Streaming'"
            )];
            if also.is_some() {
                cmds.push(format!(
                    "ufw allow {on_clause}from {lan_cidr} to any app 'Game Store LAN Transfers' comment 'Game Store LAN Transfers'"
                ));
            }
            plan.push(PlanItem {
                key: "gamestore".into(),
                title: format!("Game store streaming and LAN game transfers: incoming from {lan_cidr} only"),
                why: "Only needed when another device streams games from, or copies games from, this PC.".into(),
                on: false,
                exists,
                fields,
                also,
                commands: cmds,
            });
        }
        let fields = json!({
            "name": "Torrent Client Local Service Discovery",
            "group": "Allowed apps",
            "protocol": "udp",
            "local_ports": "6771",
            "local_addresses": "239.192.152.143",
            "profiles": lan_profile,
        });
        let exists = has_equivalent(state, "in", "allow", "udp", "6771", "", "", &[]);
        plan.push(PlanItem {
            key: "lsd".into(),
            title: "Torrent client Local Service Discovery: incoming UDP 6771 to the multicast group 239.192.152.143".into(),
            why: "Finds peers on the same network; rarely matters at home.".into(),
            on: false,
            exists,
            fields,
            also: None,
            commands: vec![format!(
                "ufw allow {on_clause}proto udp from any to 239.192.152.143 port 6771 comment 'Torrent Client Local Service Discovery'"
            )],
        });
    }
    plan
}

#[allow(clippy::too_many_arguments)]
fn has_equivalent(
    state: &FirewallState,
    dir: &str,
    action: &str,
    proto: &str,
    lports: &str,
    rports: &str,
    app: &str,
    raddrs: &[String],
) -> bool {
    let mut want_ra: Vec<&str> = raddrs.iter().map(String::as_str).collect();
    want_ra.sort_unstable();
    for r in state.rules.as_deref().unwrap_or(&[]) {
        if !r.enabled {
            continue;
        }
        if r.direction == dir
            && r.action == action
            && r.protocol == proto
            && r.local_ports == lports
            && r.remote_ports == rports
            && r.app == app
        {
            let mut got_ra: Vec<&str> = r.remote_addresses.iter().map(String::as_str).collect();
            got_ra.sort_unstable();
            if got_ra == want_ra {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Table rows (classic columns) & Allowed apps rows
// ---------------------------------------------------------------------------

pub fn profile_text(profiles: &[String]) -> String {
    let has_priv = profiles.iter().any(|p| p == "private");
    let has_pub = profiles.iter().any(|p| p == "public");
    if has_priv && has_pub {
        return "All".into();
    }
    profiles
        .iter()
        .map(|p| match p.as_str() {
            "private" => "Private",
            "public" => "Public",
            other => other,
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn action_text(action: &str) -> &'static str {
    match action {
        "allow" => "Allow",
        "deny" => "Block",
        "reject" => "Block (reject)",
        "limit" => "Allow (rate-limited)",
        _ => "Allow",
    }
}

pub fn status_note(status: &str) -> &'static str {
    match status {
        "active" | "disabled" => "",
        "waiting" => "no network of this type is connected",
        "missing" => "removed outside this window: Disable and Enable it to make it again",
        "stale" => "the networks changed: Disable and Enable it to apply it again",
        _ => "",
    }
}

pub fn protocol_text(rule: &FwRule, profiles: &[AppProfile]) -> String {
    if !rule.app.is_empty() {
        let mut set = BTreeSet::new();
        for (_, pp) in profile_ports(profiles, &rule.app) {
            set.insert(pp.to_ascii_uppercase());
        }
        if set.is_empty() {
            return "Any".into();
        }
        return set.into_iter().collect::<Vec<_>>().join(" + ");
    }
    match rule.protocol.as_str() {
        "any" | "" => "Any".into(),
        "tcp" => "TCP".into(),
        "udp" => "UDP".into(),
        other => other.to_string(),
    }
}

pub fn ports_text(rule: &FwRule, local: bool, profiles: &[AppProfile]) -> String {
    if local && !rule.app.is_empty() {
        let mut set = BTreeSet::new();
        for (num, _) in profile_ports(profiles, &rule.app) {
            set.insert(num);
        }
        if set.is_empty() {
            return "Any".into();
        }
        return set.into_iter().collect::<Vec<_>>().join(", ");
    }
    let v = if local {
        &rule.local_ports
    } else {
        &rule.remote_ports
    };
    if v.is_empty() {
        "Any".into()
    } else {
        v.replace(',', ", ")
    }
}

pub fn rule_to_row(rule: &FwRule, profiles: &[AppProfile]) -> RuleRow {
    let st = if rule.status.is_empty() {
        "active".to_string()
    } else {
        rule.status.clone()
    };
    let program = if !rule.program.is_empty() {
        rule.program.clone()
    } else if !rule.app.is_empty() {
        format!("(profile {})", rule.app)
    } else {
        "Any".into()
    };
    let local_address = if rule.local_addresses.is_empty() {
        "Any".into()
    } else {
        rule.local_addresses.join(", ")
    };
    let remote_address = if rule.remote_addresses.is_empty() {
        "Any".into()
    } else {
        rule.remote_addresses.join(", ")
    };
    let kind = if matches!(rule.action.as_str(), "deny" | "reject") {
        "block"
    } else {
        "allow"
    };
    let readonly =
        rule.route || rule.id.starts_with("block-all-") || rule.id.starts_with("killswitch-");
    RuleRow {
        id: rule.id.clone(),
        name: rule.name.clone(),
        group: rule.group.clone(),
        profile: profile_text(&rule.profiles),
        enabled: if rule.enabled { "Yes" } else { "No" }.into(),
        action: action_text(&rule.action).into(),
        program,
        local_address,
        remote_address,
        protocol: protocol_text(rule, profiles),
        local_port: ports_text(rule, true, profiles),
        remote_port: ports_text(rule, false, profiles),
        interface: rule.interface.clone(),
        origin: rule.origin.clone(),
        note: status_note(&st).into(),
        status: st,
        kind: kind.into(),
        readonly,
    }
}

/// Group of the built-in rules (loopback, DHCP, mDNS…); shown through `crate::group_ui`.
pub const CORE_GROUP: &str = "Core Networking (built-in rules)";

pub fn builtin_to_row(b: &BuiltinRule) -> RuleRow {
    RuleRow {
        id: format!("builtin:{}", b.name),
        name: b.name.clone(),
        group: CORE_GROUP.into(),
        profile: "All".into(),
        enabled: "Yes".into(),
        action: "Allow".into(),
        program: "System".into(),
        local_address: "Any".into(),
        remote_address: "Any".into(),
        protocol: b.protocol.clone(),
        local_port: if b.local_ports.is_empty() {
            "Any".into()
        } else {
            b.local_ports.clone()
        },
        remote_port: if b.remote_ports.is_empty() {
            "Any".into()
        } else {
            b.remote_ports.clone()
        },
        interface: String::new(),
        origin: "builtin".into(),
        status: "active".into(),
        note: format!("always allowed by {} (read-only)", b.file),
        kind: "allow".into(),
        readonly: true,
    }
}

pub fn rows_for_direction(state: &FirewallState, dir: &str) -> Vec<RuleRow> {
    let mut out: Vec<RuleRow> = state
        .rules
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|r| r.direction == dir)
        .map(|r| rule_to_row(r, &state.profiles))
        .collect();
    if dir == "in" {
        out.extend(state.builtin.iter().map(builtin_to_row));
    }
    out
}

pub fn allowed_apps(state: &FirewallState) -> Vec<AllowedAppRow> {
    let rules = state.rules.as_deref().unwrap_or(&[]);
    let mut out = Vec::new();
    for p in &state.profiles {
        let lan = p.lan_only;
        let mine: Vec<&FwRule> = rules
            .iter()
            .filter(|r| {
                r.app == p.name
                    && r.direction == "in"
                    && matches!(r.action.as_str(), "allow" | "limit")
                    && (r.remote_addresses.is_empty()
                        || (lan && r.remote_addresses.iter().all(|a| is_private_addr(a))))
            })
            .collect();
        let mut profs = BTreeSet::new();
        for r in mine.iter().filter(|r| r.enabled) {
            for pr in &r.profiles {
                profs.insert(pr.as_str());
            }
        }
        let mine_ids: BTreeSet<&str> = mine.iter().map(|r| r.id.as_str()).collect();
        let restricted: Vec<String> = rules
            .iter()
            .filter(|r| {
                r.app == p.name
                    && !r.remote_addresses.is_empty()
                    && r.enabled
                    && !mine_ids.contains(r.id.as_str())
            })
            .map(|r| r.name.clone())
            .collect();
        out.push(AllowedAppRow {
            key: format!("app:{}", p.name),
            name: if p.title.is_empty() {
                p.name.clone()
            } else {
                p.title.clone()
            },
            profile: p.name.clone(),
            lan_only: lan,
            private: profs.contains("private"),
            public: profs.contains("public"),
            description: p.description.clone(),
            ports: p.ports.clone(),
            file: p.file.clone(),
            ours: p.ours,
            restricted,
            rules: mine.iter().map(|r| r.id.clone()).collect(),
            program: None,
        });
    }
    for r in rules {
        if r.group == "Allowed apps" && r.app.is_empty() && r.direction == "in" {
            let desc = if !r.description.is_empty() {
                r.description.clone()
            } else {
                format!("{} {}", protocol_text(r, &state.profiles), r.local_ports)
            };
            out.push(AllowedAppRow {
                key: format!("rule:{}", r.id),
                name: r.name.clone(),
                profile: String::new(),
                lan_only: false,
                private: r.enabled && r.profiles.iter().any(|p| p == "private"),
                public: r.enabled && r.profiles.iter().any(|p| p == "public"),
                description: desc,
                ports: r.local_ports.clone(),
                file: String::new(),
                ours: true,
                restricted: Vec::new(),
                rules: vec![r.id.clone()],
                program: Some(r.program.clone()),
            });
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

pub fn lan_profile_for<'a>(
    state: &'a FirewallState,
    proto: &str,
    port: &str,
) -> Option<&'a AppProfile> {
    let want = port_set(port, proto);
    if want.is_empty() {
        return None;
    }
    state
        .profiles
        .iter()
        .find(|p| p.lan_only && port_set(&p.ports, "any") == want)
}

pub fn port_set(text: &str, default_proto: &str) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for part in text.split('|') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (ports, pr) = part.split_once('/').unwrap_or((part, default_proto));
        let protos: &[&str] = if pr.eq_ignore_ascii_case("any") {
            &["tcp", "udp"]
        } else {
            &[pr]
        };
        for &pt in protos {
            for one in ports.split(',') {
                let one = one.trim().replace('-', ":");
                if !one.is_empty() {
                    out.insert((pt.to_ascii_lowercase(), one));
                }
            }
        }
    }
    out
}

fn is_private_addr(s: &str) -> bool {
    let ip_part = s.split('/').next().unwrap_or(s);
    match ip_part.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_private() || v4.is_link_local() || v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
        Err(_) => false,
    }
}

/// Build `--list --json` payload matching Python `model.summary()` + `read_error` 1:1.
pub fn summary_json(state: &FirewallState, read_error: Option<&str>) -> Value {
    let inbound = state
        .rules
        .as_ref()
        .map(|_| rows_for_direction(state, "in"));
    let outbound = state
        .rules
        .as_ref()
        .map(|_| rows_for_direction(state, "out"));
    json!({
        "service": state.service,
        "enabled": state.enabled,
        "status": state.status,
        "logging": state.logging,
        "defaults": state.defaults,
        "networks": state.networks,
        "block_all": state.block_all,
        "kill_switch": state.kill_switch,
        "note": state.note,
        "inbound": inbound,
        "outbound": outbound,
        "allowed_apps": allowed_apps(state),
        "profiles": state.profiles,
        "read_error": read_error,
    })
}

/// Build `--scan --json` payload matching Python `run.py::scan()` 1:1.
pub fn scan_json(
    state: &FirewallState,
    read_error: Option<&str>,
    trusted: &[(String, String)],
) -> Value {
    let socks = listeners();
    let now: Vec<SocketVerdict> = verdicts(state, &socks);
    let info = network_info();
    let plan = turn_on_plan(state, trusted, &info);
    let mut sim = state.clone();
    sim.status = "active".into();
    let if_on = verdicts(&sim, &socks);
    let proposed: Vec<Value> = plan
        .iter()
        .map(|p| {
            json!({
                "key": p.key,
                "title": p.title,
                "on": p.on,
                "exists": p.exists,
                "fields": p.fields,
            })
        })
        .collect();
    json!({
        "enabled": state.enabled,
        "read_error": read_error,
        "now": now,
        "if_turned_on": if_on,
        "proposed": proposed,
    })
}

pub fn result_message(kind: &str, raw: &str) -> String {
    match kind {
        "NotAuthorized" => "NFUA Firewall could not make the change: permission was not given.".into(),
        "Dismissed" => "The permission prompt was closed: nothing was changed.".into(),
        "AutomationSession" => "Changes are refused in a window started from an automation session.".into(),
        "NotInstalled" => "The firewall service is not installed: re-run the NFUA OS system setup.".into(),
        "Refused" => crate::tr_tpl("Changes are refused here (test harness).", "Тут зміни заборонено (тестове середовище).").into(),
        // The reason itself comes from the service as it is: only the sentence before it is ours.
        "Invalid" => crate::tr_tpl("The firewall refused the request:\n\n{0}", "Брандмауер відхилив запит:\n\n{0}").replace("{0}", raw),
        "Failed" => crate::tr_tpl("ufw could not make the change:\n\n{0}", "ufw не зміг застосувати зміну:\n\n{0}").replace("{0}", raw),
        "NoReply" => crate::tr_tpl("The firewall service did not answer:\n\n{0}", "Служба брандмауера не відповіла:\n\n{0}").replace("{0}", raw),
        "Bus" => crate::tr_tpl("The system bus refused the call:\n\n{0}", "Системна шина відхилила виклик:\n\n{0}").replace("{0}", raw),
        _ => raw.to_string(),
    }
}

/// Build a canonical BTreeMap summary of columns for TSV/CSV export.
pub fn export_rows_text(cols: &[&str], rows: &[Vec<String>], csv: bool) -> String {
    let sep = if csv { "," } else { "\t" };
    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(cols.join(sep));
    for r in rows {
        if csv {
            let escaped: Vec<String> = r
                .iter()
                .map(|v| {
                    if v.contains(',') || v.contains('"') || v.contains('\n') {
                        format!("\"{}\"", v.replace('"', "\"\""))
                    } else {
                        v.clone()
                    }
                })
                .collect();
            lines.push(escaped.join(","));
        } else {
            lines.push(r.join("\t"));
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

pub fn group_list(rows: &[RuleRow]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for r in rows {
        if !r.group.is_empty() {
            set.insert(r.group.clone());
        }
    }
    set.into_iter().collect()
}

pub fn sorted_rule_rows(mut rows: Vec<RuleRow>, col: usize, asc: bool) -> Vec<RuleRow> {
    let key_of = |r: &RuleRow, c: usize| -> String {
        match c {
            0 => r.name.to_lowercase(),
            1 => r.group.to_lowercase(),
            2 => r.profile.to_lowercase(),
            3 => r.enabled.to_lowercase(),
            4 => r.action.to_lowercase(),
            5 => r.program.to_lowercase(),
            6 => r.local_address.to_lowercase(),
            7 => r.remote_address.to_lowercase(),
            8 => r.protocol.to_lowercase(),
            9 => r.local_port.to_lowercase(),
            10 => r.remote_port.to_lowercase(),
            11 => r.interface.to_lowercase(),
            _ => r.name.to_lowercase(),
        }
    };
    rows.sort_by(|a, b| {
        let ord = (key_of(a, col), a.name.to_lowercase())
            .cmp(&(key_of(b, col), b.name.to_lowercase()));
        if asc { ord } else { ord.reverse() }
    });
    rows
}

#[allow(dead_code)]
pub fn demo_mock_state(enabled: bool) -> FirewallState {
    let mut cats = HashMap::new();
    cats.insert("enp1s0".into(), if enabled { "private" } else { "public" }.into());
    let networks = vec![NetworkItem {
        name: "enp1s0".into(),
        state: "up".into(),
        category: if enabled { "private" } else { "public" }.into(),
    }];
    let profiles = vec![
        AppProfile {
            name: "CUPS".into(),
            title: "Common UNIX Printing System server".into(),
            description: "Common UNIX Printing System".into(),
            ports: "631/tcp".into(),
            file: "cups".into(),
            ours: false,
            lan_only: false,
        },
        AppProfile {
            name: "File and Printer Sharing".into(),
            title: "File and Printer Sharing".into(),
            description: "Folders shared from this PC (Samba usershares, SMB): local network only".into(),
            ports: "445/tcp".into(),
            file: "nfua-fw-sharing".into(),
            ours: true,
            lan_only: true,
        },
        AppProfile {
            name: "Game Store LAN Transfers".into(),
            title: "Game Store Local Network Transfers".into(),
            description: "Local network game transfers: local network only".into(),
            ports: "27040/tcp".into(),
            file: "nfua-fw-game-store-client".into(),
            ours: true,
            lan_only: true,
        },
        AppProfile {
            name: "Game Store Streaming".into(),
            title: "Game Store Streaming".into(),
            description: "In-home streaming: local network only".into(),
            ports: "27031:27036/udp|27036:27037/tcp".into(),
            file: "nfua-fw-game-store-client".into(),
            ours: true,
            lan_only: true,
        },
        AppProfile {
            name: "Network Discovery".into(),
            title: "Network Discovery".into(),
            description: "Lets other computers on the local network find this PC (WS-Discovery): local network only".into(),
            ports: "3702/udp|5357/tcp".into(),
            file: "nfua-fw-sharing".into(),
            ours: true,
            lan_only: true,
        },
        AppProfile {
            name: "NFUA Phone Link".into(),
            title: "NFUA Phone Link".into(),
            description: "Phone notifications, files and clipboard: local network only".into(),
            ports: "1714:1764/tcp|1714:1764/udp".into(),
            file: "nfua-fw-phonelink".into(),
            ours: true,
            lan_only: true,
        },
        AppProfile {
            name: "Torrent Client".into(),
            title: "Torrent Client".into(),
            description: "Torrent client incoming peer connections".into(),
            ports: "51413/tcp|51413/udp".into(),
            file: "nfua-fw-torrent-client".into(),
            ours: true,
            lan_only: false,
        },
    ];
    let builtin = vec![
        BuiltinRule {
            name: "DHCP client (DHCP-In)".into(),
            protocol: "UDP".into(),
            local_ports: "68".into(),
            remote_ports: "67".into(),
            family: 4,
            file: "before.rules".into(),
            raw: "-A ufw-before-input -p udp --sport 67 --dport 68 -j ACCEPT".into(),
        },
        BuiltinRule {
            name: "ICMP Destination Unreachable".into(),
            protocol: "ICMPv4".into(),
            local_ports: String::new(),
            remote_ports: String::new(),
            family: 4,
            file: "before.rules".into(),
            raw: "-A ufw-before-input -p icmp --icmp-type destination-unreachable -j ACCEPT".into(),
        },
        BuiltinRule {
            name: "Loopback (this PC to itself)".into(),
            protocol: "any".into(),
            local_ports: String::new(),
            remote_ports: String::new(),
            family: 4,
            file: "before.rules".into(),
            raw: "-A ufw-before-input -i lo -j ACCEPT".into(),
        },
        BuiltinRule {
            name: "mDNS (UDP-In)".into(),
            protocol: "UDP".into(),
            local_ports: "5353".into(),
            remote_ports: String::new(),
            family: 4,
            file: "before.rules".into(),
            raw: "-A ufw-before-input -p udp -d 224.0.0.251 --dport 5353 -j ACCEPT".into(),
        },
        BuiltinRule {
            name: "Replies to connections this PC started".into(),
            protocol: "any".into(),
            local_ports: String::new(),
            remote_ports: String::new(),
            family: 4,
            file: "before.rules".into(),
            raw: "-A ufw-before-input -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT".into(),
        },
        BuiltinRule {
            name: "SSDP / UPnP discovery (UDP-In)".into(),
            protocol: "UDP".into(),
            local_ports: "1900".into(),
            remote_ports: String::new(),
            family: 4,
            file: "before.rules".into(),
            raw: "-A ufw-before-input -p udp -d 239.255.255.250 --dport 1900 -j ACCEPT".into(),
        },
    ];
    let rules = vec![
        FwRule {
            id: "r1".into(),
            name: "File and Printer Sharing".into(),
            group: "Allowed apps".into(),
            description: "SMB local network sharing".into(),
            direction: "in".into(),
            action: "allow".into(),
            protocol: "any".into(),
            local_ports: String::new(),
            remote_ports: String::new(),
            local_addresses: vec![],
            remote_addresses: vec!["10.1.2.0/24".into()],
            profiles: vec!["private".into()],
            app: "File and Printer Sharing".into(),
            program: String::new(),
            interface: String::new(),
            origin: "nfua-firewall".into(),
            enabled: true,
            status: "active".into(),
            route: false,
        },
        FwRule {
            id: "r2".into(),
            name: "Torrent Client".into(),
            group: "Allowed apps".into(),
            description: "Incoming torrent peers".into(),
            direction: "in".into(),
            action: "allow".into(),
            protocol: "any".into(),
            local_ports: String::new(),
            remote_ports: String::new(),
            local_addresses: vec![],
            remote_addresses: vec![],
            profiles: vec!["private".into()],
            app: "Torrent Client".into(),
            program: String::new(),
            interface: String::new(),
            origin: "nfua-firewall".into(),
            enabled: true,
            status: "active".into(),
            route: false,
        },
        FwRule {
            id: "r3".into(),
            name: "NFUA Phone Link".into(),
            group: "Allowed apps".into(),
            description: "Phone Link local network".into(),
            direction: "in".into(),
            action: "allow".into(),
            protocol: "any".into(),
            local_ports: String::new(),
            remote_ports: String::new(),
            local_addresses: vec![],
            remote_addresses: vec!["10.1.2.0/24".into()],
            profiles: vec!["private".into()],
            app: "NFUA Phone Link".into(),
            program: String::new(),
            interface: String::new(),
            origin: "nfua-firewall".into(),
            enabled: false,
            status: "disabled".into(),
            route: false,
        },
        FwRule {
            id: "r4".into(),
            name: "UPnP discovery replies".into(),
            group: "Network discovery".into(),
            description: String::new(),
            direction: "in".into(),
            action: "allow".into(),
            protocol: "udp".into(),
            local_ports: "1900".into(),
            remote_ports: String::new(),
            local_addresses: vec!["239.255.255.250".into()],
            remote_addresses: vec!["10.1.2.0/24".into()],
            profiles: vec!["private".into()],
            app: String::new(),
            program: String::new(),
            interface: String::new(),
            origin: "nfua-firewall".into(),
            enabled: true,
            status: "active".into(),
            route: false,
        },
    ];
    let _unused: BTreeMap<String, String> = BTreeMap::new();
    FirewallState {
        service: Some("1.0".into()),
        enabled,
        status: if enabled { "active" } else { "inactive" }.into(),
        logging: "low".into(),
        defaults: Defaults::default(),
        ipv6: true,
        networks,
        categories: cats,
        rules: Some(rules),
        builtin,
        profiles,
        block_all: BlockAll::default(),
        kill_switch: KillSwitch::default(),
        note: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_calls_are_bounded() {
        // A reply that never comes ends at the deadline.
        let t0 = Instant::now();
        assert_eq!(with_deadline(std::future::pending::<u8>(), Duration::from_millis(60)), None);
        let took = t0.elapsed();
        assert!(took >= Duration::from_millis(60) && took < Duration::from_secs(5), "{took:?}");
        // A quick reply wins and does not wait for the deadline.
        let t0 = Instant::now();
        assert_eq!(with_deadline(std::future::ready(7u8), CHANGE_TIMEOUT), Some(7));
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert!(READ_TIMEOUT < CHANGE_TIMEOUT && READ_TIMEOUT.as_secs() <= 10);
    }

    #[test]
    fn test_port_validation() {
        assert_eq!(check_ports("").unwrap(), "");
        assert_eq!(check_ports("any").unwrap(), "");
        assert_eq!(check_ports("80, 443, 8000-8010").unwrap(), "80,443,8000:8010");
        assert!(check_ports("0").is_err());
        assert!(check_ports("65536").is_err());
        assert!(check_ports("8010-8000").is_err());
        assert!(check_ports("1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16").is_err());
    }

    #[test]
    fn test_address_validation() {
        assert_eq!(check_addresses("any").unwrap(), Vec::<String>::new());
        assert_eq!(
            check_addresses("10.1.2.5/24, 192.0.2.10/32").unwrap(),
            vec!["10.1.2.0/24", "192.0.2.10"]
        );
        assert!(check_addresses("not-an-ip").is_err());
    }

    #[test]
    fn test_allow_port_parsing() {
        let spec = parse_allow_port("any/1714-1764", "Phone Link", "").unwrap();
        assert_eq!(spec.proto, "any");
        assert_eq!(spec.port, "1714:1764");
        assert_eq!(spec.name, "Phone Link");
        assert!(parse_allow_port("icmp/80", "", "").is_err());
        assert!(parse_allow_port("tcp/80", "bad'name", "").is_err());
        assert!(parse_allow_port("tcp/80", "ok", "relative/path").is_err());
    }

    #[test]
    fn test_ss_listener_parser_and_verdicts() {
        let sample = "\
udp   UNCONN 0 0 127.0.0.1:53 0.0.0.0:* users:((\"dns\",pid=100,fd=4))\n\
udp   UNCONN 0 0 0.0.0.0:5353 0.0.0.0:* users:((\"avahi-daemon\",pid=200,fd=5))\n\
tcp   LISTEN 0 128 0.0.0.0:51413 0.0.0.0:* users:((\"torrent-client\",pid=300,fd=6))\n\
tcp   LISTEN 0 128 0.0.0.0:27036 0.0.0.0:* users:((\"game-store\",pid=400,fd=7))\n";
        let socks = parse_ss_listeners(sample);
        assert_eq!(socks.len(), 4);
        assert_eq!(socks[0].scope, "loopback");
        assert_eq!(socks[2].process, "torrent-client");
        assert_eq!(socks[2].pid, Some(300));
        let st = demo_mock_state(true);
        let vs = verdicts(&st, &socks);
        assert_eq!(vs[0].verdict, "not affected");
        assert_eq!(vs[1].verdict, "allowed");
        assert_eq!(vs[2].verdict, "allowed"); // Torrent Client rule
        assert_eq!(vs[3].verdict, "blocked");
    }

    #[test]
    fn test_summary_and_allowed_apps() {
        let st = demo_mock_state(true);
        let apps = allowed_apps(&st);
        assert!(apps.iter().any(|a| a.name == "Torrent Client" && a.private && !a.public));
        assert!(apps.iter().any(|a| a.name == "NFUA Phone Link" && !a.private && a.lan_only));
        let j = summary_json(&st, None);
        assert_eq!(j["enabled"], true);
        assert!(j["inbound"].as_array().unwrap().len() >= 10);
        assert!(j["read_error"].is_null());
    }

    #[test]
    fn test_lan_profile_detection_for_phone_link() {
        let st = demo_mock_state(true);
        let hit = lan_profile_for(&st, "any", "1714:1764");
        assert_eq!(hit.map(|p| p.name.as_str()), Some("NFUA Phone Link"));
        assert!(lan_profile_for(&st, "tcp", "8080").is_none());
    }

    #[test]
    fn test_export_csv_and_tsv() {
        let txt = export_rows_text(
            &["Name", "Action"],
            &[vec!["Web, \"Main\"".into(), "Allow".into()]],
            true,
        );
        assert_eq!(txt, "Name,Action\n\"Web, \"\"Main\"\"\",Allow\n");
    }

    #[test]
    fn test_summarize_proto_ports_and_update_app_profile_gate() {
        assert_eq!(
            summarize_proto_ports(&[("tcp".into(), 8080), ("tcp".into(), 8443)]),
            ("tcp".into(), "8080, 8443".into())
        );
        assert_eq!(
            summarize_proto_ports(&[("tcp".into(), 51413), ("udp".into(), 51413)]),
            ("any".into(), "51413".into())
        );
        assert_eq!(summarize_proto_ports(&[]), ("any".into(), String::new()));

        // Verify FwClient::update_app_profile respects the read-only gate without ever
        // connecting to the live system D-Bus or triggering polkit AllowInteractiveAuth.
        struct ReadOnlyGuard(bool);
        impl Drop for ReadOnlyGuard {
            fn drop(&mut self) {
                TEST_FORCE_READONLY.with(|c| c.set(self.0));
            }
        }
        let prev = TEST_FORCE_READONLY.with(|c| c.replace(true));
        let _guard = ReadOnlyGuard(prev);
        assert!(change_gate().is_some(), "explicit test read-only gate must be active");
        let client = FwClient { address: None };
        let err = client
            .update_app_profile("TestApp", "8080/tcp")
            .expect_err("gated update_app_profile must refuse before D-Bus connect");
        assert_eq!(err.kind, "AutomationSession");
    }

    #[test]
    fn test_log_line_cannot_forge_columns_or_lines() {
        let line = format_log_line("2026-12-04 10:00:00", "Rule\tX", "ok\r\nFAKE", "a\nb\tc");
        assert_eq!(line, "2026-12-04 10:00:00\tRule X\tok  FAKE\ta b c\n");
        assert_eq!(line.matches('\n').count(), 1);
        assert_eq!(line.matches('\t').count(), 3);
        assert_eq!(format_log_line("t", "w", "r", ""), "t\tw\tr\n");
    }

    #[test]
    fn test_read_text_capped_refuses_oversized_missing_and_binary_files() {
        let dir = std::env::temp_dir().join(format!("nfua-firewall-cap-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let ok = dir.join("ok.json");
        fs::write(&ok, "{\"rules\": []}").unwrap();
        assert_eq!(read_text_capped(&ok, 64).unwrap(), "{\"rules\": []}");
        let big = dir.join("big.json");
        fs::write(&big, vec![b' '; 65]).unwrap();
        assert!(read_text_capped(&big, 64).is_err(), "one byte over the cap is refused");
        assert!(read_text_capped(&big, 65).is_ok(), "exactly at the cap is accepted");
        let bin = dir.join("bin.json");
        fs::write(&bin, [0xff, 0xfe, 0x00]).unwrap();
        assert!(read_text_capped(&bin, 64).is_err());
        assert!(read_text_capped(&dir.join("missing.json"), 64).is_err());
        assert!(read_text_capped(&dir, 64).is_err(), "a directory is not a policy file");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_truncated_or_garbage_mock_state_json_is_an_error_not_a_panic() {
        for raw in ["", "{", "[]", "null", "{\"rules\": 5}", "\u{0}garbage"] {
            let _ = serde_json::from_str::<FirewallState>(raw);
        }
        assert!(serde_json::from_str::<FirewallState>("{").is_err());
    }

    #[test]
    fn test_missing_defaults_match_ufw_policy_not_empty_strings() {
        let d = Defaults::default();
        assert_eq!((d.incoming.as_str(), d.outgoing.as_str(), d.routed.as_str()), ("drop", "accept", "drop"));
        let st: FirewallState = serde_json::from_str("{}").expect("an empty object is a valid state");
        assert_eq!(st.defaults.outgoing, "accept", "no defaults object must not read as Block outbound");
        let partial: Defaults = serde_json::from_str("{\"incoming\": \"reject\"}").unwrap();
        assert_eq!((partial.incoming.as_str(), partial.outgoing.as_str()), ("reject", "accept"));
        assert_eq!(demo_mock_state(true).defaults.incoming, "drop");
    }

    #[test]
    fn test_turn_on_plan_upnp_never_opens_all_local_udp_ports() {
        let mut st = demo_mock_state(true);
        st.enabled = false;
        let mut info = HashMap::new();
        info.insert(
            "enp1s0".into(),
            NetInfo {
                name: "enp1s0".into(),
                networks: vec!["10.1.2.0/24".into()],
                addresses: vec!["10.1.2.50".into()],
                state: "UP".into(),
                gateway: "10.1.2.1".into(),
            },
        );
        let plan = turn_on_plan(&st, &[], &info);
        let upnp = plan.iter().find(|p| p.key == "upnp").expect("upnp item");
        assert_eq!(upnp.fields["local_ports"], "1900");
        assert_eq!(upnp.fields["local_addresses"], "239.255.255.250");
        assert!(upnp.fields.get("remote_ports").is_none());
        assert!(
            upnp.commands
                .iter()
                .all(|c| !c.contains("port 1900 to any")),
            "must never open all local UDP ports from sport 1900: {:?}",
            upnp.commands
        );
    }

    #[test]
    fn test_fallback_state_never_fabricates_active_and_reads_state_json() {
        let dir = std::env::temp_dir().join(format!("nfua-fw-fb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sys/wlan0")).unwrap();
        fs::create_dir_all(dir.join("apps")).unwrap();
        fs::write(dir.join("ufw.conf"), "ENABLED=yes\nLOGLEVEL=low\n").unwrap();
        fs::write(dir.join("default_ufw"), "DEFAULT_INPUT_POLICY=\"DROP\"\n").unwrap();
        fs::write(dir.join("sys/wlan0/operstate"), "up\n").unwrap();
        fs::write(dir.join("state.json"), r#"{"networks":{"wlan0":"private"}}"#).unwrap();
        let st = fallback_state_from(
            "helper unreachable",
            &dir.join("ufw.conf"),
            &dir.join("default_ufw"),
            &dir.join("sys"),
            &dir.join("apps"),
            &dir.join("state.json"),
        );
        assert!(st.enabled);
        assert_eq!(st.status, "unknown", "must never fabricate active from ufw.conf");
        assert!(!st.is_live_active());
        assert_eq!(st.categories.get("wlan0").map(String::as_str), Some("private"));

        // Native /etc/nfua-firewall/config.json takes precedence over /etc/ufw/ufw.conf,
        // and /etc/nfua-firewall/applications.d merges ahead of /etc/ufw/applications.d.
        fs::create_dir_all(dir.join("etc/nfua-firewall/applications.d")).unwrap();
        fs::create_dir_all(dir.join("etc/ufw/applications.d")).unwrap();
        fs::write(
            dir.join("etc/nfua-firewall/config.json"),
            r#"{"enabled":true,"loglevel":"high","default_input":"reject","default_output":"accept","default_forward":"drop","ipv6":false}"#,
        )
        .unwrap();
        fs::write(dir.join("etc/ufw/ufw.conf"), "ENABLED=no\nLOGLEVEL=low\n").unwrap();
        fs::write(
            dir.join("etc/nfua-firewall/applications.d/nfua-fw-web"),
            "[Web]\ntitle=NFUA Web\nports=8443/tcp\n",
        )
        .unwrap();
        fs::write(
            dir.join("etc/ufw/applications.d/nfua-fw-web"),
            "[Web]\ntitle=Old Web\nports=80/tcp\n",
        )
        .unwrap();
        fs::write(
            dir.join("etc/ufw/applications.d/openssh"),
            "[OpenSSH]\ntitle=OpenSSH\nports=22/tcp\n",
        )
        .unwrap();
        let st2 = fallback_state_from_all(
            "helper unreachable",
            &dir.join("etc/nfua-firewall/config.json"),
            &dir.join("etc/ufw/ufw.conf"),
            &dir.join("default_ufw"),
            &dir.join("sys"),
            &[
                &dir.join("etc/nfua-firewall/applications.d"),
                &dir.join("etc/ufw/applications.d"),
            ],
            &dir.join("state.json"),
        );
        assert!(st2.enabled);
        assert_eq!(st2.status, "unknown");
        assert_eq!(st2.logging, "high");
        assert_eq!(st2.defaults.incoming, "reject");
        assert!(!st2.ipv6);
        assert_eq!(st2.profiles.len(), 2);
        let web_p = st2.profiles.iter().find(|p| p.name == "Web").expect("Web profile");
        assert_eq!(web_p.ports, "8443/tcp", "nfua-firewall/applications.d must override ufw/applications.d");
        assert!(st2.profiles.iter().any(|p| p.name == "OpenSSH"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_verdicts_gate_on_live_status_default_policy_and_active_rules() {
        let sock = ListeningSocket {
            proto: "tcp".into(),
            address: "0.0.0.0".into(),
            port: 8080,
            process: "srv".into(),
            pid: Some(42),
            scope: "all".into(),
        };
        let mut st = demo_mock_state(true);
        st.status = "inactive".into();
        assert_eq!(verdicts(&st, std::slice::from_ref(&sock))[0].verdict, "allowed");

        st.status = "unknown".into();
        assert_eq!(verdicts(&st, std::slice::from_ref(&sock))[0].verdict, "unknown");

        st.status = "active".into();
        st.defaults.incoming = "accept".into();
        assert_eq!(verdicts(&st, std::slice::from_ref(&sock))[0].verdict, "allowed");

        st.defaults.incoming = "drop".into();
        st.rules = Some(vec![FwRule {
            id: "r1".into(),
            name: "Waiting rule".into(),
            group: String::new(),
            description: String::new(),
            direction: "in".into(),
            action: "allow".into(),
            protocol: "tcp".into(),
            local_ports: "8080".into(),
            remote_ports: String::new(),
            local_addresses: vec![],
            remote_addresses: vec![],
            profiles: vec!["private".into()],
            app: String::new(),
            program: String::new(),
            interface: String::new(),
            origin: "nfua-firewall".into(),
            enabled: true,
            status: "waiting".into(),
            route: false,
        }]);
        assert_eq!(verdicts(&st, &[sock])[0].verdict, "blocked", "waiting rules must not count as active");
    }

    #[test]
    fn test_verdicts_respect_block_all_and_explicit_deny_reject_precedence() {
        let tcp_sock = ListeningSocket {
            proto: "tcp".into(),
            address: "0.0.0.0".into(),
            port: 51413,
            process: "torrent".into(),
            pid: Some(10),
            scope: "network".into(),
        };
        let mdns_sock = ListeningSocket {
            proto: "udp".into(),
            address: "0.0.0.0".into(),
            port: 5353,
            process: "avahi".into(),
            pid: Some(11),
            scope: "network".into(),
        };
        let dhcp_sock = ListeningSocket {
            proto: "udp".into(),
            address: "0.0.0.0".into(),
            port: 68,
            process: "dhclient".into(),
            pid: Some(12),
            scope: "network".into(),
        };

        // 1. block_all on private (the only network in demo_mock_state) overrides allow rules,
        //    mDNS, and even default_open, while DHCP client (above block-all) stays allowed.
        let mut st = demo_mock_state(true);
        st.block_all.private = true;
        st.defaults.incoming = "accept".into();
        let vs = verdicts(&st, &[tcp_sock.clone(), mdns_sock.clone(), dhcp_sock.clone()]);
        assert_eq!(vs[0].verdict, "blocked");
        assert_eq!(vs[1].verdict, "blocked");
        assert_eq!(vs[2].verdict, "allowed");

        // 2. Explicit inbound deny/reject overrides both allow rules AND default_open!
        let mut st2 = demo_mock_state(true);
        st2.defaults.incoming = "accept".into();
        st2.rules.as_mut().unwrap().push(FwRule {
            id: "r-deny".into(),
            name: "Block Torrent".into(),
            group: String::new(),
            description: String::new(),
            direction: "in".into(),
            action: "reject".into(),
            protocol: "tcp".into(),
            local_ports: "51413".into(),
            remote_ports: String::new(),
            local_addresses: vec![],
            remote_addresses: vec![],
            profiles: vec!["private".into(), "public".into()],
            app: String::new(),
            program: String::new(),
            interface: String::new(),
            origin: "nfua-firewall".into(),
            enabled: true,
            status: "active".into(),
            route: false,
        });
        let vs2 = verdicts(&st2, std::slice::from_ref(&tcp_sock));
        assert_eq!(vs2[0].verdict, "blocked");
        assert!(vs2[0].why.contains("Block Torrent"), "{}", vs2[0].why);

        // 3. Partial block-all-public blocks a public-only allow rule even when private network is open.
        let mut st3 = demo_mock_state(true);
        st3.networks.push(NetworkItem {
            name: "wlan0".into(),
            state: "up".into(),
            category: "public".into(),
        });
        st3.block_all.public = true;
        st3.rules = Some(vec![FwRule {
            id: "r-pub".into(),
            name: "Public only 8080".into(),
            group: String::new(),
            description: String::new(),
            direction: "in".into(),
            action: "allow".into(),
            protocol: "tcp".into(),
            local_ports: "8080".into(),
            remote_ports: String::new(),
            local_addresses: vec![],
            remote_addresses: vec![],
            profiles: vec!["public".into()],
            app: String::new(),
            program: String::new(),
            interface: String::new(),
            origin: "nfua-firewall".into(),
            enabled: true,
            status: "active".into(),
            route: false,
        }]);
        let sock_8080 = ListeningSocket {
            proto: "tcp".into(),
            address: "0.0.0.0".into(),
            port: 8080,
            process: "web".into(),
            pid: Some(13),
            scope: "network".into(),
        };
        assert_eq!(verdicts(&st3, &[sock_8080])[0].verdict, "blocked");
    }

    #[test]
    fn test_turn_on_plan_public_only_never_prechecks_torrent_or_public_profile() {
        let mut st = demo_mock_state(false);
        st.categories.insert("wlan0".into(), "public".into());
        st.networks = vec![NetworkItem {
            name: "wlan0".into(),
            state: "up".into(),
            category: "public".into(),
        }];
        st.profiles.push(AppProfile {
            name: "Torrent Client".into(),
            title: "Torrent Client".into(),
            ports: "51413/tcp|51413/udp".into(),
            ..Default::default()
        });
        let plan = turn_on_plan(&st, &[], &HashMap::new());
        let torrent = plan.iter().find(|p| p.key == "torrent").expect("torrent item");
        assert!(!torrent.on, "Torrent Client must default off when only Public networks exist");
        assert_eq!(torrent.fields["profiles"], json!(["private"]));
    }
}

