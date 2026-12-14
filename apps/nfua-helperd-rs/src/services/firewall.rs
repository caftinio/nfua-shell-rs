//! `io.github.nfuaos.Firewall1`: native Rust `nftables` firewall backend (`table inet nfua_firewall`).
//!
//! Every rule is validated field-by-field, persisted in `/var/lib/nfua-firewall/state.json` and
//! `/etc/nfua-firewall/config.json`, rendered into a deterministic `nft` script at
//! `/etc/nfua-firewall/rules.nft`, and loaded atomically into the kernel via `nft -f -` (stdin).
//!
//! Every mutating request snapshots its files first: if any step fails, `config.json`, `rules.nft`,
//! `state.json`, and the live `nftables` table roll back cleanly.

use super::appguard::{self, Compiled, Guard};
use super::{alias, args, brief, method, not_supported, Access, Bus, Info, Method, Prepared, Reply, Service};
use crate::error::{HelperError, Result};
use crate::hash::sha256_hex;
use crate::runner::{Io, Runner, Tool};
use crate::{packages, read_optional, safety, store, Config};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv6Addr};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use zbus::message::Body;
use zbus::zvariant::{OwnedValue, Value as ZValue};

const READ: &str = "io.github.nfuaos.firewall.read";
const CHANGE: &str = "io.github.nfuaos.firewall.change";
const SWITCH: &str = "io.github.nfuaos.firewall.switch";
/// Live connections show every user's processes: the active session only.
const MONITOR: &str = "io.github.nfuaos.firewall.monitor";

pub static INFO: Info = Info {
    key: "firewall",
    iface: "io.github.nfuaos.Firewall1",
    path: "/io/github/nfuaos/Firewall1",
    state_dir: "nfua-firewall",
    methods: METHODS,
    signals: super::CHANGED,
    properties: &[],
};

const METHODS: &[Method] = &[
    method("GetState", &[], &[("state", "s")]),
    method("GetRuleset", &[], &[("text", "s")]),
    method("ExportPolicy", &[], &[("policy", "s")]),
    method("AddRule", &[("rule", "a{sv}")], &[("id", "s")]),
    method("UpdateRule", &[("id", "s"), ("rule", "a{sv}")], &[("new_id", "s")]),
    method("SetRulesEnabled", &[("ids", "as"), ("enabled", "b")], &[]),
    method("DeleteRules", &[("ids", "as")], &[]),
    method("SetAllowedApp", &[("key", "s"), ("private", "b"), ("public", "b")], &[]),
    method("SetEnabled", &[("on", "b"), ("add_first", "aa{sv}")], &[]),
    method("SetBlockAll", &[("profile", "s"), ("on", "b")], &[]),
    method("SetNetworkCategory", &[("iface", "s"), ("category", "s")], &[]),
    method("SetLogging", &[("level", "s")], &[]),
    method("UpdateAppProfile", &[("name", "s"), ("ports", "s")], &[]),
    method("SetFileSharing", &[("on", "b")], &[]),
    method("GetFileSharing", &[], &[("allowed", "b")]),
    method("SetNetworkDiscovery", &[("on", "b")], &[]),
    method("GetNetworkDiscovery", &[], &[("allowed", "b")]),
    method("SetConnectionCategory", &[("uuid", "s"), ("iface", "s"), ("category", "s")], &[]),
    method("ReconcileInterface", &[("iface", "s"), ("uuid", "s")], &[]),
    method("SetAllPublic", &[], &[]),
    method("SetVpnKillSwitch", &[("on", "b"), ("options", "a{sv}")], &[]),
    method("GetVpnKillSwitch", &[], &[("state", "s")]),
    method("RestoreDefaults", &[], &[("backup", "s")]),
    method("ImportPolicy", &[("policy", "s")], &[("backup", "s")]),
    // Additions of this helper.
    method("SetDefaults", &[("incoming", "s"), ("outgoing", "s"), ("routed", "s")], &[]),
    alias("GetStatus", "GetState", &[], &[("state", "s")]),
    method("DeleteRule", &[("id", "s")], &[]),
    alias("Reset", "RestoreDefaults", &[], &[("backup", "s")]),
    // App Guard: per-app outbound rules in the kernel.
    method("GetAppGuard", &[], &[("state", "s")]),
    method("ListAppRules", &[], &[("rules", "s")]),
    method("IdentifyProgram", &[("path", "s")], &[("info", "s")]),
    method("MonitorOpen", &[("options", "a{sv}")], &[("token", "s")]),
    method("MonitorPoll", &[("token", "s"), ("since", "t")], &[("delta", "s")]),
    method("MonitorClose", &[("token", "s")], &[]),
    method("SetAppVerdict", &[("path", "s"), ("verdict", "s"), ("options", "a{sv}")], &[("id", "s")]),
    method("AddAppNetRule", &[("path", "s"), ("rule", "a{sv}")], &[("id", "s")]),
    method("CloseConnections", &[("sockets", "a(tts)")], &[("closed", "u")]),
    method("SetAppGuardOptions", &[("options", "a{sv}")], &[("generation", "t")]),
    method("ConfirmGeneration", &[("generation", "t")], &[]),
    method("UndoAppGuard", &[], &[("generation", "t")]),
    method("ListAppGuardHistory", &[], &[("history", "s")]),
];

const PROFILES: &[&str] = &["private", "public"];
const ACTIONS: &[&str] = &["allow", "deny", "reject", "limit"];
const LEVELS: &[&str] = &["off", "low", "medium", "high", "full"];
/// Rules that belong to a switch and are changed only through it.
const PROTECTED: &[&str] = &["block-all-", "killswitch-"];
const FIELDS: &[&str] = &[
    "name", "description", "group", "direction", "action", "protocol", "local_ports", "remote_ports",
    "local_addresses", "remote_addresses", "profiles", "app", "program", "interface", "enabled",
    "program_match", "program_pin", "loopback", "alert",
];
const POLICY: &str = "nfua-firewall-policy";

const NFUA_FW_DIR: &str = "/etc/nfua-firewall";
const NFUA_FW_CONF: &str = "/etc/nfua-firewall/config.json";
const NFUA_FW_RULES: &str = "/etc/nfua-firewall/rules.nft";
const NFUA_FW_APPS: &str = "/etc/nfua-firewall/applications.d";

/// Legacy UFW paths read only as read-only compatibility fallbacks.
const UFW_CONF: &str = "/etc/ufw/ufw.conf";
const UFW_DEFAULTS: &str = "/etc/default/ufw";
const UFW_APPS: &str = "/etc/ufw/applications.d";

const NFT_TABLE: &str = "nfua_firewall";
const NFT_FLUSH_SCRIPT: &str = "add table inet nfua_firewall\ndelete table inet nfua_firewall\n";
/// Immutable ASCII marker placed at the start of the kill-switch drop comment so UTF-8
/// `vpn_name` truncation can never strip it.
const KS_DENY_MARKER: &str = "nfua-ks-deny";
/// Outbound LAN ports blocked before LAN allow when Kill Switch + Allow LAN is active:
/// DNS (53), DoT (853), NBNS (137), mDNS (5353), LLMNR (5355).
const KS_LAN_BLOCK_PORTS: &str = "53,853,137,5353,5355";

/// Profile files this system installed itself: the only ones that may be changed.
const OWN_PROFILES: &str = "nfua-fw-";
const FILE_SHARING: &str = "File and Printer Sharing";
const NETWORK_DISCOVERY: &str = "Network Discovery";
/// Profiles that are only ever opened to the networks' own addresses.
const LAN_ONLY: &[&str] = &[
    "File and Printer Sharing", "Network Discovery", "Game Store Streaming", "Game Store LAN Transfers",
    "NFUA Phone Link",
];
const LAN4: &[&str] =
    &["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16", "224.0.0.0/24", "239.255.255.250"];
const LAN6: &[&str] = &["fe80::/10", "fc00::/7", "ff02::/16"];

fn invalid<T>(m: impl Into<String>) -> Result<T> {
    Err(HelperError::invalid(m))
}

fn lan_only(name: &str) -> bool {
    LAN_ONLY.contains(&name) || packages::facts("lan-only").any(|n| n == name)
}

fn is_lan_only_inbound_allow(r: &Rule) -> bool {
    !r.app.is_empty()
        && lan_only(&r.app)
        && r.direction == "in"
        && matches!(r.action.as_str(), "allow" | "limit")
}

fn lan_only_addr_invalid(r: &Rule) -> bool {
    is_lan_only_inbound_allow(r)
        && (r.remote_addresses.is_empty() || !r.remote_addresses.iter().all(|a| is_private(a)))
}

fn norm_policy(raw: &str, fallback: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "allow" | "accept" => "accept".into(),
        "deny" | "drop" => "drop".into(),
        "reject" => "reject".into(),
        _ => fallback.into(),
    }
}

fn nft_chain_policy(policy: &str) -> &'static str {
    // nftables base chain policies only support `accept` or `drop`;
    // `reject` is enforced via `policy drop;` plus a terminal `reject` rule.
    if policy == "accept" { "accept" } else { "drop" }
}

// ---------------------------------------------------------------------------------------------
// Persisted firewall config (`/etc/nfua-firewall/config.json`)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct FwConfig {
    enabled: bool,
    loglevel: String,
    default_input: String,
    default_output: String,
    default_forward: String,
    ipv6: bool,
    /// Per-app outbound rules (App Guard); absent in files written before it existed.
    #[serde(skip_serializing_if = "is_default_guard")]
    appguard: appguard::Settings,
}

fn is_default_guard(s: &appguard::Settings) -> bool {
    *s == appguard::Settings::default()
}

impl Default for FwConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            loglevel: "low".into(),
            default_input: "drop".into(),
            default_output: "accept".into(),
            default_forward: "drop".into(),
            ipv6: true,
            appguard: appguard::Settings::default(),
        }
    }
}

impl FwConfig {
    fn normalized(mut self) -> Self {
        if !LEVELS.contains(&self.loglevel.as_str()) {
            self.loglevel = "low".into();
        }
        self.default_input = norm_policy(&self.default_input, "drop");
        self.default_output = norm_policy(&self.default_output, "accept");
        self.default_forward = norm_policy(&self.default_forward, "drop");
        self.appguard = self.appguard.normalized();
        self
    }
}

// ---------------------------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------------------------

/// One normalized firewall rule spec (preserved 1:1 in `state.json` for compatibility).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Spec {
    action: String,
    direction: String,
    iface: String,
    proto: String,
    src: String,
    sport: String,
    dst: String,
    dport: String,
    app: String,
    comment: String,
}

fn or_any(s: &str) -> &str {
    if matches!(s, "" | "any") { "any" } else { s }
}

impl Spec {
    /// Equal keys match the same traffic.
    fn key(&self) -> String {
        let (proto, dport, sport) = if self.app.is_empty() {
            (or_any(&self.proto), or_any(&self.dport), or_any(&self.sport))
        } else {
            ("app", self.app.as_str(), "any")
        };
        [&self.action, &self.direction, &self.iface, proto, or_any(&self.src), sport, or_any(&self.dst), dport].join("|")
    }
}

/// One rule of the window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Rule {
    name: String,
    description: String,
    group: String,
    direction: String,
    action: String,
    protocol: String,
    local_ports: String,
    remote_ports: String,
    local_addresses: Vec<String>,
    remote_addresses: Vec<String>,
    profiles: Vec<String>,
    app: String,
    program: String,
    interface: String,
    enabled: bool,
    /// How `program` finds processes (App Guard): `exe` (default), `exe+children`, `service`, `uid`.
    #[serde(skip_serializing_if = "String::is_empty")]
    program_match: String,
    /// Only this exact build of the program (an update gets the default verdict until reviewed).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    program_pin: bool,
    /// Also enforce on loopback (this PC to itself).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    loopback: bool,
    /// Notify on blocked attempts.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    alert: bool,
    /// The normalized specs this rule currently expands to.
    applied: Vec<Spec>,
}

impl Rule {
    /// A rule without conditions, for every network.
    fn plain(name: String, group: &str, description: &str, direction: &str, action: &str) -> Self {
        Rule {
            name, group: group.into(), description: description.into(), direction: direction.into(),
            action: action.into(), protocol: "any".into(), enabled: true,
            profiles: PROFILES.iter().map(|p| p.to_string()).collect(), ..Rule::default()
        }
    }

    /// An outbound rule for a program: enforced by App Guard in the kernel, never by nftables
    /// (nftables cannot tell which program sent a packet).
    fn is_app_guard(&self) -> bool {
        !self.program.is_empty() && self.direction == "out"
    }

    fn specs(&self, net: &Networks) -> Vec<Spec> {
        if self.is_app_guard() {
            return Vec::new();
        }
        let every = PROFILES.iter().all(|p| self.profiles.iter().any(|x| x == p));
        let ifaces: Vec<String> = if !self.interface.is_empty() {
            if every || self.profiles.iter().any(|p| p == net.category(&self.interface)) {
                vec![self.interface.clone()]
            } else {
                vec![]
            }
        } else if every {
            vec![String::new()]
        } else {
            net.here.iter().map(|i| i.0.clone()).filter(|i| self.profiles.iter().any(|p| p == net.category(i))).collect()
        };
        let several = [&self.local_ports, &self.remote_ports].iter().any(|p| p.contains([',', ':']));
        let protos: &[&str] = match self.protocol.as_str() {
            _ if !self.app.is_empty() => &["any"],
            "any" if several => &["tcp", "udp"],
            "tcp" => &["tcp"],
            "udp" => &["udp"],
            _ => &["any"],
        };
        let any = [String::new()];
        fn or<'a>(l: &'a [String], any: &'a [String; 1]) -> &'a [String] {
            if l.is_empty() { any } else { l }
        }
        let mut out = Vec::new();
        for iface in &ifaces {
            for proto in protos {
                for l in or(&self.local_addresses, &any) {
                    for r in or(&self.remote_addresses, &any) {
                        if !l.is_empty() && !r.is_empty() && l.contains(':') != r.contains(':') {
                            continue;
                        }
                        // For outgoing traffic this PC is the source.
                        let here = (l.clone(), self.local_ports.clone());
                        let there = (r.clone(), self.remote_ports.clone());
                        let ((src, sport), (dst, dport)) = if self.direction == "in" { (there, here) } else { (here, there) };
                        out.push(Spec {
                            action: self.action.clone(), direction: self.direction.clone(), iface: iface.clone(),
                            proto: proto.to_string(), src, sport, dst, dport, app: self.app.clone(),
                            comment: self.name.clone(),
                        });
                    }
                }
            }
        }
        out
    }
}

/// The networks of this computer and the type the user gave each one.
#[derive(Debug, Default)]
struct Networks {
    /// Name and state.
    here: Vec<(String, String)>,
    types: BTreeMap<String, String>,
}

impl Networks {
    /// Unknown networks are public.
    fn category(&self, iface: &str) -> &'static str {
        if self.types.get(iface).is_some_and(|t| t == "private") { "private" } else { "public" }
    }
    fn all(&self) -> BTreeMap<&str, &'static str> {
        self.here.iter().map(|i| &i.0).chain(self.types.keys()).map(|n| (n.as_str(), self.category(n))).collect()
    }
}

// ---------------------------------------------------------------------------------------------
// Native nftables script renderer
// ---------------------------------------------------------------------------------------------

/// Strip any characters that could break out of an nftables `comment "..."` string or inject
/// syntax, and cap UTF-8 byte length safely below nftables' 127-byte user-data limit.
fn sanitize_nft_comment_max(raw: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    for c in raw.chars() {
        if c.is_control() || matches!(c, '"' | '\\' | ';' | '{' | '}' | '#') {
            continue;
        }
        let ch = if c.is_whitespace() { ' ' } else { c };
        if ch == ' ' {
            if prev_space || out.is_empty() {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

fn sanitize_nft_comment(raw: &str) -> String {
    sanitize_nft_comment_max(raw, 120)
}

/// Format the immutable kill-switch deny comment so `KS_DENY_MARKER` is ALWAYS preserved at the
/// front regardless of UTF-8 `vpn_name` length.
fn format_ks_deny_comment(raw: &str) -> String {
    let budget = 120usize.saturating_sub(KS_DENY_MARKER.len() + 1);
    let tail = sanitize_nft_comment_max(raw, budget);
    if tail.is_empty() {
        KS_DENY_MARKER.to_string()
    } else {
        format!("{KS_DENY_MARKER} {tail}")
    }
}

/// Validate an interface name (optionally ending in `+` or `*` wildcard, base capped at 14 chars)
/// and convert it to nftables syntax (`tun+` -> `tun*`).
fn sanitize_nft_iface(raw: &str) -> Result<String> {
    let (base, wildcard) = safety::check_iface_wildcard(raw)?;
    if wildcard {
        Ok(format!("{base}*"))
    } else {
        Ok(base.to_string())
    }
}

/// Convert a checked port specification (`80`, `80,443`, `6000:6010`) into nftables syntax
/// (`80`, `{ 80, 443 }`, `6000-6010`).
fn format_nft_ports(raw: &str) -> Result<String> {
    let checked = safety::check_ports(raw, "tcp")?;
    if checked.is_empty() {
        return Ok(String::new());
    }
    let parts: Vec<String> = checked
        .split(',')
        .filter(|p| !p.is_empty())
        .map(|p| p.replace(':', "-"))
        .collect();
    Ok(match parts.len() {
        0 => String::new(),
        1 => parts[0].clone(),
        _ => format!("{{ {} }}", parts.join(", ")),
    })
}

/// Parse a UFW/NFUA application profile `ports=` definition (`80/tcp|443/tcp`, `137,138/udp|139,445/tcp`).
fn parse_profile_ports(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for item in raw.split('|') {
        let p: String = item.chars().filter(|c| !c.is_whitespace()).collect();
        if p.is_empty() {
            continue;
        }
        if let Some((ports_part, proto_part)) = p.split_once('/') {
            let proto = proto_part.to_ascii_lowercase();
            if matches!(proto.as_str(), "tcp" | "udp") {
                if let Ok(checked) = safety::check_ports(ports_part, &proto) {
                    if !checked.is_empty() {
                        out.push((proto, checked));
                    }
                }
            }
        } else if let Ok(checked) = safety::check_ports(&p, "tcp") {
            if !checked.is_empty() {
                out.push(("tcp".into(), checked.clone()));
                out.push(("udp".into(), checked));
            }
        }
    }
    out
}

fn nft_log_stmt(loglevel: &str) -> Option<&'static str> {
    match loglevel {
        "off" => None,
        "low" => Some("limit rate 3/minute burst 10 packets log prefix \"[NFUA-FW BLOCK] \""),
        "medium" => Some("limit rate 5/minute burst 15 packets log prefix \"[NFUA-FW BLOCK] \""),
        "high" => Some("limit rate 10/minute burst 25 packets log prefix \"[NFUA-FW BLOCK] \""),
        "full" => Some("limit rate 60/minute burst 100 packets log prefix \"[NFUA-FW BLOCK] \""),
        _ => Some("limit rate 3/minute burst 10 packets log prefix \"[NFUA-FW BLOCK] \""),
    }
}

fn render_spec_nft(
    spec: &Spec,
    ipv6: bool,
    loglevel: &str,
    log_block_override: bool,
    comment_override: Option<&str>,
    app_ports: &HashMap<String, Vec<(String, String)>>,
    lines: &mut Vec<String>,
) -> Result<()> {
    let raw_src = safety::check_address_preserve_zero(&spec.src)?;
    let raw_dst = safety::check_address_preserve_zero(&spec.dst)?;
    let src_v6 = raw_src.as_deref().map(|a| a.contains(':'));
    let dst_v6 = raw_dst.as_deref().map(|a| a.contains(':'));
    if let (Some(a), Some(b)) = (src_v6, dst_v6) {
        if a != b {
            return Ok(());
        }
    }
    let is_v6 = src_v6.or(dst_v6);
    let is_blocking = matches!(spec.action.as_str(), "deny" | "reject");
    // Only skip IPv6 rules when `!ipv6` for allow/limit; NEVER suppress deny/reject rules.
    if !ipv6 && !is_blocking && is_v6 == Some(true) {
        return Ok(());
    }
    // Preserve `/0` IP family as `meta nfproto ipv4` / `meta nfproto ipv6`.
    let src = raw_src.filter(|a| a != "0.0.0.0/0" && a != "::/0");
    let dst = raw_dst.filter(|a| a != "0.0.0.0/0" && a != "::/0");

    let iface_expr = if spec.iface.is_empty() {
        None
    } else {
        let safe_iface = sanitize_nft_iface(&spec.iface)?;
        let kw = if spec.direction == "in" { "iifname" } else { "oifname" };
        Some(format!("{kw} \"{safe_iface}\""))
    };

    let mut addr_parts = Vec::new();
    let has_explicit_ip = src.is_some() || dst.is_some();
    if !has_explicit_ip {
        match is_v6 {
            Some(false) => addr_parts.push("meta nfproto ipv4".to_string()),
            Some(true) => addr_parts.push("meta nfproto ipv6".to_string()),
            // NEVER restrict dual-stack deny/reject rules to ipv4 when `!ipv6`.
            None if !ipv6 && !is_blocking => addr_parts.push("meta nfproto ipv4".to_string()),
            None => {}
        }
    }
    if let Some(ref s) = src {
        addr_parts.push(format!("{} saddr {s}", if s.contains(':') { "ip6" } else { "ip" }));
    }
    if let Some(ref d) = dst {
        addr_parts.push(format!("{} daddr {d}", if d.contains(':') { "ip6" } else { "ip" }));
    }

    // Expand protocol + port tuples (from app profile or direct spec fields).
    let transport_items: Vec<(String, String, String)> = if !spec.app.is_empty() {
        let Some(entries) = app_ports.get(&spec.app) else {
            return Ok(());
        };
        entries
            .iter()
            .map(|(proto, dport)| (proto.clone(), String::new(), dport.clone()))
            .collect()
    } else {
        let proto = or_any(&spec.proto);
        let has_ports = !spec.sport.is_empty() || !spec.dport.is_empty();
        if proto == "any" && has_ports {
            vec![
                ("tcp".into(), spec.sport.clone(), spec.dport.clone()),
                ("udp".into(), spec.sport.clone(), spec.dport.clone()),
            ]
        } else {
            vec![(proto.into(), spec.sport.clone(), spec.dport.clone())]
        }
    };

    let cmt = match comment_override {
        Some(c) => c.to_string(),
        None => sanitize_nft_comment(&spec.comment),
    };
    let cmt_suffix = if cmt.is_empty() { String::new() } else { format!(" comment \"{cmt}\"") };
    let log_this_block = log_block_override || matches!(loglevel, "high" | "full");

    for (proto, sport_raw, dport_raw) in transport_items {
        let mut parts = Vec::new();
        if let Some(ref ifx) = iface_expr {
            parts.push(ifx.clone());
        }
        parts.extend(addr_parts.iter().cloned());

        let sport = format_nft_ports(&sport_raw)?;
        let dport = format_nft_ports(&dport_raw)?;
        match proto.as_str() {
            "tcp" | "udp" => {
                if !sport.is_empty() {
                    parts.push(format!("{proto} sport {sport}"));
                }
                if !dport.is_empty() {
                    parts.push(format!("{proto} dport {dport}"));
                }
                if sport.is_empty() && dport.is_empty() {
                    parts.push(format!("meta l4proto {proto}"));
                }
            }
            _ => {}
        }

        let prefix = if parts.is_empty() { String::new() } else { format!("{} ", parts.join(" ")) };
        match spec.action.as_str() {
            "allow" => {
                lines.push(format!("        {prefix}accept{cmt_suffix}"));
            }
            "deny" => {
                if log_this_block {
                    if let Some(log) = nft_log_stmt(loglevel) {
                        lines.push(format!("        {prefix}{log}"));
                    }
                }
                lines.push(format!("        {prefix}drop{cmt_suffix}"));
            }
            "reject" => {
                if log_this_block {
                    if let Some(log) = nft_log_stmt(loglevel) {
                        lines.push(format!("        {prefix}{log}"));
                    }
                }
                lines.push(format!("        {prefix}reject{cmt_suffix}"));
            }
            "limit" => {
                lines.push(format!(
                    "        {prefix}ct state new limit rate over 10/minute burst 6 packets drop{cmt_suffix}"
                ));
                lines.push(format!("        {prefix}accept{cmt_suffix}"));
            }
            other => {
                return Err(HelperError::invalid(format!("unsupported firewall action: {other}")));
            }
        }
    }
    Ok(())
}

fn render_nft_script(s: &State, cfg: &FwConfig, net: &Networks, profiles: &[Profile]) -> Result<String> {
    let app_ports: HashMap<String, Vec<(String, String)>> = profiles
        .iter()
        .map(|p| (p.name.clone(), parse_profile_ports(p.get("ports", ""))))
        .collect();

    let mut out = Vec::new();
    out.push(format!("add table inet {NFT_TABLE}"));
    out.push(format!("flush table inet {NFT_TABLE}"));
    out.push(String::new());
    out.push(format!("table inet {NFT_TABLE} {{"));

    // --- chain input ---
    out.push("    chain input {".into());
    out.push(format!(
        "        type filter hook input priority filter; policy {};",
        nft_chain_policy(&cfg.default_input)
    ));
    out.push("        iif \"lo\" accept".into());
    if matches!(cfg.loglevel.as_str(), "medium" | "high" | "full") {
        if let Some(log) = nft_log_stmt(&cfg.loglevel) {
            out.push(format!("        ct state invalid {log}"));
        }
    }
    out.push("        ct state invalid drop".into());
    out.push("        ct state established,related accept".into());
    out.push("        icmp type { destination-unreachable, time-exceeded, parameter-problem, echo-request } accept".into());
    if cfg.ipv6 {
        out.push(
            "        icmpv6 type { destination-unreachable, packet-too-big, time-exceeded, parameter-problem, echo-request, nd-router-solicit, nd-router-advert, nd-neighbor-solicit, nd-neighbor-advert, mld-listener-query, mld-listener-report, mld-listener-done } accept"
                .into(),
        );
    }
    out.push("        meta nfproto ipv4 udp sport 67 udp dport 68 accept".into());
    if cfg.ipv6 {
        out.push("        ip6 saddr fe80::/10 udp sport 547 udp dport 546 accept".into());
    }

    // 1. Block-all per-interface drops (strictly ahead of discovery & user/app allows).
    //    `block-all-public` uses a hotplug-safe negated interface match (`iifname != { "lo", <private...> }`)
    //    so late-probing or hotplugged interfaces default-drop immediately on BOTH IPv4 and IPv6.
    for id in &s.order {
        if !id.starts_with("block-all-") {
            continue;
        }
        let Some(r) = s.rules.get(id).filter(|r| r.enabled && r.direction == "in") else {
            continue;
        };
        if id == "block-all-public" {
            let priv_ifaces: BTreeSet<String> = net
                .all()
                .into_iter()
                .filter(|(iface, cat)| *cat == "private" && *iface != "lo")
                .map(|(iface, _)| sanitize_nft_iface(iface))
                .collect::<Result<BTreeSet<_>>>()?;
            let ifx = if priv_ifaces.is_empty() {
                "iifname != \"lo\"".to_string()
            } else {
                let elems: Vec<String> = std::iter::once("\"lo\"".to_string())
                    .chain(priv_ifaces.iter().map(|i| format!("\"{i}\"")))
                    .collect();
                format!("iifname != {{ {} }}", elems.join(", "))
            };
            let cmt = sanitize_nft_comment(&r.name);
            let cmt_suffix = if cmt.is_empty() { String::new() } else { format!(" comment \"{cmt}\"") };
            if matches!(cfg.loglevel.as_str(), "high" | "full") {
                if let Some(log) = nft_log_stmt(&cfg.loglevel) {
                    out.push(format!("        {ifx} {log}"));
                }
            }
            out.push(format!("        {ifx} drop{cmt_suffix}"));
        } else {
            for sp in r.specs(net) {
                render_spec_nft(&sp, cfg.ipv6, &cfg.loglevel, false, None, &app_ports, &mut out)?;
            }
        }
    }

    // 2. Built-in multicast discovery (mDNS & SSDP).
    out.push("        ip daddr 224.0.0.251 udp dport 5353 accept".into());
    if cfg.ipv6 {
        out.push("        ip6 daddr ff02::fb udp dport 5353 accept".into());
    }
    out.push("        ip daddr 239.255.255.250 udp dport 1900 accept".into());
    if cfg.ipv6 {
        out.push("        ip6 daddr ff02::f udp dport 1900 accept".into());
    }

    // 3. Enabled user/app inbound rules: explicit deny/reject first, then allow/limit, in state.order.
    for pass_blocking in [true, false] {
        for id in &s.order {
            if PROTECTED.iter().any(|p| id.starts_with(p)) {
                continue;
            }
            let Some(r) = s.rules.get(id).filter(|r| r.enabled && r.direction == "in") else {
                continue;
            };
            let is_blocking = matches!(r.action.as_str(), "deny" | "reject");
            if is_blocking != pass_blocking {
                continue;
            }
            if lan_only_addr_invalid(r) {
                continue;
            }
            for sp in r.specs(net) {
                render_spec_nft(&sp, cfg.ipv6, &cfg.loglevel, false, None, &app_ports, &mut out)?;
            }
        }
    }

    if cfg.default_input != "accept" {
        if let Some(log) = nft_log_stmt(&cfg.loglevel) {
            out.push(format!("        {log}"));
        }
        if cfg.default_input == "reject" {
            out.push("        reject".into());
        }
    }
    out.push("    }".into());
    out.push(String::new());

    let ks_active = s.rules.get("killswitch-deny").is_some_and(|r| r.enabled);

    // --- chain forward ---
    out.push("    chain forward {".into());
    out.push(format!(
        "        type filter hook forward priority filter; policy {};",
        nft_chain_policy(&cfg.default_forward)
    ));
    if matches!(cfg.loglevel.as_str(), "medium" | "high" | "full") {
        if let Some(log) = nft_log_stmt(&cfg.loglevel) {
            out.push(format!("        ct state invalid {log}"));
        }
    }
    out.push("        ct state invalid drop".into());
    if ks_active {
        // Enforce non-VPN egress drop BEFORE generic `ct state established,related accept` so
        // pre-existing or new forwarded flows (containers/VMs/routing) can never leak outside VPN.
        let mut vpn_ifaces: Vec<String> = Vec::new();
        for id in &s.order {
            if !id.starts_with("killswitch-iface-") {
                continue;
            }
            if let Some(r) = s.rules.get(id).filter(|r| r.enabled && !r.interface.is_empty()) {
                let safe = sanitize_nft_iface(&r.interface)?;
                if !vpn_ifaces.contains(&safe) {
                    vpn_ifaces.push(safe);
                }
            }
        }
        if !cfg.ipv6 {
            out.push("        meta nfproto ipv6 drop comment \"nfua-ks-fwd-deny\"".into());
        }
        let fwd_drop = match vpn_ifaces.len() {
            0 => "        drop comment \"nfua-ks-fwd-deny\"".to_string(),
            1 => format!("        oifname != \"{}\" drop comment \"nfua-ks-fwd-deny\"", vpn_ifaces[0]),
            _ => {
                let set = vpn_ifaces.iter().map(|i| format!("\"{i}\"")).collect::<Vec<_>>().join(", ");
                format!("        oifname != {{ {set} }} drop comment \"nfua-ks-fwd-deny\"")
            }
        };
        out.push(fwd_drop);
    }
    out.push("        ct state established,related accept".into());
    if cfg.default_forward != "accept" {
        if matches!(cfg.loglevel.as_str(), "medium" | "high" | "full") {
            if let Some(log) = nft_log_stmt(&cfg.loglevel) {
                out.push(format!("        {log}"));
            }
        }
        if cfg.default_forward == "reject" {
            out.push("        reject".into());
        }
    }
    out.push("    }".into());
    out.push(String::new());

    // --- chain output ---
    out.push("    chain output {".into());
    out.push(format!(
        "        type filter hook output priority filter; policy {};",
        nft_chain_policy(&cfg.default_output)
    ));
    out.push("        oif \"lo\" accept".into());
    if matches!(cfg.loglevel.as_str(), "medium" | "high" | "full") {
        if let Some(log) = nft_log_stmt(&cfg.loglevel) {
            out.push(format!("        ct state invalid {log}"));
        }
    }
    out.push("        ct state invalid drop".into());

    if ks_active {
        // When Kill Switch is active, place:
        //   1. Explicit user outbound deny/reject rules
        //   2. Kill Switch exceptions (tunnels, VPN endpoints, DHCPv4/v6, IPv6 NDP, LAN DNS/DoT/NBNS/mDNS/LLMNR drops -> LAN allow)
        //   3. Unconditional dual-stack `killswitch-deny` drop (immutable marker "nfua-ks-deny")
        // STRICTLY BEFORE generic `ct state established,related accept` so pre-existing non-VPN
        // TCP/UDP/QUIC/DoH/DoT flows are blocked immediately in kernel even without conntrack -F.
        for id in &s.order {
            if PROTECTED.iter().any(|p| id.starts_with(p)) {
                continue;
            }
            let Some(r) = s
                .rules
                .get(id)
                .filter(|r| r.enabled && r.direction == "out" && matches!(r.action.as_str(), "deny" | "reject"))
            else {
                continue;
            };
            for sp in r.specs(net) {
                render_spec_nft(&sp, cfg.ipv6, &cfg.loglevel, false, None, &app_ports, &mut out)?;
            }
        }

        let mut emitted_ndp = false;
        let emit_ndp = |out: &mut Vec<String>, emitted: &mut bool| {
            if cfg.ipv6 && !*emitted {
                out.push(
                    "        ip6 hoplimit 255 icmpv6 type { nd-router-solicit, nd-neighbor-solicit, nd-neighbor-advert } accept"
                        .into(),
                );
                *emitted = true;
            }
        };

        for id in &s.order {
            if !id.starts_with("killswitch-") || id == "killswitch-deny" {
                continue;
            }
            if id.starts_with("killswitch-lan") {
                emit_ndp(&mut out, &mut emitted_ndp);
            }
            if let Some(r) = s.rules.get(id).filter(|r| r.enabled && r.direction == "out") {
                for mut sp in r.specs(net) {
                    // Upgrade legacy state.json LAN DNS rules (53,853) to cover NBNS/mDNS/LLMNR too.
                    if matches!(id.as_str(), "killswitch-lan4-dns" | "killswitch-lan6-dns")
                        && sp.dport == "53,853"
                    {
                        sp.dport = KS_LAN_BLOCK_PORTS.into();
                    }
                    render_spec_nft(&sp, cfg.ipv6, &cfg.loglevel, false, None, &app_ports, &mut out)?;
                }
            }
        }
        emit_ndp(&mut out, &mut emitted_ndp);

        if let Some(r) = s.rules.get("killswitch-deny").filter(|r| r.enabled && r.direction == "out") {
            let ks_cmt = format_ks_deny_comment(&r.name);
            for sp in r.specs(net) {
                render_spec_nft(&sp, cfg.ipv6, &cfg.loglevel, true, Some(&ks_cmt), &app_ports, &mut out)?;
            }
        }

        out.push("        ct state established,related accept".into());

        // Enabled user outbound allow/limit rules sit AFTER `killswitch-deny` so they cannot bypass it.
        for id in &s.order {
            if PROTECTED.iter().any(|p| id.starts_with(p)) {
                continue;
            }
            let Some(r) = s
                .rules
                .get(id)
                .filter(|r| r.enabled && r.direction == "out" && !matches!(r.action.as_str(), "deny" | "reject"))
            else {
                continue;
            };
            for sp in r.specs(net) {
                render_spec_nft(&sp, cfg.ipv6, &cfg.loglevel, false, None, &app_ports, &mut out)?;
            }
        }
    } else {
        out.push("        ct state established,related accept".into());

        // Enabled user/app outbound rules: explicit deny/reject first, then allow/limit.
        for pass_blocking in [true, false] {
            for id in &s.order {
                if PROTECTED.iter().any(|p| id.starts_with(p)) {
                    continue;
                }
                let Some(r) = s.rules.get(id).filter(|r| r.enabled && r.direction == "out") else {
                    continue;
                };
                let is_blocking = matches!(r.action.as_str(), "deny" | "reject");
                if is_blocking != pass_blocking {
                    continue;
                }
                for sp in r.specs(net) {
                    render_spec_nft(&sp, cfg.ipv6, &cfg.loglevel, false, None, &app_ports, &mut out)?;
                }
            }
        }
    }

    if cfg.default_output != "accept" {
        if matches!(cfg.loglevel.as_str(), "medium" | "high" | "full") {
            if let Some(log) = nft_log_stmt(&cfg.loglevel) {
                out.push(format!("        {log}"));
            }
        }
        if cfg.default_output == "reject" {
            out.push("        reject".into());
        }
    }
    out.push("    }".into());
    out.push("}".into());
    Ok(out.join("\n") + "\n")
}

// ---------------------------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------------------------

/// Request values as JSON; other types than texts, flags and lists of texts become `null`, which no
/// field accepts.
fn plain(map: HashMap<String, OwnedValue>) -> Map<String, Value> {
    fn one(v: &ZValue<'_>) -> Value {
        match v {
            ZValue::Str(s) => json!(s.as_str()),
            ZValue::Bool(b) => json!(b),
            ZValue::Array(a) => a.iter().map(one).collect(),
            ZValue::Value(v) => one(v),
            _ => Value::Null,
        }
    }
    map.iter().map(|(k, v)| (k.clone(), one(v))).collect()
}

/// A list of texts, or one text with commas (the clients send both forms).
fn texts(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::String(s) => Some(s.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect()),
        Value::Array(a) => a.iter().map(|x| x.as_str().map(|s| s.trim().to_string())).collect(),
        _ => None,
    }
}

fn check_name(n: &str) -> Result<()> {
    let ok = (1..=80).contains(&n.chars().count())
        && !n.starts_with('-')
        && !n.contains('\'')
        && !n.contains('"')
        && !n.contains('\\')
        && !n.chars().any(char::is_control);
    if ok {
        Ok(())
    } else {
        invalid("a rule needs a name of 1 to 80 characters, without quotes, backslashes or control characters, not starting with -")
    }
}

fn check_addresses(v: &Value, what: &str) -> Result<Vec<String>> {
    let list = texts(v).ok_or_else(|| HelperError::invalid(format!("{what} must be a list of addresses")))?;
    let mut out = Vec::new();
    for a in list {
        match safety::check_address_preserve_zero(&a)? {
            Some(a) if !out.contains(&a) => out.push(a),
            _ => {}
        }
    }
    if out.len() > 10 { invalid("at most 10 addresses in one rule") } else { Ok(out) }
}

/// Everything about a rule that can be told without looking at the system.
fn check_rule(f: &Map<String, Value>) -> Result<Rule> {
    if let Some(k) = f.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        return invalid(format!("unknown field {:?}", brief(k)));
    }
    let text = |k: &str, other: &str| -> Result<String> {
        match f.get(k) {
            None => Ok(other.into()),
            Some(Value::String(s)) => Ok(s.trim().into()),
            Some(_) => invalid(format!("{k} must be a text")),
        }
    };
    let choice = |k: &str, all: &[&str]| -> Result<String> {
        let v = text(k, all[0])?;
        if all.contains(&v.as_str()) { Ok(v) } else { invalid(format!("the {k} must be one of: {}", all.join(", "))) }
    };
    let name = text("name", "")?;
    check_name(&name)?;
    let mut r = Rule {
        name, direction: choice("direction", &["in", "out"])?, action: choice("action", ACTIONS)?,
        protocol: choice("protocol", &["any", "tcp", "udp"])?, app: text("app", "")?,
        ..Rule::default()
    };
    for (k, max, to) in [("description", 400, &mut r.description), ("group", 80, &mut r.group)] {
        *to = text(k, "")?;
        if to.chars().count() > max || to.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
            return invalid(format!("the {k} is too long or has control characters"));
        }
    }
    if !r.app.is_empty()
        && (r.app.chars().count() > 128
            || r.app.starts_with('-')
            || r.app.contains('\'')
            || r.app.contains('"')
            || r.app.contains('\\')
            || r.app.chars().any(char::is_control))
    {
        return invalid("the application profile name is not valid");
    }
    // With "any" several ports become one rule for tcp and one for udp.
    r.local_ports = safety::check_ports(&text("local_ports", "")?, "tcp")?;
    r.remote_ports = safety::check_ports(&text("remote_ports", "")?, "tcp")?;
    if !r.app.is_empty() && (r.protocol != "any" || !r.local_ports.is_empty() || !r.remote_ports.is_empty()) {
        return invalid("a rule for an application profile takes its ports from the profile");
    }
    let none = json!([]);
    r.local_addresses = check_addresses(f.get("local_addresses").unwrap_or(&none), "local_addresses")?;
    r.remote_addresses = check_addresses(f.get("remote_addresses").unwrap_or(&none), "remote_addresses")?;
    let (l, p) = (&r.local_addresses, &r.remote_addresses);
    if !l.is_empty() && !p.is_empty() && !l.iter().any(|a| p.iter().any(|b| a.contains(':') == b.contains(':'))) {
        return invalid("local and remote addresses are of different IP versions");
    }
    let profiles = f.get("profiles").map_or(Some(PROFILES.iter().map(|p| p.to_string()).collect()), texts);
    let profiles = profiles.filter(|l: &Vec<String>| !l.is_empty() && l.iter().all(|p| PROFILES.contains(&p.as_str())));
    let Some(mut profiles) = profiles else { return invalid("a rule needs a network type: private, public or both") };
    profiles.sort();
    profiles.dedup();
    r.profiles = profiles;
    r.program = text("program", "")?;
    r.program_match = text("program_match", "")?;
    let matcher = appguard::Matcher::parse(&r.program_match)
        .ok_or_else(|| HelperError::invalid("program_match must be exe, exe+children, service or uid"))?;
    if r.program_match == "exe" {
        r.program_match.clear();
    }
    for (k, to) in [("program_pin", &mut r.program_pin), ("loopback", &mut r.loopback), ("alert", &mut r.alert)] {
        *to = match f.get(k) {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return invalid(format!("{k} must be true or false")),
        };
    }
    match matcher {
        _ if r.program.is_empty() => {
            if !r.program_match.is_empty() || r.program_pin || r.loopback || r.alert {
                return invalid("program_match, program_pin, loopback and alert need a program");
            }
        }
        appguard::Matcher::Exe | appguard::Matcher::ExeChildren => {
            if !r.program.starts_with('/')
                || r.program.len() > 4096
                || r.program.chars().any(char::is_control)
                || r.program.split('/').any(|s| s == "..")
            {
                return invalid("a program is a full path");
            }
        }
        appguard::Matcher::Service => {
            if !appguard::ident::valid_unit(&r.program) {
                return invalid("a service rule names a system unit such as name.service");
            }
        }
        appguard::Matcher::Uid => {
            let ok = (1..=32).contains(&r.program.len())
                && r.program.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                && !r.program.starts_with('-');
            if !ok {
                return invalid("a user rule names a system user or a number");
            }
        }
    }
    r.interface = text("interface", "")?;
    if !r.interface.is_empty() {
        safety::check_iface(&r.interface)?;
    }
    r.enabled = match f.get("enabled") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return invalid("enabled must be true or false"),
    };
    if r.action == "limit" && r.direction != "in" {
        return invalid("rate-limited rules are for incoming connections");
    }
    if r.is_app_guard() {
        if !r.app.is_empty() {
            return invalid("a program rule cannot also name an application profile");
        }
        if !r.local_ports.is_empty() || !r.local_addresses.is_empty() || !r.interface.is_empty() {
            return invalid("program rules match the remote address, port and protocol only");
        }
        if r.profiles.len() != PROFILES.len() {
            return invalid("program rules apply on every network type (private and public)");
        }
        if r.program_match.is_empty() && appguard::safety::untouchable(&r.program) {
            return invalid("the system's own init program cannot get network rules");
        }
    } else if r.direction == "in" && (!r.program_match.is_empty() || r.loopback || r.alert) {
        return invalid("program_match, loopback and alert are for outgoing program rules");
    }
    if lan_only_addr_invalid(&r) {
        return invalid(format!(
            "{} is allowed only from private local network addresses",
            r.app
        ));
    }
    Ok(r)
}

/// The parts of a kill switch that were asked for.
#[derive(Debug, Clone, PartialEq)]
struct KillSwitch {
    name: String,
    lan: bool,
    tunnels: Vec<String>,
    /// Address, ports, protocol.
    servers: Vec<(String, String, String)>,
}

/// `1.2.3.4`, `1.2.3.4:51820/udp`, `[2001:db8::1]:443/tcp`.
fn check_server(raw: &str) -> Result<(String, String, String)> {
    let bad = || HelperError::invalid(format!("not a VPN server address: {:?}", brief(raw)));
    let s = raw.trim();
    let (s, proto) = match s.rsplit_once('/') {
        Some((h, p)) if ["tcp", "udp", "any"].contains(&p.to_ascii_lowercase().as_str()) => (h, p.to_ascii_lowercase()),
        _ => (s, "any".into()),
    };
    let (host, port) = if let Some(r) = s.strip_prefix('[') {
        let (h, rest) = r.split_once(']').ok_or_else(bad)?;
        (h, if rest.is_empty() { "" } else { rest.strip_prefix(':').ok_or_else(bad)? })
    } else if s.matches(':').count() == 1 {
        s.split_once(':').unwrap_or((s, ""))
    } else {
        (s, "")
    };
    // "Any address" would open everything the switch is there to close.
    let host = safety::check_address(host)?.ok_or_else(bad)?;
    Ok((host, safety::check_ports(port, "tcp")?, proto))
}

fn check_kill_switch(o: &Map<String, Value>) -> Result<KillSwitch> {
    if let Some(k) = o.keys().find(|k| !["vpn_name", "allow_lan", "interfaces", "endpoints"].contains(&k.as_str())) {
        return invalid(format!("unknown option {:?}", brief(k)));
    }
    let name = o.get("vpn_name").map_or(Some("VPN"), Value::as_str).map(str::trim);
    let name = name.ok_or_else(|| HelperError::invalid("the VPN name must be a text"))?;
    let name = if name.is_empty() { "VPN" } else { name };
    // It becomes a part of rule names.
    check_name(name)?;
    if name.chars().count() > 40 {
        return invalid("the VPN name is too long");
    }
    let lan = o.get("allow_lan").map_or(Some(true), Value::as_bool);
    let lan = lan.ok_or_else(|| HelperError::invalid("allow_lan must be true or false"))?;
    let list = |k: &str| o.get(k).map_or(Some(vec![]), texts).ok_or_else(|| HelperError::invalid(format!("{k} must be a list")));
    let mut tunnels = list("interfaces")?;
    tunnels.dedup();
    for t in &tunnels {
        // A `+` or `*` at the end stands for every number (`tun+`/`tun*`, `wg+`/`wg*`), base <= 14 chars.
        safety::check_iface_wildcard(t)?;
    }
    if tunnels.is_empty() {
        tunnels = vec!["tun+".into(), "wg+".into()];
    }
    let servers = list("endpoints")?.iter().map(|e| check_server(e)).collect::<Result<Vec<_>>>()?;
    if tunnels.len() > 8 || servers.len() > 16 {
        return invalid("at most 8 tunnels and 16 servers");
    }
    Ok(KillSwitch { name: name.into(), lan, tunnels, servers })
}

impl KillSwitch {
    /// Rule ids and rules, the ones that let something out first, the one that blocks the rest last.
    fn rules(&self) -> Vec<(String, Rule)> {
        let make = |what: &str, about: &str, action: &str| {
            Rule::plain(format!("VPN Kill Switch ({}): {what}", self.name).chars().take(80).collect(), "VPN Kill Switch", about, "out", action)
        };
        let mut out: Vec<(String, Rule)> = Vec::new();
        for (i, t) in self.tunnels.iter().enumerate() {
            let r = make(&format!("tunnel {t}"), "Allow outgoing traffic through VPN tunnel interface.", "allow");
            out.push((format!("killswitch-iface-{i}"), Rule { interface: t.clone(), ..r }));
        }
        for (i, (addr, port, proto)) in self.servers.iter().enumerate() {
            let r = make("server", "Allow connecting to the VPN server endpoint.", "allow");
            let r = Rule { remote_addresses: vec![addr.clone()], remote_ports: port.clone(), protocol: proto.clone(), ..r };
            out.push((format!("killswitch-ep-{i}"), r));
        }
        let r = make("DHCP", "Allow DHCP lease requests.", "allow");
        let r = Rule {
            protocol: "udp".into(),
            local_ports: "68".into(),
            remote_ports: "67".into(),
            remote_addresses: vec![
                "255.255.255.255".into(),
                "10.0.0.0/8".into(),
                "172.16.0.0/12".into(),
                "192.168.0.0/16".into(),
            ],
            ..r
        };
        out.push(("killswitch-dhcp4".into(), r));
        let r6 = make("DHCPv6", "Allow DHCPv6 lease requests.", "allow");
        let r6 = Rule {
            protocol: "udp".into(),
            local_ports: "546".into(),
            remote_ports: "547".into(),
            remote_addresses: vec!["ff02::1:2".into()],
            ..r6
        };
        out.push(("killswitch-dhcp6".into(), r6));
        if self.lan {
            // Explicitly block outbound LAN DNS/DoT/NBNS/mDNS/LLMNR (53, 853, 137, 5353, 5355)
            // ABOVE killswitch-lan4/6 so local name resolution cannot leak outside the VPN tunnel.
            for (id, what, list) in [
                ("killswitch-lan4-dns", "block LAN DNS", LAN4),
                ("killswitch-lan6-dns", "block LAN DNS IPv6", LAN6),
            ] {
                let r = make(what, "Block outbound DNS/DoT/mDNS/LLMNR/NBNS to local network outside the VPN tunnel.", "deny");
                out.push((
                    id.into(),
                    Rule {
                        protocol: "any".into(),
                        remote_ports: KS_LAN_BLOCK_PORTS.into(),
                        remote_addresses: list.iter().map(|a| a.to_string()).collect(),
                        ..r
                    },
                ));
            }
            for (id, what, list) in [("killswitch-lan4", "local network", LAN4), ("killswitch-lan6", "local network IPv6", LAN6)] {
                let r = make(what, "Allow the local network.", "allow");
                out.push((id.into(), Rule { remote_addresses: list.iter().map(|a| a.to_string()).collect(), ..r }));
            }
        }
        out.push(("killswitch-deny".into(), make("block outside VPN", "Block all outgoing traffic outside the VPN tunnel.", "deny")));
        out
    }

    fn json(&self, was_enabled: bool) -> Value {
        let servers: Vec<String> = self
            .servers
            .iter()
            .map(|(a, p, t)| {
                let host = if a.contains(':') && !p.is_empty() { format!("[{a}]") } else { a.clone() };
                let port = if p.is_empty() { String::new() } else { format!(":{p}") };
                format!("{host}{port}{}", if t == "any" { String::new() } else { format!("/{t}") })
            })
            .collect();
        json!({
            "active": true, "was_enabled": was_enabled, "vpn_name": self.name, "allow_lan": self.lan,
            "interfaces": self.tunnels, "endpoints": servers,
        })
    }
}

/// A checked policy file.
struct Policy {
    rules: Vec<Rule>,
    block: Vec<&'static str>,
    logging: &'static str,
    enabled: bool,
}

fn check_policy(text: &str) -> Result<Policy> {
    let v: Value = Some(text).filter(|t| t.len() <= 4 << 20).and_then(|t| serde_json::from_str(t).ok()).unwrap_or(Value::Null);
    if v["format"] != POLICY {
        return invalid("not an NFUA Firewall policy file");
    }
    let Some(list) = v["rules"].as_array().filter(|l| l.len() <= 500) else {
        return invalid("the policy has no rule list (or more than 500 rules)");
    };
    let rules = list
        .iter()
        .map(|r| check_rule(r.as_object().ok_or_else(|| HelperError::invalid("a rule of the policy is damaged"))?))
        .collect::<Result<Vec<_>>>()?;
    let logging = v.get("logging").map_or(Some("low"), Value::as_str);
    let logging = LEVELS.iter().find(|l| logging == Some(**l)).ok_or_else(|| HelperError::invalid("the policy has a wrong log level"))?;
    let block = PROFILES.iter().copied().filter(|p| v["block_all"][p] == true).collect();
    Ok(Policy { rules, block, logging, enabled: v["enabled"] == true })
}

/// `51413/tcp|51413/udp`. A profile always names its ports: an empty entry would open all of them.
fn check_profile_ports(raw: &str) -> Result<String> {
    let parts: Vec<&str> = raw.split('|').collect();
    if parts.len() > 15 {
        return invalid("at most 15 port entries in one profile");
    }
    let one = |p: &&str| {
        let p = p.replace(' ', "");
        match p.split_once('/') {
            Some((n, proto @ ("tcp" | "udp"))) => match safety::check_ports(n, proto)? {
                n if n.is_empty() => invalid("a profile names its ports: an empty or 'any' port is not allowed"),
                n => Ok(format!("{n}/{proto}")),
            },
            _ => invalid("profile ports look like 51413/tcp|51413/udp"),
        }
    };
    Ok(parts.iter().map(one).collect::<Result<Vec<_>>>()?.join("|"))
}

// ---------------------------------------------------------------------------------------------
// The record
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct State {
    version: u32,
    networks: BTreeMap<String, String>,
    /// Network category keyed by NetworkManager connection UUID (`uuid -> "private"|"public"`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    connections: BTreeMap<String, String>,
    /// Last-known active connection UUID per interface (`iface -> uuid`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    iface_connections: BTreeMap<String, String>,
    rules: BTreeMap<String, Rule>,
    /// Rule ids as the window lists them.
    order: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kill_switch: Option<Value>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: 1,
            networks: BTreeMap::new(),
            connections: BTreeMap::new(),
            iface_connections: BTreeMap::new(),
            rules: BTreeMap::new(),
            order: Vec::new(),
            kill_switch: None,
        }
    }
}

impl State {
    fn insert(&mut self, id: &str, rule: Rule, first: bool) {
        self.order.retain(|i| i != id);
        self.order.insert(if first { 0 } else { self.order.len() }, id.into());
        self.rules.insert(id.into(), rule);
    }

    fn new_id(&self, r: &Rule) -> String {
        let seed = format!("{}|{}|{}", r.name, store::unix_now_f64(), std::process::id());
        let base = format!("r{}", &sha256_hex(seed.as_bytes())[..10]);
        (0..).map(|n| if n == 0 { base.clone() } else { format!("{base}-{n}") }).find(|i| !self.rules.contains_key(i)).unwrap_or(base)
    }

    fn block_all(&self) -> Value {
        PROFILES.iter().map(|p| (p.to_string(), json!(self.rules.get(&format!("block-all-{p}")).is_some_and(|r| r.enabled)))).collect::<Map<_, _>>().into()
    }

    fn kill_switch_effective(&self, live_active: bool, deny_present: bool) -> Value {
        let k = self.kill_switch.as_ref().filter(|k| k["active"] == true);
        let saved = k.is_some();
        let effective = saved && live_active && deny_present;
        let degraded = saved && !effective;
        let get = |key: &str, other: Value| k.and_then(|k| k.get(key).cloned()).unwrap_or(other);
        let mut out = json!({
            "active": effective,
            "configured": saved,
            "degraded": degraded,
            "allow_lan": get("allow_lan", json!(false)),
            "vpn_name": get("vpn_name", json!("")),
            "interfaces": get("interfaces", json!([])),
            "endpoints": get("endpoints", json!([])),
            "was_enabled": get("was_enabled", json!(false)),
            "conntrack_flushed": get("conntrack_flushed", json!(false)),
        });
        if let Some(warn) = k.and_then(|k| k.get("conntrack_warning")).filter(|v| v.is_string()) {
            out["conntrack_warning"] = warn.clone();
        }
        out
    }
}

/// `KEY=value` files (compat fallback for `/etc/ufw/ufw.conf`, `/etc/default/ufw`).
fn read_kv(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().trim_matches(['"', '\'']).to_string()))
        .collect()
}

/// Core networking rules always enforced by `table inet nfua_firewall`.
const BUILTIN_V4: &[(&str, &str, &str, &str, &str)] = &[
    ("Loopback (this PC to itself)", "any", "", "", "iif \"lo\" accept"),
    ("Replies to connections this PC started", "any", "", "", "ct state established,related accept"),
    ("ICMP Destination Unreachable", "ICMPv4", "", "", "icmp type destination-unreachable accept"),
    ("ICMP Time Exceeded", "ICMPv4", "", "", "icmp type time-exceeded accept"),
    ("ICMP Parameter Problem", "ICMPv4", "", "", "icmp type parameter-problem accept"),
    ("File and Printer Sharing (Echo Request - ICMPv4-In)", "ICMPv4", "", "", "icmp type echo-request accept"),
    ("DHCP client (DHCP-In)", "UDP", "68", "67", "meta nfproto ipv4 udp sport 67 udp dport 68 accept"),
    ("mDNS (UDP-In)", "UDP", "5353", "", "ip daddr 224.0.0.251 udp dport 5353 accept"),
    ("SSDP / UPnP discovery (UDP-In)", "UDP", "1900", "", "ip daddr 239.255.255.250 udp dport 1900 accept"),
];

const BUILTIN_V6: &[(&str, &str, &str, &str, &str)] = &[
    ("ICMPv6 destination unreachable", "ICMPv6", "", "", "icmpv6 type destination-unreachable accept"),
    ("ICMPv6 packet too big", "ICMPv6", "", "", "icmpv6 type packet-too-big accept"),
    ("ICMPv6 time exceeded", "ICMPv6", "", "", "icmpv6 type time-exceeded accept"),
    ("ICMPv6 parameter problem", "ICMPv6", "", "", "icmpv6 type parameter-problem accept"),
    ("ICMPv6 echo request", "ICMPv6", "", "", "icmpv6 type echo-request accept"),
    ("ICMPv6 nd router solicit", "ICMPv6", "", "", "icmpv6 type nd-router-solicit accept"),
    ("ICMPv6 nd router advert", "ICMPv6", "", "", "icmpv6 type nd-router-advert accept"),
    ("ICMPv6 nd neighbor solicit", "ICMPv6", "", "", "icmpv6 type nd-neighbor-solicit accept"),
    ("ICMPv6 nd neighbor advert", "ICMPv6", "", "", "icmpv6 type nd-neighbor-advert accept"),
    ("DHCPv6 client (DHCPV6-In)", "UDP", "546", "547", "ip6 saddr fe80::/10 udp sport 547 udp dport 546 accept"),
    ("mDNS (UDP-In, IPv6)", "UDP", "5353", "", "ip6 daddr ff02::fb udp dport 5353 accept"),
    ("SSDP / UPnP discovery (UDP-In, IPv6)", "UDP", "1900", "", "ip6 daddr ff02::f udp dport 1900 accept"),
];

/// An application profile from `/etc/nfua-firewall/applications.d` or `/etc/ufw/applications.d`.
#[derive(Debug, Clone)]
struct Profile {
    name: String,
    file: PathBuf,
    fields: BTreeMap<String, String>,
}

impl Profile {
    fn get<'a>(&'a self, key: &str, other: &'a str) -> &'a str {
        self.fields.get(key).map(String::as_str).unwrap_or(other)
    }
    fn file_name(&self) -> &str {
        self.file.file_name().and_then(|n| n.to_str()).unwrap_or("")
    }
    fn ours(&self) -> bool {
        self.file_name().starts_with(OWN_PROFILES)
    }
}

pub struct Firewall {
    cfg: Config,
    runner: Arc<dyn Runner>,
    /// `nft` or config files were touched since the snapshot was taken.
    touched: AtomicBool,
    /// The kernel side of App Guard (a stand-in below any root other than `/`).
    guard: Arc<dyn Guard>,
    monitor: appguard::monitor::Monitor,
    /// The ruleset the kernel runs now, and its generation (`None` = not known yet).
    active: std::sync::Mutex<Option<(Compiled, u64)>>,
    /// Set by an undo or revert: the generation the next commit restores.
    restoring: std::sync::Mutex<Option<u64>>,
    bus: std::sync::Mutex<Option<Arc<dyn Bus>>>,
    last_expire: std::sync::Mutex<std::time::Instant>,
    /// The current change keeps existing connections of newly blocked apps.
    skip_close: std::sync::Mutex<bool>,
    /// What the last automatic close of newly blocked apps' connections did (`GetAppGuard`).
    last_close: std::sync::Mutex<Option<Value>>,
}

/// Process-shared advisory lock (`apply.lock`) serializing all D-Bus mutations and `--firewall-apply`.
struct ApplyLock(std::fs::File);

impl Drop for ApplyLock {
    fn drop(&mut self) {
        // SAFETY: the lock file is still open (it is closed only after this).
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Every file owned by the firewall helper, with its byte content (`None` = absent), plus whether
/// the live ruleset was active and its rendered nft script.
struct Snapshot {
    files: BTreeMap<PathBuf, Option<Vec<u8>>>,
    on: bool,
    prev_script: Option<String>,
    /// The App Guard ruleset running before the change.
    guard: Option<(Compiled, u64)>,
}

impl Firewall {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        // Only the real root ever reaches the kernel; every test root gets the stand-in.
        let guard: Arc<dyn Guard> = if cfg.root == std::path::Path::new("/") {
            Arc::new(appguard::kernel::KernelGuard::new(&cfg, cfg.state_dir(INFO.state_dir).join("appguard")))
        } else {
            Arc::new(appguard::fake::FakeGuard::new())
        };
        Self::with_guard(cfg, runner, guard)
    }

    pub fn with_guard(cfg: Config, runner: Arc<dyn Runner>, guard: Arc<dyn Guard>) -> Self {
        let live_dns = cfg.root == std::path::Path::new("/");
        Self {
            monitor: appguard::monitor::Monitor::new(&cfg, live_dns),
            cfg,
            runner,
            touched: AtomicBool::new(false),
            guard,
            active: std::sync::Mutex::new(None),
            restoring: std::sync::Mutex::new(None),
            bus: std::sync::Mutex::new(None),
            last_expire: std::sync::Mutex::new(std::time::Instant::now()),
            skip_close: std::sync::Mutex::new(false),
            last_close: std::sync::Mutex::new(None),
        }
    }

    fn state_dir(&self) -> PathBuf {
        self.cfg.state_dir(INFO.state_dir)
    }

    fn acquire_apply_lock(&self) -> Result<ApplyLock> {
        let dir = self.state_dir();
        store::ensure_dir(&dir, 0o755)
            .map_err(|e| HelperError::failed(format!("cannot create firewall state dir: {e}")))?;
        let lock_path = dir.join("apply.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&lock_path)
            .map_err(|e| HelperError::failed(format!("cannot open firewall lock {}: {e}", lock_path.display())))?;
        loop {
            // SAFETY: an open descriptor for the call.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(ApplyLock(file));
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(HelperError::failed(format!("cannot lock {}: {err}", lock_path.display())));
            }
        }
    }

    // --- nftables execution

    fn nft_apply_script(&self, script: &str) -> Result<()> {
        self.touched.store(true, Ordering::Relaxed);
        let out = self
            .runner
            .run_io(Tool::Nft, &["-f", "-"], Io { stdin: Some(script), ..Io::default() })
            .map_err(HelperError::failed)?;
        if out.ok {
            Ok(())
        } else {
            Err(HelperError::failed(format!("nft: {}", out.why())))
        }
    }

    fn nft_flush(&self) -> Result<()> {
        self.nft_apply_script(NFT_FLUSH_SCRIPT)
    }

    /// Query `nft list table inet nfua_firewall`.
    /// Returns `Ok(Some(text))` if loaded and active, `Ok(None)` if not loaded (inactive),
    /// or `Err` on runner/permission failure.
    fn nft_list_live(&self) -> Result<Option<String>> {
        let out = self
            .runner
            .run(Tool::Nft, &["list", "table", "inet", NFT_TABLE])
            .map_err(HelperError::failed)?;
        if out.ok {
            if out.stdout.contains("chain input") {
                Ok(Some(out.stdout))
            } else {
                Ok(None)
            }
        } else {
            let msg = out.why();
            if msg.contains("No such file or directory") || msg.contains("does not exist") || msg.is_empty() {
                Ok(None)
            } else {
                Err(HelperError::failed(format!("nft: {msg}")))
            }
        }
    }

    fn is_live_on(&self) -> Result<bool> {
        Ok(self.nft_list_live()?.is_some())
    }

    // --- config & state persistence

    fn conf_kv(&self, path: &str) -> Result<HashMap<String, String>> {
        read_optional(&self.cfg.path(path))
            .map(|t| read_kv(&t.unwrap_or_default()))
            .map_err(|e| HelperError::failed(format!("{path}: {e}")))
    }

    /// Load `/etc/nfua-firewall/config.json`, falling back to `/etc/ufw/ufw.conf` + `/etc/default/ufw`
    /// when upgrading from a legacy UFW setup.
    fn load_config(&self) -> Result<FwConfig> {
        let path = self.cfg.path(NFUA_FW_CONF);
        if let Some(text) = read_optional(&path).map_err(|e| HelperError::failed(format!("{NFUA_FW_CONF}: {e}")))? {
            let cfg: FwConfig = serde_json::from_str(&text)
                .map_err(|e| HelperError::failed(format!("{NFUA_FW_CONF} is damaged: {e}")))?;
            return Ok(cfg.normalized());
        }
        let ufw_conf = self.conf_kv(UFW_CONF)?;
        let ufw_dflt = self.conf_kv(UFW_DEFAULTS)?;
        if ufw_conf.is_empty() && ufw_dflt.is_empty() {
            return Ok(FwConfig::default());
        }
        Ok(FwConfig {
            enabled: ufw_conf.get("ENABLED").is_some_and(|v| v == "yes"),
            loglevel: ufw_conf.get("LOGLEVEL").cloned().unwrap_or_else(|| "low".into()),
            default_input: ufw_dflt.get("DEFAULT_INPUT_POLICY").cloned().unwrap_or_else(|| "drop".into()),
            default_output: ufw_dflt.get("DEFAULT_OUTPUT_POLICY").cloned().unwrap_or_else(|| "accept".into()),
            default_forward: ufw_dflt.get("DEFAULT_FORWARD_POLICY").cloned().unwrap_or_else(|| "drop".into()),
            ipv6: ufw_dflt.get("IPV6").is_none_or(|v| v == "yes"),
            appguard: appguard::Settings::default(),
        }
        .normalized())
    }

    fn save_config(&self, cfg: &FwConfig) -> Result<()> {
        let dir = self.cfg.path(NFUA_FW_DIR);
        let text = serde_json::to_string_pretty(cfg).map_err(|e| HelperError::failed(e.to_string()))? + "\n";
        self.touched.store(true, Ordering::Relaxed);
        store::ensure_dir(&dir, 0o755)
            .and_then(|()| store::write_atomic(&self.cfg.path(NFUA_FW_CONF), text.as_bytes(), 0o644))
            .map_err(|e| HelperError::failed(format!("{NFUA_FW_CONF} could not be written: {e}")))
    }

    fn save_rules_nft(&self, script: &str) -> Result<()> {
        let dir = self.cfg.path(NFUA_FW_DIR);
        self.touched.store(true, Ordering::Relaxed);
        store::ensure_dir(&dir, 0o755)
            .and_then(|()| store::write_atomic(&self.cfg.path(NFUA_FW_RULES), script.as_bytes(), 0o640))
            .map_err(|e| HelperError::failed(format!("{NFUA_FW_RULES} could not be written: {e}")))
    }

    /// A record that cannot be read is never replaced: it says which rules belong to what.
    fn load(&self) -> Result<State> {
        let f = self.state_dir().join("state.json");
        let bad = |e: String| HelperError::failed(format!("the record of the firewall rules is damaged ({}): {e}", f.display()));
        let Some(text) = read_optional(&f).map_err(|e| bad(e.to_string()))? else { return Ok(State::default()) };
        let mut s: State = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
        s.order.retain(|i| s.rules.contains_key(i));
        let missing: Vec<String> = s.rules.keys().filter(|i| !s.order.contains(i)).cloned().collect();
        s.order.extend(missing);
        Ok(s)
    }

    fn save(&self, s: &State) -> Result<()> {
        let dir = self.state_dir();
        let text = serde_json::to_string_pretty(s).map_err(|e| HelperError::failed(e.to_string()))? + "\n";
        store::ensure_dir(&dir, 0o755)
            .and_then(|()| store::write_atomic(&dir.join("state.json"), text.as_bytes(), 0o644))
            .map_err(|e| HelperError::failed(format!("the firewall rules could not be recorded: {e}")))
    }

    fn networks(&self, s: &State) -> Networks {
        let here = safety::list(&self.cfg.path("/sys/class/net"))
            .iter()
            .filter_map(|p| {
                let name = p.file_name()?.to_str().filter(|n| *n != "lo")?;
                let state = std::fs::read_to_string(p.join("operstate")).unwrap_or_else(|_| "unknown".into());
                Some((name.to_string(), state.trim().to_string()))
            })
            .collect();
        Networks { here, types: s.networks.clone() }
    }

    /// Load application profiles from `/etc/nfua-firewall/applications.d` first, then fall back to
    /// `/etc/ufw/applications.d` (deduplicating by profile name so NFUA overrides UFW).
    fn profiles(&self) -> Vec<Profile> {
        let mut out: Vec<Profile> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for dir in [NFUA_FW_APPS, UFW_APPS] {
            for file in safety::list(&self.cfg.path(dir)) {
                let Ok(text) = std::fs::read_to_string(&file) else { continue };
                let mut cur: Option<Profile> = None;
                let flush = |cur: &mut Option<Profile>, out: &mut Vec<Profile>, seen: &mut BTreeSet<String>| {
                    if let Some(p) = cur.take() {
                        if seen.insert(p.name.clone()) {
                            out.push(p);
                        }
                    }
                };
                for l in text.lines().map(str::trim).filter(|l| !l.starts_with(['#', ';'])) {
                    if let Some(name) = l.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                        flush(&mut cur, &mut out, &mut seen);
                        cur = Some(Profile { name: name.into(), file: file.clone(), fields: BTreeMap::new() });
                    } else if let (Some((k, v)), Some(p)) = (l.split_once('='), cur.as_mut()) {
                        p.fields.insert(k.trim().to_lowercase(), v.trim().into());
                    }
                }
                flush(&mut cur, &mut out, &mut seen);
            }
        }
        out
    }

    /// A rule for a profile needs that profile.
    fn known_app(&self, r: &Rule) -> Result<()> {
        if r.app.is_empty() || self.profiles().iter().any(|p| p.name == r.app) {
            Ok(())
        } else {
            invalid(format!("no application profile is called {:?}", brief(&r.app)))
        }
    }

    fn builtin(&self, ipv6: bool) -> Vec<Value> {
        let mut out = Vec::new();
        for (name, proto, here, there, raw) in BUILTIN_V4 {
            out.push(json!({
                "name": name, "protocol": proto, "local_ports": here, "remote_ports": there,
                "family": 4, "file": "nftables", "raw": raw,
            }));
        }
        if ipv6 {
            for (name, proto, here, there, raw) in BUILTIN_V6 {
                out.push(json!({
                    "name": name, "protocol": proto, "local_ports": here, "remote_ports": there,
                    "family": 6, "file": "nftables", "raw": raw,
                }));
            }
        }
        out
    }

    /// Recompute `applied` specs for every rule in `state.order`.
    fn recompute_applied(s: &mut State, net: &Networks) {
        for id in s.order.clone() {
            let Some(r) = s.rules.get_mut(&id) else { continue };
            r.applied = if r.enabled && !lan_only_addr_invalid(r) {
                r.specs(net)
            } else {
                vec![]
            };
        }
    }

    /// Persist `config.json` & rendered `rules.nft`, then atomically load (or flush) `table inet nfua_firewall`.
    /// Persist `config.json` & rendered `rules.nft`, then atomically load (or flush) `table inet
    /// nfua_firewall`. App Guard rides along in one order: its new ruleset is staged first, nft is
    /// loaded, and only then does the kernel switch; if nft fails, nothing switches.
    fn sync_nft(&self, s: &mut State, cfg: &FwConfig, flush_when_disabled: bool) -> Result<()> {
        let net = self.networks(s);
        Self::recompute_applied(s, &net);
        let profiles = self.profiles();
        let script = render_nft_script(s, cfg, &net, &profiles)?;
        let plan = self.plan_guard(s, cfg)?;
        if let Some(p) = &plan {
            self.touched.store(true, Ordering::Relaxed);
            self.guard.stage(&p.compiled, p.generation).map_err(|e| {
                HelperError::failed(format!("App Guard could not prepare the new app rules: {e}"))
            })?;
        }
        let nft = (|| {
            self.save_config(cfg)?;
            self.save_rules_nft(&script)?;
            if cfg.enabled {
                self.nft_apply_script(&script)?;
            } else if flush_when_disabled {
                self.nft_flush()?;
            }
            Ok(())
        })();
        match (nft, plan) {
            (Err(e), Some(p)) => {
                self.guard.abandon(&p.compiled);
                Err(e)
            }
            (Err(e), None) => Err(e),
            (Ok(()), Some(p)) => self.commit_guard(s, cfg, p),
            (Ok(()), None) => Ok(()),
        }
    }

    fn killswitch_deny_present(s: &State, live_ruleset: Option<&str>) -> bool {
        let in_state = s.rules.get("killswitch-deny").is_some_and(|r| r.enabled && !r.applied.is_empty());
        if !in_state {
            return false;
        }
        let Some(text) = live_ruleset else {
            return false;
        };
        let mut in_output = false;
        for line in text.lines() {
            let t = line.trim();
            if t.starts_with("chain output") {
                in_output = true;
            } else if t.starts_with("chain ") {
                in_output = false;
            } else if in_output && t.contains("drop") && t.contains(KS_DENY_MARKER) {
                return true;
            }
        }
        false
    }

    fn live_kill_switch(&self) -> Result<Value> {
        let s = self.load()?;
        let live_table = self.nft_list_live().ok().flatten();
        let live_active = live_table.is_some();
        let deny_present = Self::killswitch_deny_present(&s, live_table.as_deref());
        Ok(s.kill_switch_effective(live_active, deny_present))
    }

    fn state(&self) -> Result<Value> {
        let s = self.load()?;
        let cfg = self.load_config()?;
        let net = self.networks(&s);
        let mut rules = Vec::new();
        let mut active_pos = 0i64;
        let guard_active = self.active_guard(&s, &cfg);
        for id in &s.order {
            let r = &s.rules[id];
            if r.is_app_guard() {
                let enforced = guard_active.as_ref().is_some_and(|(c, _)| c.enforced.contains(id));
                let status = match r.enabled {
                    false => "disabled",
                    _ if enforced => "active",
                    _ => "waiting",
                };
                let mut v = json!(r);
                if let Some(m) = v.as_object_mut() {
                    m.remove("applied");
                }
                v["id"] = json!(id);
                v["origin"] = json!("nfua-firewall");
                v["status"] = json!(status);
                v["layer"] = json!("appguard");
                v["ufw_count"] = json!(0);
                v["position"] = json!(-1);
                rules.push(v);
                continue;
            }
            let mut applied: Vec<String> = r.applied.iter().map(Spec::key).collect();
            let mut want: Vec<String> = if r.enabled && !lan_only_addr_invalid(r) {
                r.specs(&net).iter().map(Spec::key).collect()
            } else {
                vec![]
            };
            applied.sort();
            want.sort();
            let status = match r.enabled {
                false => "disabled",
                _ if want.is_empty() => "waiting",
                _ if want != applied => "stale",
                _ => "active",
            };
            let place = if status == "active" {
                let p = active_pos;
                active_pos += 1;
                p
            } else {
                -1
            };
            let mut v = json!(r);
            if let Some(m) = v.as_object_mut() {
                m.remove("applied");
            }
            v["id"] = json!(id);
            v["origin"] = json!("nfua-firewall");
            v["status"] = json!(status);
            v["ufw_count"] = json!(r.applied.len());
            v["position"] = json!(place);
            v["layer"] = json!("nft");
            rules.push(v);
        }
        let (live_str, live_table) = match self.nft_list_live() {
            Ok(Some(t)) => ("active".to_string(), Some(t)),
            Ok(None) => ("inactive".to_string(), None),
            Err(e) => (format!("unknown: {}", e.message), None),
        };
        let networks: Vec<Value> =
            net.here.iter().map(|(n, st)| json!({"name": n, "state": st, "category": net.category(n)})).collect();
        let profiles: Vec<Value> = self
            .profiles()
            .iter()
            .map(|p| json!({
                "name": p.name, "title": p.get("title", &p.name), "description": p.get("description", ""),
                "ports": p.get("ports", ""), "file": p.file_name(), "ours": p.ours(), "lan_only": lan_only(&p.name),
            }))
            .collect();
        let kill_switch = s.kill_switch_effective(
            live_str == "active",
            Self::killswitch_deny_present(&s, live_table.as_deref()),
        );
        Ok(json!({
            "service": env!("CARGO_PKG_VERSION"),
            "enabled": cfg.enabled,
            "status": live_str,
            "logging": cfg.loglevel,
            "defaults": {
                "incoming": cfg.default_input,
                "outgoing": cfg.default_output,
                "routed": cfg.default_forward,
            },
            "ipv6": cfg.ipv6,
            "networks": networks,
            "categories": net.all(),
            "connections": s.connections,
            "iface_connections": s.iface_connections,
            "rules": rules,
            "builtin": self.builtin(cfg.ipv6),
            "profiles": profiles,
            "block_all": s.block_all(),
            "kill_switch": kill_switch,
            "appguard": self.guard_summary(&cfg, guard_active.as_ref()),
        }))
    }

    fn export(&self) -> Result<Value> {
        let s = self.state()?;
        let rules: Vec<Value> = s["rules"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["route"] != true && !PROTECTED.iter().any(|p| r["id"].as_str().unwrap_or("").starts_with(p)))
            .map(|r| {
                FIELDS
                    .iter()
                    .filter(|k| !r[**k].is_null())
                    .map(|k| (k.to_string(), r[*k].clone()))
                    .collect::<Map<_, _>>()
                    .into()
            })
            .collect();
        let (d, t) = store::local_time(store::unix_now());
        Ok(json!({
            "format": POLICY, "version": 1, "exported": format!("{d}T{t}"), "enabled": s["enabled"],
            "logging": s["logging"], "defaults": s["defaults"], "networks": s["categories"],
            "block_all": s["block_all"], "rules": rules,
        }))
    }

    fn ruleset(&self) -> String {
        if let Ok(Some(live)) = self.nft_list_live() {
            return live;
        }
        match (self.load(), self.load_config()) {
            (Ok(s), Ok(cfg)) => {
                let net = self.networks(&s);
                let profiles = self.profiles();
                match render_nft_script(&s, &cfg, &net, &profiles) {
                    Ok(rendered) => format!("# NFUA Firewall (inactive — rendered preview)\n{rendered}"),
                    Err(e) => format!("# Failed to render ruleset: {}", e.message),
                }
            }
            (Err(e), _) | (_, Err(e)) => format!("# Failed to load firewall state: {}", e.message),
        }
    }

    // --- a change, all of it or none

    /// Everything a reset or rule change persists on disk.
    fn own_files(&self) -> Vec<PathBuf> {
        vec![
            self.cfg.path(NFUA_FW_CONF),
            self.cfg.path(NFUA_FW_RULES),
            self.state_dir().join("state.json"),
        ]
    }

    fn snapshot(&self, s: &State, cfg: &FwConfig) -> Result<Snapshot> {
        let mut files = BTreeMap::new();
        for p in self.own_files() {
            let old = match std::fs::read(&p) {
                Ok(b) => Some(b),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(HelperError::failed(format!("{}: {e}", p.display()))),
            };
            files.insert(p, old);
        }
        let prev_script = if cfg.enabled {
            let net = self.networks(s);
            let profiles = self.profiles();
            render_nft_script(s, cfg, &net, &profiles).ok()
        } else {
            None
        };
        Ok(Snapshot { files, on: cfg.enabled, prev_script, guard: self.active_guard(s, cfg) })
    }

    /// Every file back byte for byte, then reload the previous `nftables` state.
    fn roll_back(&self, snap: &Snapshot) -> String {
        let mut bad = Vec::new();
        for p in self.own_files().iter().chain(snap.files.keys()).collect::<BTreeSet<_>>() {
            let old = snap.files.get(p).cloned().flatten();
            if std::fs::read(p).ok() == old {
                continue;
            }
            if let Some(parent) = p.parent() {
                if old.is_some() {
                    let _ = store::ensure_dir(parent, 0o755);
                }
            }
            bad.extend(store::apply(&[store::Change { path: p.clone(), content: old }]).err().map(|e| e.message));
        }
        let nft_res = if snap.on {
            if let Some(ref script) = snap.prev_script {
                self.nft_apply_script(script)
            } else {
                Ok(())
            }
        } else {
            self.nft_flush()
        };
        bad.extend(nft_res.err().map(|e| e.message));
        bad.extend(self.roll_back_guard(snap.guard.as_ref()).err());
        if bad.is_empty() {
            "the old rules are back".into()
        } else {
            format!("putting the old rules back failed in part: {}", bad.join("; "))
        }
    }

    fn change<T>(&self, work: impl FnOnce(&mut State, &mut FwConfig) -> Result<T>) -> Result<T> {
        self.change_then(work, |_| Ok(()))
    }

    /// `change`, then `after` while the apply lock is still held; if `after` fails, the whole
    /// change is rolled back.
    fn change_then<T>(
        &self,
        work: impl FnOnce(&mut State, &mut FwConfig) -> Result<T>,
        after: impl FnOnce(&T) -> Result<()>,
    ) -> Result<T> {
        let _lock = self.acquire_apply_lock()?;
        let mut s = self.load()?;
        let mut cfg = self.load_config()?;
        let before = self.snapshot(&s, &cfg)?;
        self.touched.store(false, Ordering::Relaxed);
        let result = work(&mut s, &mut cfg)
            .and_then(|v| self.save(&s).map(|()| v))
            .and_then(|v| after(&v).map(|()| v));
        result.map_err(|e| {
            if !self.touched.load(Ordering::Relaxed) {
                return e;
            }
            let after = self.roll_back(&before);
            HelperError::new(e.kind, format!("{} ({after})", e.message))
        })
    }

    /// A program rule never reaches the system's own init, whatever name it is given.
    fn check_target(&self, r: &Rule) -> Result<()> {
        if r.is_app_guard() && self.untouchable_target(&r.program, &r.program_match) {
            return invalid("the system's own init program cannot get network rules");
        }
        Ok(())
    }

    /// A rule of the user must not be the same spec as one of a switch: removing it would open the
    /// switch.
    fn check_alias(&self, s: &State, r: &Rule) -> Result<()> {
        let net = self.networks(s);
        let held: BTreeSet<String> = s
            .rules
            .iter()
            .filter(|(id, _)| PROTECTED.iter().any(|p| id.starts_with(p)))
            .flat_map(|(_, r)| r.applied.iter().cloned().chain(if r.enabled { r.specs(&net) } else { vec![] }))
            .map(|x| x.key())
            .collect();
        if r.specs(&net).iter().any(|x| held.contains(&x.key())) {
            return invalid("this rule is the same as one of a built-in switch (Block all or VPN Kill Switch)");
        }
        Ok(())
    }

    fn resolve(&self, s: &State, id: &str) -> Result<String> {
        if PROTECTED.iter().any(|p| id.starts_with(p)) {
            return invalid("this rule belongs to a built-in switch; use the switch instead");
        }
        if s.rules.contains_key(id) {
            return Ok(id.into());
        }
        invalid("this rule does not exist any more")
    }

    fn insert_rule(&self, s: &mut State, r: &Rule) -> Result<String> {
        self.known_app(r)?;
        self.check_alias(s, r)?;
        let id = s.new_id(r);
        s.insert(&id, r.clone(), false);
        Ok(id)
    }

    fn add(&self, s: &mut State, cfg: &FwConfig, r: &Rule, elevated: bool, risky_confirmed: bool) -> Result<String> {
        self.check_target(r)?;
        let profiles = self.profiles();
        let now_risky = self.risky_rule(r);
        let loopback = r.is_app_guard() && r.loopback;
        let now_switch = rule_is_policy_weakening(r, &profiles) || now_risky || loopback;
        if (!elevated && now_switch) || (!risky_confirmed && now_risky) {
            return Err(HelperError::new(
                crate::error::Kind::Refused,
                "firewall policy changed during authorization: administrator confirmation is required",
            ));
        }
        let id = self.insert_rule(s, r)?;
        self.sync_nft(s, cfg, false)?;
        Ok(id)
    }

    fn update(
        &self,
        s: &mut State,
        cfg: &FwConfig,
        id: &str,
        r: &Rule,
        elevated: bool,
        risky_confirmed: bool,
    ) -> Result<String> {
        self.check_target(r)?;
        self.known_app(r)?;
        let id = self.resolve(s, id)?;
        let profiles = self.profiles();
        let now_risky = self.risky_rule(r);
        let weakens = rule_is_policy_weakening(r, &profiles) || now_risky || (r.is_app_guard() && r.loopback);
        let touches_blocking = s.rules.get(&id).is_some_and(|old| matches!(old.action.as_str(), "deny" | "reject"));
        if (!elevated && (weakens || touches_blocking)) || (!risky_confirmed && now_risky) {
            return Err(HelperError::new(
                crate::error::Kind::Refused,
                "firewall policy changed during authorization: administrator confirmation is required",
            ));
        }
        self.check_alias(s, r)?;
        s.rules.insert(id.clone(), r.clone());
        self.sync_nft(s, cfg, false)?;
        Ok(id)
    }

    fn switch_rules(
        &self,
        s: &mut State,
        cfg: &FwConfig,
        ids: &[String],
        on: bool,
        elevated: bool,
        risky_confirmed: bool,
    ) -> Result<()> {
        let resolved: Vec<String> = ids.iter().map(|id| self.resolve(s, id)).collect::<Result<Vec<_>>>()?;
        let profiles = self.profiles();
        let now_risky = on
            && resolved.iter().any(|id| {
                s.rules
                    .get(id)
                    .is_some_and(|r| self.risky_rule(&Rule { enabled: true, ..r.clone() }))
            });
        let now_switch = now_risky
            || resolved.iter().any(|id| {
                let Some(r) = s.rules.get(id) else { return false };
                if !on && matches!(r.action.as_str(), "deny" | "reject") {
                    return true;
                }
                if on {
                    let mut enabled_r = r.clone();
                    enabled_r.enabled = true;
                    if rule_is_policy_weakening(&enabled_r, &profiles) {
                        return true;
                    }
                }
                false
            });
        if (!elevated && now_switch) || (!risky_confirmed && now_risky) {
            return Err(HelperError::new(
                crate::error::Kind::Refused,
                "firewall policy changed during authorization: administrator confirmation is required",
            ));
        }
        for id in &resolved {
            if on {
                self.check_alias(s, &s.rules[id].clone())?;
            }
        }
        for id in resolved {
            s.rules.entry(id).and_modify(|r| r.enabled = on);
        }
        self.sync_nft(s, cfg, false)
    }

    fn delete(&self, s: &mut State, cfg: &FwConfig, ids: &[String], elevated: bool) -> Result<()> {
        // Look all of them up first: an unknown id deletes nothing.
        let found = ids.iter().map(|i| self.resolve(s, i)).collect::<Result<Vec<_>>>()?;
        if !elevated
            && found
                .iter()
                .any(|id| s.rules.get(id).is_some_and(|r| matches!(r.action.as_str(), "deny" | "reject")))
        {
            return Err(HelperError::new(
                crate::error::Kind::Refused,
                "firewall policy changed during authorization: administrator confirmation is required",
            ));
        }
        for id in found {
            s.rules.remove(&id);
            s.order.retain(|i| *i != id);
        }
        self.sync_nft(s, cfg, false)
    }

    // --- allowed apps

    /// Own IPv4 networks of the connected interfaces of these types.
    fn lan(&self, net: &Networks, profiles: &[String]) -> Result<Vec<String>> {
        let o = self.runner.run(Tool::Ip, &["-j", "-4", "addr"]).map_err(HelperError::failed)?;
        let v: Value = serde_json::from_str(&o.stdout).ok().filter(|_| o.ok).unwrap_or(Value::Null);
        let mut out = Vec::new();
        for link in v.as_array().into_iter().flatten() {
            let name = link["ifname"].as_str().unwrap_or("");
            let up = net.here.iter().any(|(n, st)| n == name && st == "up");
            if !up || !profiles.iter().any(|p| p == net.category(name)) {
                continue;
            }
            for a in link["addr_info"].as_array().into_iter().flatten() {
                let text = format!("{}/{}", a["local"].as_str().unwrap_or(""), a["prefixlen"].as_u64().unwrap_or(99));
                out.extend(
                    safety::check_address(&text)
                        .ok()
                        .flatten()
                        .filter(|n| is_private(n) && !out.contains(n)),
                );
            }
        }
        Ok(out)
    }

    /// Entries that are "this app is allowed in", and nothing more special.
    fn app_rules(s: &State, name: &str) -> Vec<String> {
        s.order
            .iter()
            .filter(|id| {
                let r = &s.rules[*id];
                r.app == name
                    && (r.direction.as_str(), r.action.as_str()) == ("in", "allow")
                    && r.local_addresses.is_empty()
                    && r.interface.is_empty()
                    && (r.remote_addresses.is_empty()
                        || (lan_only(name)
                            && r.group == "Allowed apps"
                            && r.remote_addresses.iter().all(|a| is_private(a))))
            })
            .cloned()
            .collect()
    }

    fn allow_app(&self, s: &mut State, cfg: &FwConfig, name: &str, profiles: &[String]) -> Result<()> {
        let Some(app) = self.profiles().into_iter().find(|p| p.name == name) else {
            return invalid(format!("no application profile {:?}", brief(name)));
        };
        let (lan, mut from) = (lan_only(name), Vec::new());
        if lan && !profiles.is_empty() {
            from = self.lan(&self.networks(s), profiles)?;
            if from.is_empty() {
                return invalid(format!("{name} is allowed only from the local network, and no {} network is connected", profiles.join(" or ")));
            }
        }
        let mut mine = Self::app_rules(s, name);
        if mine.is_empty() {
            if profiles.is_empty() {
                return Ok(());
            }
            let title = Some(app.get("title", name)).filter(|t| check_name(t).is_ok()).unwrap_or(name);
            let r = Rule { app: name.into(), ..Rule::plain(title.into(), "Allowed apps", "", "in", "allow") };
            let id = s.new_id(&r);
            s.insert(&id, r, false);
            mine.push(id);
        }
        for (n, id) in mine.iter().enumerate() {
            if n > 0 || profiles.is_empty() {
                s.rules.remove(id);
                s.order.retain(|x| x != id);
                continue;
            }
            if let Some(r) = s.rules.get_mut(id) {
                r.enabled = true;
                r.profiles = profiles.to_vec();
                if lan {
                    r.remote_addresses = from.clone();
                }
            }
        }
        self.sync_nft(s, cfg, false)
    }

    fn allowed(&self, s: &mut State, cfg: &FwConfig, key: &str, profiles: &[String], elevated: bool) -> Result<()> {
        let public = profiles.iter().any(|p| p == "public");
        let private = profiles.iter().any(|p| p == "private");
        match key.split_once(':') {
            Some(("app", name)) => {
                if !elevated {
                    let now_switch = public || (private && {
                        let app_profs = self.profiles();
                        app_profs.iter().find(|p| p.name == name).is_none_or(|p| {
                            let ports = p.get("ports", "");
                            ports.trim().is_empty() || is_wide_profile_ports(ports)
                        })
                    });
                    if now_switch {
                        return Err(HelperError::new(
                            crate::error::Kind::Refused,
                            "firewall policy changed during authorization: administrator confirmation is required",
                        ));
                    }
                }
                self.allow_app(s, cfg, name, profiles)
            }
            Some(("rule", id)) => {
                let id = self.resolve(s, id)?;
                let mut r = s.rules[&id].clone();
                if !elevated {
                    let now_switch = public
                        || matches!(r.action.as_str(), "deny" | "reject")
                        || (private && {
                            let mut sim = r.clone();
                            sim.enabled = true;
                            sim.profiles = profiles.to_vec();
                            rule_is_policy_weakening(&sim, &self.profiles())
                        });
                    if now_switch {
                        return Err(HelperError::new(
                            crate::error::Kind::Refused,
                            "firewall policy changed during authorization: administrator confirmation is required",
                        ));
                    }
                }
                r.enabled = !profiles.is_empty();
                if r.enabled {
                    r.profiles = profiles.to_vec();
                    self.check_alias(s, &r)?;
                }
                r.applied = vec![];
                s.rules.insert(id, r);
                self.sync_nft(s, cfg, false)
            }
            _ => invalid("not an entry of the list of allowed apps"),
        }
    }

    fn app_allowed_on_private(&self, name: &str) -> Result<bool> {
        let s = self.load()?;
        Ok(Self::app_rules(&s, name).iter().any(|id| {
            let r = &s.rules[id];
            r.enabled && !r.applied.is_empty() && r.profiles.iter().any(|p| p == "private")
        }))
    }

    fn file_sharing(&self) -> Result<bool> {
        self.app_allowed_on_private(FILE_SHARING)
    }

    fn network_discovery(&self) -> Result<bool> {
        self.app_allowed_on_private(NETWORK_DISCOVERY)
    }

    // --- switches

    fn set_block_all_state(s: &mut State, profile: &str, on: bool) {
        let id = format!("block-all-{profile}");
        s.rules.remove(&id);
        s.order.retain(|i| *i != id);
        if on {
            let label = if profile == "private" { "Private networks" } else { "Guest or public networks" };
            let about = "Turn on or off: block all incoming connections, including those in the list of allowed apps.";
            let name = format!("Block all incoming connections ({label})");
            let r = Rule { profiles: vec![profile.into()], ..Rule::plain(name, "NFUA Firewall", about, "in", "deny") };
            s.insert(&id, r, true);
        }
    }

    fn block_all(&self, s: &mut State, cfg: &FwConfig, profile: &str, on: bool) -> Result<()> {
        Self::set_block_all_state(s, profile, on);
        self.sync_nft(s, cfg, false)
    }

    /// Reconcile every profile-scoped and `LAN_ONLY` rule against current interface categories and subnets.
    fn reconcile_rules(&self, s: &mut State, cfg: &FwConfig) -> Result<()> {
        let net = self.networks(s);
        for id in s.order.clone() {
            let Some(r) = s.rules.get(&id) else { continue };
            if !r.enabled || id.starts_with("killswitch-") || !is_lan_only_inbound_allow(r) {
                continue;
            }
            let profiles = r.profiles.clone();
            let from = self.lan(&net, &profiles)?;
            if let Some(rm) = s.rules.get_mut(&id) {
                rm.remote_addresses = from;
            }
        }
        self.sync_nft(s, cfg, false)
    }

    /// Make the rules that depend on the type of a network again.
    fn set_category(&self, s: &mut State, cfg: &FwConfig, iface: &str, category: &str) -> Result<()> {
        s.networks.insert(iface.into(), category.into());
        if let Some(uuid) = s.iface_connections.get(iface).cloned() {
            s.connections.insert(uuid, category.into());
        }
        self.reconcile_rules(s, cfg)
    }

    /// Persist a network category keyed by NetworkManager connection UUID, bind `iface` if given,
    /// and reconcile all profile-scoped and LAN-only rules.
    fn set_connection_category(&self, s: &mut State, cfg: &FwConfig, uuid: &str, iface: &str, category: &str) -> Result<()> {
        s.connections.insert(uuid.into(), category.into());
        if !iface.is_empty() {
            s.iface_connections.insert(iface.into(), uuid.into());
            s.networks.insert(iface.into(), category.into());
        }
        self.reconcile_rules(s, cfg)
    }

    /// Reconcile an interface after NetworkManager connection/roaming/subnet changes.
    /// Unknown or absent connection UUIDs default safely to `"public"`.
    fn reconcile_interface(&self, s: &mut State, cfg: &FwConfig, iface: &str, uuid: &str) -> Result<()> {
        let cat = if !uuid.is_empty() {
            s.iface_connections.insert(iface.into(), uuid.into());
            if s.connections.get(uuid).is_some_and(|c| c == "private") {
                "private"
            } else {
                "public"
            }
        } else {
            s.iface_connections.remove(iface);
            "public"
        };
        s.networks.insert(iface.into(), cat.into());
        self.reconcile_rules(s, cfg)
    }

    /// Switch every tracked/present interface to `"public"` (e.g. on suspend/resume) and reconcile rules.
    fn set_all_public(&self, s: &mut State, cfg: &FwConfig) -> Result<()> {
        let present: Vec<String> = self.networks(s).here.into_iter().map(|(n, _)| n).collect();
        for iface in present {
            s.networks.insert(iface, "public".into());
        }
        for val in s.networks.values_mut() {
            *val = "public".into();
        }
        s.iface_connections.clear();
        self.reconcile_rules(s, cfg)
    }

    /// Best-effort conntrack flush when Kill Switch activates so pre-existing
    /// non-VPN flows cannot bypass `chain output` via `ct state established,related accept`.
    /// Routed through `self.runner` (`Tool::Conntrack`) for path pinning and test fencing.
    /// Returns `true` iff `conntrack -F` executed and exited 0.
    fn flush_conntrack_best_effort(&self) -> bool {
        match self.runner.run(Tool::Conntrack, &["-F"]) {
            Ok(out) if out.ok => true,
            Ok(_) => {
                eprintln!(
                    "nfua-helperd: firewall: {} -F failed; existing connections may persist",
                    Tool::Conntrack.path()
                );
                false
            }
            Err(_) => {
                eprintln!("nfua-helperd: firewall: conntrack binary not found; existing connections may persist");
                false
            }
        }
    }

    fn clear_kill_switch_state(s: &mut State) -> Option<Value> {
        for id in s.order.clone().iter().filter(|i| i.starts_with("killswitch-")) {
            s.rules.remove(id);
        }
        s.order.retain(|i| !i.starts_with("killswitch-"));
        s.kill_switch.take().filter(|k| k["active"] == true)
    }

    fn kill_switch(&self, s: &mut State, cfg: &mut FwConfig, want: Option<&KillSwitch>) -> Result<()> {
        let before = Self::clear_kill_switch_state(s);
        let Some(k) = want else {
            // Keep the firewall active (never silently disable) when the kill switch turns off.
            let _ = before;
            return self.sync_nft(s, cfg, false);
        };
        let was_on = before
            .as_ref()
            .map(|k| k["was_enabled"] == true)
            .unwrap_or_else(|| self.is_live_on().unwrap_or(cfg.enabled));
        // Insert in reverse at index 0 so state.order holds killswitch-* in exact k.rules() order:
        // tunnels -> endpoints -> DHCP -> LAN DNS drop -> LAN allow -> final drop.
        for (id, r) in k.rules().into_iter().rev() {
            s.insert(&id, r, true);
        }
        cfg.enabled = true;
        self.sync_nft(s, cfg, false)?;
        let mut ks_val = k.json(was_on);
        let flushed = self.flush_conntrack_best_effort();
        if let Some(obj) = ks_val.as_object_mut() {
            obj.insert("conntrack_flushed".into(), json!(flushed));
            if !flushed {
                obj.insert(
                    "conntrack_warning".into(),
                    json!("conntrack flush unavailable or failed; pre-existing non-VPN connections may persist until closed"),
                );
            }
        }
        s.kill_switch = Some(ks_val);
        Ok(())
    }

    fn set_defaults(&self, s: &mut State, cfg: &mut FwConfig, want: &[(&'static str, String)]) -> Result<()> {
        for (dir, policy) in want {
            match *dir {
                "incoming" => cfg.default_input = norm_policy(policy, "drop"),
                "outgoing" => cfg.default_output = norm_policy(policy, "accept"),
                "routed" => cfg.default_forward = norm_policy(policy, "drop"),
                _ => {}
            }
        }
        self.sync_nft(s, cfg, false)
    }

    /// The rules as a policy file and as byte copies. Returns the path of the policy file.
    fn backup(&self, why: &str) -> Result<String> {
        let files: Vec<PathBuf> = self.own_files().into_iter().filter(|p| p.exists()).collect();
        store::backup(&self.state_dir(), "firewall", &files)?;
        let name = format!("{}-{why}.json", store::local_stamp(store::unix_now()));
        let text = serde_json::to_string_pretty(&self.export()?).unwrap_or_default() + "\n";
        store::write_atomic(&self.state_dir().join("backups").join(&name), text.as_bytes(), 0o600)
            .map_err(|e| HelperError::failed(format!("the backup could not be made: {e}")))?;
        Ok(format!("/var/lib/{}/backups/{name}", INFO.state_dir))
    }

    fn restore_defaults(&self) -> Result<String> {
        let kept = self.backup("before-restore-defaults")?;
        self.change(|s, cfg| {
            *s = State {
                networks: std::mem::take(&mut s.networks),
                connections: std::mem::take(&mut s.connections),
                iface_connections: std::mem::take(&mut s.iface_connections),
                ..State::default()
            };
            *cfg = FwConfig::default();
            self.sync_nft(s, cfg, true)
        })?;
        Ok(kept)
    }

    fn import(&self, p: &Policy) -> Result<String> {
        p.rules.iter().try_for_each(|r| self.known_app(r))?;
        let kept = self.backup("before-import")?;
        self.change(|s, cfg| {
            *s = State {
                networks: std::mem::take(&mut s.networks),
                connections: std::mem::take(&mut s.connections),
                iface_connections: std::mem::take(&mut s.iface_connections),
                ..State::default()
            };
            *cfg = FwConfig::default();
            for r in &p.rules {
                self.insert_rule(s, r)?;
            }
            for profile in &p.block {
                Self::set_block_all_state(s, profile, true);
            }
            cfg.loglevel = p.logging.into();
            cfg.enabled = p.enabled;
            self.sync_nft(s, cfg, true)
        })?;
        Ok(kept)
    }

    /// Change the ports of one of this system's own profiles (`nfua-fw-*`), persisting to
    /// `/etc/nfua-firewall/applications.d/` and reloading `nftables` atomically if enabled.
    fn set_profile(&self, name: &str, ports: &str) -> Result<()> {
        let _lock = self.acquire_apply_lock()?;
        let Some(p) = self.profiles().into_iter().find(|p| p.name == name && p.ours()) else {
            return invalid(format!("only the profiles this system installed ({OWN_PROFILES}*) can be changed"));
        };
        let old = std::fs::read_to_string(&p.file).map_err(|e| HelperError::failed(e.to_string()))?;
        let (mut here, mut done) = (false, false);
        let new: String = old
            .split_inclusive('\n')
            .map(|l| {
                let t = l.trim();
                if t.starts_with('[') {
                    here = t == format!("[{name}]");
                }
                if here && t.split_once('=').is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("ports")) {
                    done = true;
                    return format!("ports={ports}\n");
                }
                l.to_string()
            })
            .collect();
        if !done {
            return invalid("this profile has no ports to change");
        }
        let target_dir = self.cfg.path(NFUA_FW_APPS);
        store::ensure_dir(&target_dir, 0o755)
            .map_err(|e| HelperError::failed(format!("{NFUA_FW_APPS}: {e}")))?;
        let target_file = target_dir.join(p.file_name());
        let written = store::apply(&[store::Change::write(target_file, new)])?;
        let reload = || -> Result<()> {
            let mut s = self.load()?;
            let cfg = self.load_config()?;
            self.sync_nft(&mut s, &cfg, false)?;
            self.save(&s)
        };
        reload().map_err(|e| {
            let e = store::undo(&written, e.message);
            let _ = reload();
            e
        })
    }
}

fn rules_text_has_ks_marker(text: &str) -> bool {
    text.contains(KS_DENY_MARKER) || text.contains("block outside VPN")
}

/// Minimal fail-closed emergency `table inet nfua_firewall` loaded by `boot_apply` if both dynamic
/// rendering AND the persisted `/etc/nfua-firewall/rules.nft` fail to load.
fn emergency_nft_script(kill_switch: bool) -> &'static str {
    if kill_switch {
        "add table inet nfua_firewall\n\
flush table inet nfua_firewall\n\n\
table inet nfua_firewall {\n\
    chain input {\n\
        type filter hook input priority filter; policy drop;\n\
        iif \"lo\" accept\n\
        ct state invalid drop\n\
        ct state established,related accept\n\
    }\n\n\
    chain forward {\n\
        type filter hook forward priority filter; policy drop;\n\
        ct state invalid drop\n\
    }\n\n\
    chain output {\n\
        type filter hook output priority filter; policy drop;\n\
        oif \"lo\" accept\n\
        ct state invalid drop\n\
        drop comment \"nfua-ks-deny emergency fail-closed\"\n\
    }\n\
}\n"
    } else {
        "add table inet nfua_firewall\n\
flush table inet nfua_firewall\n\n\
table inet nfua_firewall {\n\
    chain input {\n\
        type filter hook input priority filter; policy drop;\n\
        iif \"lo\" accept\n\
        ct state invalid drop\n\
        ct state established,related accept\n\
    }\n\n\
    chain forward {\n\
        type filter hook forward priority filter; policy drop;\n\
        ct state invalid drop\n\
    }\n\n\
    chain output {\n\
        type filter hook output priority filter; policy accept;\n\
        oif \"lo\" accept\n\
        ct state invalid drop\n\
        ct state established,related accept\n\
    }\n\
}\n"
    }
}

fn boot_apply_fail_closed(fw: &Firewall, log: &dyn Fn(&str), reason: &str) -> i32 {
    let rules_path = fw.cfg.path(NFUA_FW_RULES);
    let saved = std::fs::read_to_string(&rules_path).ok();
    let has_ks = saved.as_deref().is_some_and(rules_text_has_ks_marker);
    if let Some(ref script) = saved {
        match fw.nft_apply_script(script) {
            Ok(()) => {
                log(&format!(
                    "nfua-firewall: {reason}; applied persisted {NFUA_FW_RULES} as fail-closed fallback"
                ));
                return 1;
            }
            Err(e) => {
                log(&format!(
                    "nfua-firewall: {reason}; persisted {NFUA_FW_RULES} also failed ({}); loading emergency fail-closed table",
                    e.message
                ));
            }
        }
    } else {
        log(&format!(
            "nfua-firewall: {reason}; {NFUA_FW_RULES} unavailable; loading emergency fail-closed table"
        ));
    }
    let emergency = emergency_nft_script(has_ks);
    match fw.nft_apply_script(emergency) {
        Ok(()) => log(&format!(
            "nfua-firewall: loaded emergency fail-closed table (kill_switch={has_ks})"
        )),
        Err(e) => log(&format!(
            "nfua-firewall: CRITICAL: emergency fail-closed nft load failed: {}",
            e.message
        )),
    }
    1
}

/// Boot helper for `nfua-firewall.service` (`nfua-helperd --firewall-apply`).
/// Reads `/etc/nfua-firewall/config.json` + `/var/lib/nfua-firewall/state.json` and applies
/// `table inet nfua_firewall` atomically via `nft -f -` when enabled, or flushes when disabled.
/// Fails CLOSED (falls back to persisted `rules.nft`, then minimal emergency drop policy) whenever
/// the firewall is enabled or `config.json` is unreadable while `rules.nft` exists.
pub fn boot_apply(cfg: Config, runner: Arc<dyn Runner>, log: &dyn Fn(&str)) -> i32 {
    boot_apply_with(Firewall::new(cfg, runner), log)
}

/// `boot_apply` with a given firewall (the kernel stand-in in tests).
fn boot_apply_with(fw: Firewall, log: &dyn Fn(&str)) -> i32 {
    let _lock = match fw.acquire_apply_lock() {
        Ok(l) => Some(l),
        Err(e) => {
            log(&format!("nfua-firewall: warning: could not acquire apply lock ({}); continuing", e.message));
            None
        }
    };
    // A risky change that was never confirmed lost its timer with the reboot.
    fw.revert_pending_at_boot(log);
    let rules_path = fw.cfg.path(NFUA_FW_RULES);
    let fw_cfg = match fw.load_config() {
        Ok(c) => c,
        Err(e) => {
            if std::fs::symlink_metadata(&rules_path).is_ok() {
                return boot_apply_fail_closed(
                    &fw,
                    log,
                    &format!("failed to read config ({})", e.message),
                );
            }
            log(&format!("nfua-firewall: failed to read config: {}", e.message));
            return 1;
        }
    };
    if !fw_cfg.enabled {
        if let Err(e) = fw.nft_flush() {
            log(&format!("nfua-firewall: failed to flush nftables table: {}", e.message));
            return 1;
        }
        if let Err(e) = fw.guard.unload() {
            log(&format!("nfua-firewall: App Guard could not be removed: {e}"));
        }
        log("nfua-firewall: disabled; flushed table inet nfua_firewall");
        return 0;
    }

    let mut state = match fw.load() {
        Ok(s) => s,
        Err(e) => {
            return boot_apply_fail_closed(
                &fw,
                log,
                &format!("failed to read state ({})", e.message),
            );
        }
    };
    let net = fw.networks(&state);
    Firewall::recompute_applied(&mut state, &net);
    let profiles = fw.profiles();
    let script = match render_nft_script(&state, &fw_cfg, &net, &profiles) {
        Ok(s) => s,
        Err(e) => {
            return boot_apply_fail_closed(
                &fw,
                log,
                &format!("failed to render ruleset ({})", e.message),
            );
        }
    };
    if let Err(e) = fw.nft_apply_script(&script) {
        return boot_apply_fail_closed(
            &fw,
            log,
            &format!("failed to load rendered nftables ruleset ({})", e.message),
        );
    }
    if let Err(e) = fw.save_rules_nft(&script) {
        log(&format!("nfua-firewall: warning: applied ruleset but failed to persist {NFUA_FW_RULES}: {}", e.message));
    }
    log("nfua-firewall: applied nftables ruleset (table inet nfua_firewall)");
    fw.boot_guard(&state, &fw_cfg, log)
}

/// A local address or network (RFC1918 / link-local / loopback / ULA; rejects CGNAT, public, and overbroad masks).
fn is_private(a: &str) -> bool {
    let (host, prefix) = match a.split_once('/') {
        Some((h, p)) => match p.parse::<u32>() {
            Ok(n) => (h, Some(n)),
            Err(_) => return false,
        },
        None => (a, None),
    };
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v)) => {
            let p = prefix.unwrap_or(32);
            if p > 32 {
                return false;
            }
            let o = v.octets();
            (o[0] == 10 && p >= 8)
                || (o[0] == 172 && (16..=31).contains(&o[1]) && p >= 12)
                || (o[0] == 192 && o[1] == 168 && p >= 16)
                || (o[0] == 169 && o[1] == 254 && p >= 16)
                || (o[0] == 127 && p >= 8)
        }
        Ok(IpAddr::V6(v)) => {
            let p = prefix.unwrap_or(128);
            if p > 128 {
                return false;
            }
            let s = v.segments();
            ((s[0] & 0xfe00) == 0xfc00 && p >= 7)
                || ((s[0] & 0xffc0) == 0xfe80 && p >= 10)
                || (v == Ipv6Addr::LOCALHOST && p == 128)
        }
        Err(_) => false,
    }
}

fn shown(r: &Rule) -> Value {
    json!({
        "name": r.name, "direction": r.direction, "action": r.action, "protocol": r.protocol, "app": r.app,
        "local_ports": r.local_ports, "remote_ports": r.remote_ports, "local_addresses": r.local_addresses,
        "remote_addresses": r.remote_addresses, "profiles": r.profiles, "interface": r.interface, "enabled": r.enabled,
    })
}

fn check_ids(ids: &[String]) -> Result<()> {
    if (1..=200).contains(&ids.len()) { Ok(()) } else { invalid("1 to 200 rules can be changed at once") }
}

fn check_profile(p: &str) -> Result<()> {
    if PROFILES.contains(&p) { Ok(()) } else { invalid("a network type is private or public") }
}

fn check_uuid(u: &str) -> Result<()> {
    let ok = (1..=128).contains(&u.len())
        && u.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if ok { Ok(()) } else { invalid("invalid connection UUID") }
}

/// Count how many ports a comma/colon/hyphen port spec spans (saturated to `u32::MAX`).
fn port_spec_width(spec: &str) -> u32 {
    let mut total = 0u32;
    for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        if let Some((a, b)) = part.split_once(':').or_else(|| part.split_once('-')) {
            if let (Ok(lo), Ok(hi)) = (a.parse::<u32>(), b.parse::<u32>()) {
                total = total.saturating_add(hi.saturating_sub(lo).saturating_add(1));
            }
        } else if part.parse::<u32>().is_ok() {
            total = total.saturating_add(1);
        }
    }
    total
}

/// True when a port spec spans more than 256 ports (e.g. `1:65535`).
fn is_wide_port_spec(spec: &str) -> bool {
    port_spec_width(spec) > 256
}

/// True when an app profile port definition (`80/tcp|1:65535/udp`) opens a wide port range.
fn is_wide_profile_ports(ports: &str) -> bool {
    let mut total = 0u32;
    for part in ports.split('|') {
        let num = part.split('/').next().unwrap_or("");
        total = total.saturating_add(port_spec_width(num));
    }
    total > 256
}

/// Policy-weakening inbound rules require `SWITCH` (`auth_admin`) rather than cached `CHANGE`.
/// Covers both `"allow"` and `"limit"`, resolves app profile ports when `!r.app.is_empty()`,
/// and requires `SWITCH` for any inbound `allow`/`limit` targeting `"public"`.
fn rule_is_policy_weakening(r: &Rule, profiles: &[Profile]) -> bool {
    if !r.enabled || r.direction != "in" || !matches!(r.action.as_str(), "allow" | "limit") {
        return false;
    }
    if r.profiles.iter().any(|p| p == "public") {
        return true;
    }
    if !r.app.is_empty() {
        let Some(prof) = profiles.iter().find(|p| p.name == r.app) else {
            // Fail closed on unknown app profile.
            return true;
        };
        let ports = prof.get("ports", "");
        return ports.trim().is_empty() || is_wide_profile_ports(ports);
    }
    r.local_ports.is_empty() || r.local_ports == "any" || is_wide_port_spec(&r.local_ports)
}

impl Service for Firewall {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        type Fields = HashMap<String, OwnedValue>;
        let read = |run: Box<dyn FnOnce() -> Result<Reply> + Send>| Prepared::new(Access::Read(READ), json!({}), move |_| run());
        let empty = |_| Reply::Empty;
        Ok(match method {
            "GetState" => read(Box::new(move || self.state().map(|v| Reply::Text(v.to_string())))),
            "GetRuleset" => read(Box::new(move || Ok(Reply::Text(self.ruleset())))),
            "ExportPolicy" => read(Box::new(move || {
                self.export().map(|v| Reply::Text(serde_json::to_string_pretty(&v).unwrap_or_default()))
            })),
            "GetFileSharing" => read(Box::new(move || self.file_sharing().map(Reply::Bool))),
            "GetNetworkDiscovery" => read(Box::new(move || self.network_discovery().map(Reply::Bool))),
            "GetVpnKillSwitch" => read(Box::new(move || self.live_kill_switch().map(|v| Reply::Text(v.to_string())))),
            "AddRule" => {
                let rule = check_rule(&plain(args::<(Fields,)>(body)?.0))?;
                let profiles = self.profiles();
                let risky = self.risky_rule(&rule);
                let loopback = rule.is_app_guard() && rule.loopback;
                let elevated = rule_is_policy_weakening(&rule, &profiles) || risky || loopback;
                let action = if elevated { SWITCH } else { CHANGE };
                Prepared::new(Access::Change(action), shown(&rule), move |_| {
                    let work = |s: &mut State, cfg: &mut FwConfig| self.add(s, cfg, &rule, elevated, risky);
                    if risky { self.risky_change(work) } else { self.change(work) }.map(Reply::Text)
                })
            }
            "UpdateRule" => {
                let (id, raw): (String, Fields) = args(body)?;
                let rule = check_rule(&plain(raw))?;
                let profiles = self.profiles();
                let risky = self.risky_rule(&rule);
                let weakens = rule_is_policy_weakening(&rule, &profiles) || risky || (rule.is_app_guard() && rule.loopback);
                let touches_blocking = match self.load() {
                    Ok(s) => s.rules.get(&id).is_some_and(|old| matches!(old.action.as_str(), "deny" | "reject")),
                    Err(_) => true,
                };
                let elevated = weakens || touches_blocking;
                let action = if elevated { SWITCH } else { CHANGE };
                Prepared::new(Access::Change(action), json!({"id": brief(&id), "new": shown(&rule)}), move |_| {
                    let work = |s: &mut State, cfg: &mut FwConfig| self.update(s, cfg, &id, &rule, elevated, risky);
                    if risky { self.risky_change(work) } else { self.change(work) }.map(Reply::Text)
                })
            }
            "SetRulesEnabled" => {
                let (ids, on): (Vec<String>, bool) = args(body)?;
                check_ids(&ids)?;
                let profiles = self.profiles();
                let risky = on
                    && self.load().is_ok_and(|s| {
                        ids.iter().filter_map(|id| s.rules.get(id)).any(|r| self.risky_rule(&Rule { enabled: true, ..r.clone() }))
                    });
                let needs_switch = risky || match self.load() {
                    Ok(s) => ids.iter().any(|id| {
                        let Some(r) = s.rules.get(id) else { return false };
                        if !on && matches!(r.action.as_str(), "deny" | "reject") {
                            return true;
                        }
                        if on {
                            let mut enabled_r = r.clone();
                            enabled_r.enabled = true;
                            if rule_is_policy_weakening(&enabled_r, &profiles) {
                                return true;
                            }
                        }
                        false
                    }),
                    Err(_) => true,
                };
                let elevated = needs_switch;
                let action = if elevated { SWITCH } else { CHANGE };
                let log = json!({"ids": ids.iter().map(|i| brief(i)).collect::<Vec<_>>(), "enabled": on});
                Prepared::new(Access::Change(action), log, move |_| {
                    let work = |s: &mut State, cfg: &mut FwConfig| self.switch_rules(s, cfg, &ids, on, elevated, risky);
                    if risky { self.risky_change(work) } else { self.change(work) }.map(empty)
                })
            }
            "DeleteRules" | "DeleteRule" => {
                let ids = if method == "DeleteRule" { vec![args::<(String,)>(body)?.0] } else { args::<(Vec<String>,)>(body)?.0 };
                check_ids(&ids)?;
                let touches_blocking = match self.load() {
                    Ok(s) => ids.iter().any(|id| {
                        s.rules.get(id).is_some_and(|r| matches!(r.action.as_str(), "deny" | "reject"))
                    }),
                    Err(_) => true,
                };
                let elevated = touches_blocking;
                let action = if elevated { SWITCH } else { CHANGE };
                let log = json!({"ids": ids.iter().map(|i| brief(i)).collect::<Vec<_>>()});
                Prepared::new(Access::Change(action), log, move |_| {
                    self.change(|s, cfg| self.delete(s, cfg, &ids, elevated)).map(empty)
                })
            }
            "SetAllowedApp" => {
                let (key, private, public): (String, bool, bool) = args(body)?;
                let on = [("private", private), ("public", public)];
                let profiles: Vec<String> = on.iter().filter(|p| p.1).map(|p| p.0.to_string()).collect();
                let needs_switch = if public {
                    true
                } else {
                    match key.split_once(':') {
                        Some(("app", name)) if private => {
                            let app_profs = self.profiles();
                            app_profs.iter().find(|p| p.name == name).is_none_or(|p| {
                                let ports = p.get("ports", "");
                                ports.trim().is_empty() || is_wide_profile_ports(ports)
                            })
                        }
                        Some(("rule", id)) => match self.load() {
                            Ok(s) => s.rules.get(id).is_some_and(|r| {
                                if matches!(r.action.as_str(), "deny" | "reject") {
                                    return true;
                                }
                                if private {
                                    let mut sim = r.clone();
                                    sim.enabled = true;
                                    sim.profiles = profiles.clone();
                                    rule_is_policy_weakening(&sim, &self.profiles())
                                } else {
                                    false
                                }
                            }),
                            Err(_) => true,
                        },
                        _ => false,
                    }
                };
                let elevated = needs_switch;
                let action = if elevated { SWITCH } else { CHANGE };
                let log = json!({"key": key.chars().take(100).collect::<String>(), "profiles": profiles});
                Prepared::new(Access::Change(action), log, move |_| {
                    self.change(|s, cfg| self.allowed(s, cfg, &key, &profiles, elevated)).map(empty)
                })
            }
            "SetFileSharing" => {
                let (on,): (bool,) = args(body)?;
                let action = if on { SWITCH } else { CHANGE };
                Prepared::new(Access::Change(action), json!({"on": on}), move |_| {
                    let profiles: Vec<String> = if on { vec!["private".into()] } else { vec![] };
                    self.change(|s, cfg| self.allow_app(s, cfg, FILE_SHARING, &profiles)).map(empty)
                })
            }
            "SetNetworkDiscovery" => {
                let (on,): (bool,) = args(body)?;
                Prepared::new(Access::Change(CHANGE), json!({"on": on}), move |_| {
                    let profiles: Vec<String> = if on { vec!["private".into()] } else { vec![] };
                    self.change(|s, cfg| self.allow_app(s, cfg, NETWORK_DISCOVERY, &profiles)).map(empty)
                })
            }
            "SetNetworkCategory" => {
                let (iface, category): (String, String) = args(body)?;
                safety::check_iface(&iface)?;
                check_profile(&category)?;
                let action = if category == "private" { SWITCH } else { CHANGE };
                Prepared::new(Access::Change(action), json!({"iface": iface, "category": category}), move |_| {
                    self.change(|s, cfg| self.set_category(s, cfg, &iface, &category)).map(empty)
                })
            }
            "SetConnectionCategory" => {
                let (uuid, iface, category): (String, String, String) = args(body)?;
                check_uuid(&uuid)?;
                if !iface.is_empty() {
                    safety::check_iface(&iface)?;
                }
                check_profile(&category)?;
                let action = if category == "private" { SWITCH } else { CHANGE };
                Prepared::new(
                    Access::Change(action),
                    json!({"uuid": uuid, "iface": iface, "category": category}),
                    move |_| self.change(|s, cfg| self.set_connection_category(s, cfg, &uuid, &iface, &category)).map(empty),
                )
            }
            "ReconcileInterface" => {
                let (iface, uuid): (String, String) = args(body)?;
                safety::check_iface(&iface)?;
                if !uuid.is_empty() {
                    check_uuid(&uuid)?;
                }
                // Require SWITCH (auth_admin) so a non-root caller in a cached CHANGE window
                // cannot promote a public interface to private; root NM dispatcher bypasses Polkit.
                Prepared::new(
                    Access::Change(SWITCH),
                    json!({"iface": iface, "uuid": uuid}),
                    move |_| self.change(|s, cfg| self.reconcile_interface(s, cfg, &iface, &uuid)).map(empty),
                )
            }
            "SetAllPublic" => Prepared::new(Access::Change(CHANGE), json!({}), move |_| {
                self.change(|s, cfg| self.set_all_public(s, cfg)).map(empty)
            }),
            "SetLogging" => {
                let (level,): (String,) = args(body)?;
                if !LEVELS.contains(&level.as_str()) {
                    return invalid(format!("the log level must be one of: {}", LEVELS.join(", ")));
                }
                let action = if level == "off" { SWITCH } else { CHANGE };
                Prepared::new(Access::Change(action), json!({"level": level}), move |_| {
                    self.change(|s, cfg| {
                        cfg.loglevel = level;
                        self.sync_nft(s, cfg, false)
                    })
                    .map(empty)
                })
            }
            "UpdateAppProfile" => {
                let (name, ports): (String, String) = args(body)?;
                let ports = check_profile_ports(&ports)?;
                check_name(&name)?;
                let action = if is_wide_profile_ports(&ports) { SWITCH } else { CHANGE };
                Prepared::new(Access::Change(action), json!({"name": name, "ports": ports}), move |_| {
                    self.set_profile(&name, &ports).map(empty)
                })
            }
            "SetEnabled" => {
                let (on, raw): (bool, Vec<Fields>) = args(body)?;
                if raw.len() > 50 || (!on && !raw.is_empty()) {
                    return invalid("rules can only be added (at most 50) while turning the firewall on");
                }
                let rules = raw.into_iter().map(|r| check_rule(&plain(r))).collect::<Result<Vec<_>>>()?;
                let log = json!({"on": on, "add_first": rules.iter().map(shown).collect::<Vec<_>>()});
                Prepared::new(Access::Change(SWITCH), log, move |_| {
                    self.change(|s, cfg| {
                        if !on {
                            Self::clear_kill_switch_state(s);
                        }
                        for r in &rules {
                            self.insert_rule(s, r)?;
                        }
                        cfg.enabled = on;
                        self.sync_nft(s, cfg, true)
                    })
                    .map(empty)
                })
            }
            "SetBlockAll" => {
                let (profile, on): (String, bool) = args(body)?;
                check_profile(&profile)?;
                Prepared::new(Access::Change(SWITCH), json!({"profile": profile, "on": on}), move |_| {
                    self.change(|s, cfg| self.block_all(s, cfg, &profile, on)).map(empty)
                })
            }
            "SetVpnKillSwitch" => {
                let (on, raw): (bool, Fields) = args(body)?;
                let want = if on { Some(check_kill_switch(&plain(raw))?) } else { None };
                let log = want.as_ref().map_or(json!({"on": false}), |k| k.json(false));
                Prepared::new(Access::Change(SWITCH), log, move |_| {
                    self.change(|s, cfg| self.kill_switch(s, cfg, want.as_ref())).map(empty)
                })
            }
            "SetDefaults" => {
                let (i, o, r): (String, String, String) = args(body)?;
                let mut want = Vec::new();
                for (dir, v) in [("incoming", i), ("outgoing", o), ("routed", r)] {
                    match v.as_str() {
                        "" => {}
                        "allow" | "deny" | "reject" => want.push((dir, v)),
                        _ => return invalid("a default must be allow, deny, reject, or empty to keep it"),
                    }
                }
                if want.is_empty() {
                    return invalid("no default was given");
                }
                let log: Map<String, Value> = want.iter().map(|(d, v)| (d.to_string(), json!(v))).collect();
                Prepared::new(Access::Change(SWITCH), Value::Object(log), move |_| {
                    self.change(|s, cfg| self.set_defaults(s, cfg, &want)).map(empty)
                })
            }
            "RestoreDefaults" => Prepared::new(Access::Change(SWITCH), json!({}), move |_| self.restore_defaults().map(Reply::Text)),
            "ImportPolicy" => {
                let policy = check_policy(&args::<(String,)>(body)?.0)?;
                let log = json!({"rules": policy.rules.len(), "enabled": policy.enabled, "block_all": policy.block});
                Prepared::new(Access::Change(SWITCH), log, move |_| self.import(&policy).map(Reply::Text))
            }
            "GetAppGuard" => read(Box::new(move || self.get_app_guard().map(|v| Reply::Text(v.to_string())))),
            "ListAppRules" => read(Box::new(move || self.list_app_rules().map(|v| Reply::Text(v.to_string())))),
            "ListAppGuardHistory" => read(Box::new(move || Ok(Reply::Text(json!(self.history().list()).to_string())))),
            "IdentifyProgram" => {
                let (path,): (String,) = args(body)?;
                Prepared::new(Access::Read(READ), json!({}), move |caller| {
                    self.identify(caller, &path).map(|v| Reply::Text(v.to_string()))
                })
            }
            "MonitorOpen" => {
                let (raw,): (Fields,) = args(body)?;
                let mut o = super::Options::new(raw);
                let opts = appguard::monitor::Opts {
                    reverse_dns: o.flag("reverse_dns")?.unwrap_or(false),
                    include_listen: o.flag("include_listen")?.unwrap_or(false),
                    include_loopback: o.flag("include_loopback")?.unwrap_or(false),
                };
                o.finish()?;
                Prepared::new(Access::Watch(MONITOR), json!({}), move |caller| {
                    let reverse = opts.reverse_dns || self.load_config().is_ok_and(|c| c.appguard.reverse_dns);
                    let opts = appguard::monitor::Opts { reverse_dns: reverse, ..opts };
                    self.monitor_open(caller, opts).map(Reply::Text)
                })
            }
            "MonitorPoll" => {
                let (token, since): (String, u64) = args(body)?;
                Prepared::new(Access::Watch(MONITOR), json!({}), move |caller| {
                    self.monitor_poll(caller, &token, since).map(|v| Reply::Text(v.to_string()))
                })
            }
            "MonitorClose" => {
                let (token,): (String,) = args(body)?;
                Prepared::new(Access::Watch(MONITOR), json!({}), move |caller| {
                    self.monitor_close(caller, &token);
                    Ok(Reply::Empty)
                })
            }
            "SetAppVerdict" => {
                let (path, verdict, raw): (String, String, Fields) = args(body)?;
                if !matches!(verdict.as_str(), "allow" | "block" | "default") {
                    return invalid("the verdict must be allow, block or default");
                }
                let mut o = super::Options::new(raw);
                let mut matcher = o.text("match")?.unwrap_or_else(|| "exe".into());
                if o.flag("inherit")?.unwrap_or(false) {
                    matcher = "exe+children".into();
                }
                let v = guard_glue::AppVerdict {
                    close_existing: o.flag("close_existing")?.unwrap_or(true),
                    loopback: o.flag("loopback")?.unwrap_or(false),
                    pin: o.flag("pin")?.unwrap_or(false),
                    path,
                    verdict,
                    matcher,
                };
                o.finish()?;
                // Same checks as any program rule.
                let probe: Map<String, Value> = [
                    ("name", json!("App")), ("direction", json!("out")), ("program", json!(v.path)),
                    ("program_match", json!(v.matcher)), ("loopback", json!(v.loopback)),
                ]
                .into_iter()
                .map(|(k, x)| (k.to_string(), x))
                .collect();
                let probe_rule = check_rule(&probe)?;
                let critical = self.critical_target(&v.path, &v.matcher).is_some();
                let risky = v.verdict == "block" && critical;
                let elevated = risky || v.loopback;
                let action = if elevated { SWITCH } else { CHANGE };
                let log = json!({"path": brief(&v.path), "verdict": v.verdict, "match": v.matcher, "loopback": v.loopback});
                Prepared::new(Access::Change(action), log, move |_| {
                    let work = |s: &mut State, cfg: &mut FwConfig| {
                        self.set_app_verdict(s, cfg, &v, &probe_rule, elevated, risky)
                    };
                    if risky { self.risky_change(work) } else { self.change(work) }.map(Reply::Text)
                })
            }
            "AddAppNetRule" => {
                let (path, raw): (String, Fields) = args(body)?;
                let mut f = plain(raw);
                if f.contains_key("program") || f.contains_key("direction") {
                    return invalid("the program and direction come from the call itself");
                }
                f.insert("program".into(), json!(path));
                f.insert("direction".into(), json!("out"));
                f.entry("group".to_string()).or_insert_with(|| json!(guard_glue::APP_GROUP));
                if !f.contains_key("name") {
                    f.insert("name".into(), json!(format!("App: {}", appguard::ident::display_name(&path))));
                }
                let rule = check_rule(&f)?;
                let risky = self.risky_rule(&rule);
                let elevated = rule.loopback || risky;
                let action = if elevated { SWITCH } else { CHANGE };
                Prepared::new(Access::Change(action), shown(&rule), move |_| {
                    let work = |s: &mut State, cfg: &mut FwConfig| {
                        self.add_app_net_rule(s, cfg, &rule, elevated, risky)
                    };
                    if risky { self.risky_change(work) } else { self.change(work) }.map(Reply::Text)
                })
            }
            "CloseConnections" => {
                let (list,): (Vec<(u64, u64, String)>,) = args(body)?;
                if list.is_empty() || list.len() > 4096 {
                    return invalid("give 1 to 4096 connections");
                }
                let pairs: Vec<(u64, u64)> = list.iter().map(|(c, st, _)| (*c, *st)).collect();
                Prepared::new(Access::Change(CHANGE), json!({"count": pairs.len()}), move |caller| {
                    self.close_connections(caller, &pairs).map(Reply::U32)
                })
            }
            "SetAppGuardOptions" => {
                let (raw,): (Fields,) = args(body)?;
                let mut o = super::Options::new(raw);
                let g = guard_glue::GuardOptions {
                    enabled: o.flag("enabled")?,
                    mode: o.text("mode")?,
                    hardened: o.flag("hardened")?,
                    attrib: o.flag("attrib")?,
                    fail: o.text("fail")?,
                    udp_bytes: o.flag("udp_bytes")?,
                    reverse_dns: o.flag("reverse_dns")?,
                    alerts: o.flag("alerts")?,
                };
                o.finish()?;
                if g.mode.as_deref().is_some_and(|m| !matches!(m, "allow" | "deny")) {
                    return invalid("the mode must be allow or deny");
                }
                if g.fail.as_deref().is_some_and(|m| !matches!(m, "lockdown" | "alert")) {
                    return invalid("fail must be lockdown or alert");
                }
                let risky = g.risky();
                let action = if risky { SWITCH } else { CHANGE };
                let log = json!({"mode": g.mode, "enabled": g.enabled, "fail": g.fail, "hardened": g.hardened});
                Prepared::new(Access::Change(action), log, move |_| {
                    let work = |s: &mut State, cfg: &mut FwConfig| self.set_options(s, cfg, &g);
                    if risky { self.risky_change(work) } else { self.change(work) }.map(Reply::U64)
                })
            }
            "ConfirmGeneration" => {
                let (generation,): (u64,) = args(body)?;
                Prepared::new(Access::Change(CHANGE), json!({"generation": generation}), move |_| {
                    self.confirm(generation).map(empty)
                })
            }
            "UndoAppGuard" => Prepared::new(Access::Change(CHANGE), json!({}), move |_| {
                self.undo().map(Reply::U64)
            }),
            _ => return Err(not_supported(method)),
        })
    }

    /// A live view keeps the helper running.
    fn busy(&self) -> bool {
        self.expire_sessions();
        self.monitor.busy()
    }

    fn connect(&self, bus: Arc<dyn Bus>) {
        *self.bus.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bus);
    }

    fn stop(&self) {
        self.monitor.expire(&*self.guard, &|_| false);
    }
}

#[path = "firewall_appguard.rs"]
mod guard_glue;

#[cfg(test)]
#[path = "firewall_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "firewall_appguard_tests.rs"]
mod appguard_tests;

#[cfg(test)]
mod fx2_tests {
    use super::*;
    use crate::runner::{Io, Output, Runner};
    use crate::testing::{ok, temp_root, Bench};
    use std::sync::Mutex;

    type Fields = HashMap<&'static str, ZValue<'static>>;

    /// Stateful fake `nft` + `ip` runner that stores the last loaded nftables table in memory.
    struct FakeNftRunner {
        live_table: Mutex<Option<String>>,
        ip_json: Mutex<String>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeNftRunner {
        fn new(live_active: bool, ip_json: &str) -> Arc<Self> {
            let initial = if live_active {
                Some("table inet nfua_firewall {\n    chain input {\n        type filter hook input priority filter; policy drop;\n    }\n}\n".into())
            } else {
                None
            };
            Arc::new(Self {
                live_table: Mutex::new(initial),
                ip_json: Mutex::new(ip_json.into()),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn table(&self) -> String {
            self.live_table.lock().unwrap().clone().unwrap_or_default()
        }

        fn lines(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Runner for FakeNftRunner {
        fn run_io(&self, tool: Tool, args: &[&str], io: Io<'_>) -> std::result::Result<Output, String> {
            self.calls.lock().unwrap().push(format!("{tool:?} {}", args.join(" ")));
            if tool == Tool::Ip {
                return ok(&self.ip_json.lock().unwrap());
            }
            if tool == Tool::Conntrack {
                return Err("conntrack not installed in fake runner".into());
            }
            assert_eq!(tool, Tool::Nft);
            match args {
                ["list", "table", "inet", "nfua_firewall"] => {
                    if let Some(ref t) = *self.live_table.lock().unwrap() {
                        ok(t)
                    } else {
                        Ok(Output {
                            ok: false,
                            code: Some(1),
                            stdout: String::new(),
                            stderr: "Error: No such file or directory\nlist table inet nfua_firewall\n".into(),
                        })
                    }
                }
                ["-f", "-"] => {
                    let script = io.stdin.unwrap_or("");
                    if script.contains("delete table inet nfua_firewall") {
                        *self.live_table.lock().unwrap() = None;
                    } else {
                        *self.live_table.lock().unwrap() = Some(script.to_string());
                    }
                    ok("")
                }
                _ => panic!("unexpected nft args: {args:?}"),
            }
        }
    }

    fn setup(tag: &str, live_active: bool, ip_json: &'static str) -> (crate::testing::TempRoot, Bench, Arc<FakeNftRunner>) {
        let r = temp_root(tag);
        r.write(
            NFUA_FW_CONF,
            r#"{"enabled":true,"loglevel":"low","default_input":"drop","default_output":"accept","default_forward":"drop","ipv6":true}"#,
        );
        for (n, st) in [("lan0", "up"), ("wlan0", "up"), ("lo", "unknown")] {
            r.write(&format!("/sys/class/net/{n}/operstate"), st);
        }
        r.write(
            &format!("{NFUA_FW_APPS}/nfua-fw-sharing"),
            "[File and Printer Sharing]\ntitle=File sharing\nports=445/tcp\n\n[Network Discovery]\nports=3702/udp\n",
        );
        r.write(&format!("{NFUA_FW_APPS}/nfua-fw-web"), "[Web]\ntitle=Web\nports=80/tcp\n");
        let run = FakeNftRunner::new(live_active, ip_json);
        let b = Bench::new(&r.config(), Arc::new(Firewall::new(r.config(), run.clone())));
        (r, b, run)
    }

    #[test]
    fn kill_switch_allow_lan_blocks_lan_dns_above_lan_allow() {
        let (_r, b, run) = setup(
            "fx2-ks-dns",
            true,
            r#"[{"ifname":"lan0","addr_info":[{"local":"192.168.1.5","prefixlen":24}]}]"#,
        );
        let opts = Fields::from([
            ("vpn_name", "Proton".into()),
            ("allow_lan", true.into()),
            ("interfaces", vec!["wg0"].into()),
        ]);
        b.call("SetVpnKillSwitch", &(true, opts)).unwrap();
        let nft = run.table();
        let wg_pos = nft.lines().position(|l| l.contains("oifname \"wg0\" accept")).expect("tunnel allow");
        let dns_tcp_pos = nft
            .lines()
            .position(|l| l.contains("ip daddr 192.168.0.0/16 tcp dport { 53, 853, 137, 5353, 5355 } drop"))
            .expect("IPv4 TCP LAN DNS/DoT/NBNS/mDNS/LLMNR drop");
        let dns_udp_pos = nft
            .lines()
            .position(|l| l.contains("ip daddr 192.168.0.0/16 udp dport { 53, 853, 137, 5353, 5355 } drop"))
            .expect("IPv4 UDP LAN DNS/DoT/NBNS/mDNS/LLMNR drop");
        let lan_allow_pos = nft
            .lines()
            .position(|l| l.contains("ip daddr 192.168.0.0/16 accept"))
            .expect("IPv4 LAN allow");
        let final_drop_pos = nft
            .lines()
            .position(|l| l.trim().starts_with("drop comment \"nfua-ks-deny VPN Kill Switch (Proton): block outside VPN\""))
            .expect("final kill-switch drop");
        let out_start = nft.lines().position(|l| l.trim().starts_with("chain output")).expect("chain output");
        let out_estab_pos = nft
            .lines()
            .enumerate()
            .skip(out_start)
            .find(|(_, l)| l.contains("ct state established,related accept"))
            .map(|(i, _)| i)
            .expect("output ct state established,related accept");
        assert!(wg_pos < dns_tcp_pos && wg_pos < dns_udp_pos, "tunnel allow must precede LAN DNS drop");
        assert!(dns_tcp_pos < lan_allow_pos && dns_udp_pos < lan_allow_pos, "LAN DNS drop must precede LAN allow");
        assert!(lan_allow_pos < final_drop_pos, "LAN allow must precede final outbound drop");
        assert!(final_drop_pos < out_estab_pos, "killswitch-deny MUST precede ct state established,related accept:\n{nft}");

        // Forward chain also enforces non-VPN egress drop before ct state established,related accept.
        let fwd_start = nft.lines().position(|l| l.trim().starts_with("chain forward")).expect("chain forward");
        let fwd_drop_pos = nft
            .lines()
            .enumerate()
            .skip(fwd_start)
            .find(|(_, l)| l.contains("oifname != \"wg0\" drop comment \"nfua-ks-fwd-deny\""))
            .map(|(i, _)| i)
            .expect("forward kill-switch drop");
        let fwd_estab_pos = nft
            .lines()
            .enumerate()
            .skip(fwd_start)
            .find(|(_, l)| l.contains("ct state established,related accept"))
            .map(|(i, _)| i)
            .expect("forward ct state established,related accept");
        assert!(fwd_drop_pos < fwd_estab_pos, "forward kill-switch drop must precede established,related:\n{nft}");

        let dns6_tcp_pos = nft
            .lines()
            .position(|l| l.contains("ip6 daddr fc00::/7 tcp dport { 53, 853, 137, 5353, 5355 } drop"))
            .expect("IPv6 TCP LAN DNS drop");
        let dns6_udp_pos = nft
            .lines()
            .position(|l| l.contains("ip6 daddr fc00::/7 udp dport { 53, 853, 137, 5353, 5355 } drop"))
            .expect("IPv6 UDP LAN DNS drop");
        let lan6_pos = nft
            .lines()
            .position(|l| l.contains("ip6 daddr fc00::/7 accept"))
            .expect("IPv6 LAN allow");
        assert!(dns6_tcp_pos < lan6_pos && dns6_udp_pos < lan6_pos, "IPv6 LAN DNS drop must precede IPv6 LAN allow");
    }

    #[test]
    fn kill_switch_verifies_live_nft_and_set_enabled_false_clears_atomically() {
        // config.json has enabled=true, but live nft table is missing/inactive!
        let (_r, b, run) = setup("fx2-ks-live", false, "[]");
        b.call("SetVpnKillSwitch", &(true, Fields::from([("allow_lan", false.into())]))).unwrap();
        assert!(run.lines().contains(&"Nft -f -".to_string()), "must load nft table when live status is inactive");
        assert_eq!(b.json("GetVpnKillSwitch", &())["active"], true);

        // SetEnabled(false) must atomically clear kill_switch rules & state and flush table.
        b.call("SetEnabled", &(false, Vec::<Fields>::new())).unwrap();
        let ks = b.json("GetVpnKillSwitch", &());
        assert_eq!(ks["active"], false);
        assert_eq!(ks["configured"], false);
        assert!(run.table().is_empty(), "live nft table must be deleted when disabled");
    }

    #[test]
    fn split_file_sharing_and_network_discovery_and_recompute_lan_cidrs() {
        let (_r, b, run) = setup(
            "fx2-split-uuid",
            true,
            r#"[{"ifname":"wlan0","addr_info":[{"local":"192.168.10.20","prefixlen":24}]}]"#,
        );
        // Set wlan0 private via connection UUID.
        b.call("SetConnectionCategory", &("uuid-home-1", "wlan0", "private")).unwrap();
        // Turning on Network Discovery MUST NOT open File and Printer Sharing (TCP 445).
        b.call("SetNetworkDiscovery", &(true,)).unwrap();
        let disc_on = match b.call("GetNetworkDiscovery", &()).unwrap().reply { Reply::Bool(v) => v, _ => false };
        let smb_on = match b.call("GetFileSharing", &()).unwrap().reply { Reply::Bool(v) => v, _ => false };
        assert!(disc_on && !smb_on);
        assert!(run.table().contains("udp dport 3702 accept"));
        assert!(!run.table().contains("tcp dport 445 accept"));

        // Now turn on File Sharing and roam to a new subnet on the same home UUID -> LAN CIDRs must recompute.
        b.call("SetFileSharing", &(true,)).unwrap();
        assert!(run.table().contains("ip saddr 192.168.10.0/24 tcp dport 445 accept"));
        *run.ip_json.lock().unwrap() = r#"[{"ifname":"wlan0","addr_info":[{"local":"10.42.0.9","prefixlen":24}]}]"#.into();
        b.call("ReconcileInterface", &("wlan0", "uuid-home-1")).unwrap();
        let rules_after = run.table();
        assert!(
            rules_after.contains("ip saddr 10.42.0.0/24 tcp dport 445 accept")
                && !rules_after.contains("192.168.10.0/24"),
            "{rules_after}"
        );

        // Roaming to an unknown public café Wi-Fi UUID defaults to public and strips all private rules.
        b.call("ReconcileInterface", &("wlan0", "uuid-cafe-99")).unwrap();
        assert_eq!(b.json("GetState", &())["categories"]["wlan0"], "public");
        assert!(!run.table().contains("tcp dport 445 accept"));
        assert!(!run.table().contains("udp dport 3702 accept"));

        // Returning to home UUID restores private category and rules; SetAllPublic revokes everything.
        b.call("ReconcileInterface", &("wlan0", "uuid-home-1")).unwrap();
        assert_eq!(b.json("GetState", &())["categories"]["wlan0"], "private");
        assert!(run.table().contains("ip saddr 10.42.0.0/24 tcp dport 445 accept"));
        b.call("SetAllPublic", &()).unwrap();
        assert_eq!(b.json("GetState", &())["categories"]["wlan0"], "public");
        assert!(!run.table().contains("tcp dport 445 accept"));
    }

    #[test]
    fn polkit_promotes_policy_weakening_firewall_ops_to_switch() {
        let (_r, b, _run) = setup(
            "fx2-polkit",
            true,
            r#"[{"ifname":"lan0","addr_info":[{"local":"10.1.2.3","prefixlen":24}]}]"#,
        );
        // 1. SetNetworkCategory private -> SWITCH, public -> CHANGE
        b.call("SetNetworkCategory", &("lan0", "private")).unwrap();
        b.call("SetNetworkCategory", &("lan0", "public")).unwrap();
        // 2. Broad AddRule (in+allow, no port) -> SWITCH; narrow port 80 on private -> CHANGE; narrow port 80 on public -> SWITCH
        let broad = Fields::from([("name", "Wide Open".into()), ("direction", "in".into()), ("action", "allow".into())]);
        b.call("AddRule", &(broad,)).unwrap();
        let narrow_priv = Fields::from([
            ("name", "HTTP Priv".into()),
            ("direction", "in".into()),
            ("action", "allow".into()),
            ("protocol", "tcp".into()),
            ("local_ports", "80".into()),
            ("profiles", vec!["private"].into()),
        ]);
        b.call("AddRule", &(narrow_priv,)).unwrap();
        let narrow_pub = Fields::from([
            ("name", "HTTP Pub".into()),
            ("direction", "in".into()),
            ("action", "allow".into()),
            ("protocol", "tcp".into()),
            ("local_ports", "80".into()),
            ("profiles", vec!["public"].into()),
        ]);
        b.call("AddRule", &(narrow_pub,)).unwrap();
        // 3. Wide `limit` rule on private -> SWITCH; disabled wide allow -> CHANGE, then enabling it -> SWITCH!
        let wide_limit = Fields::from([
            ("name", "Wide Limit".into()),
            ("direction", "in".into()),
            ("action", "limit".into()),
            ("protocol", "tcp".into()),
            ("local_ports", "1:65535".into()),
            ("profiles", vec!["private"].into()),
        ]);
        b.call("AddRule", &(wide_limit,)).unwrap();
        let disabled_wide = Fields::from([
            ("name", "Dormant Wide".into()),
            ("direction", "in".into()),
            ("action", "allow".into()),
            ("enabled", false.into()),
        ]);
        let dormant_id = b.text("AddRule", &(disabled_wide,));
        b.call("SetRulesEnabled", &(vec![dormant_id.as_str()], true)).unwrap();
        // 4. Adding a deny rule -> CHANGE; modifying/disabling/deleting that deny rule -> SWITCH!
        let deny_rule = Fields::from([
            ("name", "Block Bad".into()),
            ("direction", "in".into()),
            ("action", "deny".into()),
            ("protocol", "tcp".into()),
            ("local_ports", "23".into()),
            ("profiles", vec!["private"].into()),
        ]);
        let deny_id = b.text("AddRule", &(deny_rule.clone(),));
        let mut deny_upd = deny_rule;
        deny_upd.insert("local_ports", "24".into());
        b.call("UpdateRule", &(deny_id.as_str(), deny_upd)).unwrap();
        b.call("SetRulesEnabled", &(vec![deny_id.as_str()], false)).unwrap();
        b.call("DeleteRule", &(deny_id.as_str(),)).unwrap();
        // 5. SetLogging off -> SWITCH; low -> CHANGE
        b.call("SetLogging", &("off",)).unwrap();
        b.call("SetLogging", &("low",)).unwrap();
        // 6. Wide UpdateAppProfile (1:65535/tcp) -> SWITCH; narrow (8080/tcp) -> CHANGE
        b.call("UpdateAppProfile", &("Web", "1:65535/tcp")).unwrap();
        b.call("UpdateAppProfile", &("Web", "8080/tcp")).unwrap();
        // 7. ReconcileInterface -> SWITCH (non-root cannot promote public->private in cached CHANGE window)
        b.call("ReconcileInterface", &("lan0", "uuid-1")).unwrap();

        let asked: Vec<String> = b.auth.asked.lock().unwrap().iter().map(|(a, _)| a.clone()).collect();
        assert_eq!(
            asked,
            vec![
                SWITCH, CHANGE,
                SWITCH, CHANGE, SWITCH,
                SWITCH, CHANGE, SWITCH,
                CHANGE, SWITCH, SWITCH, SWITCH,
                SWITCH, CHANGE,
                SWITCH, CHANGE,
                SWITCH,
            ]
        );
    }
}
