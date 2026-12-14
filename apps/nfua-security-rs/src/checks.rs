//! All 10 read-only security & system checks mirroring `nfua_security/checks.py` and `owned.py`.
//!
//! Every check runs exclusively through `Probe` (read-only commands and `$NFUA_SYSROOT` files),
//! never panics, and returns a JSON-serializable `Tile` matching the exact schema of `--list --json`.

use crate::probes::Probe;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::Instant;

pub const GOOD: &str = "good";
pub const WARN: &str = "warn";
pub const BAD: &str = "bad";
pub const OFF: &str = "off";
pub const UNKNOWN: &str = "unknown";

pub const ORDER: &[&str] = &[
    "firewall",
    "updates",
    "restore",
    "backup",
    "encryption",
    "secureboot",
    "account",
    "firmware",
    "antivirus",
    "mitigations",
];

pub const DAY: f64 = 86_400.0;
pub const EFI_GLOBAL: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";
pub const EFI_SHIM: &str = "605dab50-e046-4300-abb6-3dd810dd8b23";
pub const SIGNATURES_OLD_DAYS: f64 = 7.0;
pub const FIRMWARE_LIST_OLD_DAYS: f64 = 30.0;
pub const BACKUP_OLD_DAYS: f64 = 14.0;
pub const RESTORE_OLD_DAYS: f64 = 30.0;

pub fn title_of(area: &str) -> &'static str {
    match area {
        "firewall" => "Firewall",
        "updates" => "Updates",
        "restore" => "Restore points",
        "backup" => "Backup",
        "encryption" => "Disk encryption",
        "secureboot" => "Secure Boot",
        "account" => "Account",
        "firmware" => "Firmware",
        "antivirus" => "Virus scanner",
        "mitigations" => "CPU Mitigations",
        _ => "Unknown",
    }
}

pub fn is_valid_area(area: &str) -> bool {
    ORDER.contains(&area)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub label: String,
    pub app: String,
    pub args: Vec<String>,
}

impl Action {
    pub fn new(label: &str, app: &str, args: &[&str]) -> Self {
        Self {
            label: label.to_string(),
            app: app.to_string(),
            args: args.iter().map(|s| (*s).to_string()).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tile {
    pub id: String,
    pub title: String,
    pub state: String,
    pub tier: String,
    pub status: String,
    pub details: Vec<[String; 2]>,
    pub note: String,
    pub fix: Option<Action>,
    pub more: Vec<Action>,
    pub source: String,
    pub took: f64,
    pub dismissed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub bad: Vec<String>,
    pub warn: Vec<String>,
    pub unknown: Vec<String>,
    pub optional: Vec<String>,
    pub dismissed: Vec<String>,
    pub state: String,
    pub title: String,
    pub text: String,
}

fn default_tier(state: &str) -> &'static str {
    match state {
        GOOD => "protected",
        WARN => "recommended",
        BAD => "action",
        OFF => "optional",
        _ => "unknown",
    }
}

#[allow(clippy::too_many_arguments)]
fn make_tile(
    area: &str,
    state: &str,
    status: impl Into<String>,
    details: Vec<(String, String)>,
    fix: Option<Action>,
    more: Vec<Action>,
    note: impl Into<String>,
    source: impl Into<String>,
    tier: Option<&str>,
) -> Tile {
    Tile {
        id: area.to_string(),
        title: title_of(area).to_string(),
        state: state.to_string(),
        tier: tier.unwrap_or_else(|| default_tier(state)).to_string(),
        status: status.into(),
        details: details.into_iter().map(|(a, b)| [a, b]).collect(),
        note: note.into(),
        fix,
        more,
        source: source.into(),
        took: 0.0,
        dismissed: false,
    }
}

pub fn fmt_num(n: i64) -> String {
    let neg = n < 0;
    let s = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3 + 1);
    if neg {
        out.push('-');
    }
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        let rem = bytes.len() - i;
        if i > 0 && rem.is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

pub fn plural(n: usize, one: &str, many: Option<&str>) -> String {
    let num = fmt_num(n as i64);
    if n == 1 {
        format!("{num} {one}")
    } else if let Some(m) = many {
        format!("{num} {m}")
    } else {
        format!("{num} {one}s")
    }
}

pub fn days_ago(t: f64, now: f64) -> f64 {
    (now - t) / DAY
}

pub fn ago_text(t: f64, now: f64) -> String {
    let d = days_ago(t, now) as i64;
    if d <= 0 {
        "today".to_string()
    } else if d == 1 {
        "yesterday".to_string()
    } else {
        format!("{} days ago", fmt_num(d))
    }
}

pub fn fmt_time_hm(epoch: f64) -> String {
    let ts = epoch as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&ts, &mut tm);
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

pub fn fmt_datetime(epoch: f64) -> String {
    if epoch <= 0.0 {
        return "never".to_string();
    }
    let ts = epoch as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&ts, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

fn when_text(t: Option<f64>) -> String {
    match t {
        Some(v) if v > 0.0 => fmt_datetime(v),
        _ => "never".to_string(),
    }
}

fn not_read(area: &str, app_label: &str, why: &str, fix: Option<Action>) -> Tile {
    if why == "not installed" {
        make_tile(
            area,
            WARN,
            format!("Not checked: {app_label} is not installed"),
            vec![("App".into(), app_label.into())],
            fix,
            vec![],
            "",
            format!("{app_label} --list --json"),
            None,
        )
    } else {
        make_tile(
            area,
            UNKNOWN,
            "Could not read the state",
            vec![("Why".into(), why.to_string())],
            fix,
            vec![],
            "",
            app_label,
            None,
        )
    }
}

fn json_f64(v: &Value) -> Option<f64> {
    if let Some(f) = v.as_f64() {
        Some(f)
    } else if let Some(i) = v.as_i64() {
        Some(i as f64)
    } else {
        v.as_u64().map(|u| u as f64)
    }
}

// ============================================================================
// 1. Firewall
// ============================================================================

pub fn check_firewall(p: &Probe) -> Tile {
    let fix_on = Action::new("NFUA Firewall", "nfua-firewall", &["--page", "onoff"]);
    let (data, why) = p.app_json("nfua-firewall", &["--list", "--json"], None);
    let Some(d) = data else {
        return not_read(
            "firewall",
            "NFUA Firewall",
            &why,
            Some(Action::new("NFUA Firewall", "nfua-firewall", &[])),
        );
    };
    let status = d
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let enabled = d.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let read_error = d
        .get("read_error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let mut rows: Vec<(String, String)> = Vec::new();
    rows.push((
        "Firewall".into(),
        match status.as_str() {
            "active" => "On".into(),
            "inactive" => "Off".into(),
            "" => "Cannot tell".into(),
            other => other.to_string(),
        },
    ));
    rows.push((
        "Starts with the PC".into(),
        if enabled { "Yes" } else { "No" }.into(),
    ));
    let mut has_public_up = false;
    if let Some(nets) = d.get("networks").and_then(Value::as_array) {
        for n in nets {
            let cat = n.get("category").and_then(Value::as_str).unwrap_or("");
            let st = n.get("state").and_then(Value::as_str).unwrap_or("up");
            if cat == "public" && st.eq_ignore_ascii_case("up") {
                has_public_up = true;
            }
            let name = n
                .get("name")
                .or_else(|| n.get("device"))
                .or_else(|| n.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Network");
            let cat_str = match cat {
                "private" => "Private network",
                "public" => "Public network",
                "" => "?",
                other => other,
            };
            rows.push((name.to_string(), cat_str.to_string()));
        }
    }
    let inc = d
        .get("defaults")
        .and_then(|v| v.get("incoming"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if !inc.is_empty() {
        let inc_txt = match inc.as_str() {
            "deny" | "drop" => "Blocked unless allowed",
            "reject" => "Refused unless allowed",
            "allow" | "accept" => "Allowed",
            other => other,
        };
        rows.push(("Incoming connections".into(), inc_txt.to_string()));
    }
    let mut block_all_public = false;
    if let Some(bl) = d.get("block_all").and_then(Value::as_object) {
        block_all_public = bl.get("public").and_then(Value::as_bool).unwrap_or(false);
        for k in ["private", "public"] {
            if bl.get(k).and_then(Value::as_bool).unwrap_or(false) {
                rows.push((format!("Block everything ({k})"), "On".into()));
            }
        }
    }
    let app_guard_error: Option<String> = d
        .get("app_guard")
        .or_else(|| d.get("appguard"))
        .and_then(Value::as_object)
        .and_then(|ag| {
            let err = ag
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(e) = err {
                return Some(e.to_string());
            }
            let ag_enabled = ag.get("enabled").and_then(Value::as_bool).unwrap_or(false);
            let ag_loaded = ag.get("loaded").and_then(Value::as_bool).unwrap_or(true);
            let ag_apps = ag.get("apps").and_then(Value::as_u64).unwrap_or(0);
            let deny_mode = ag
                .get("mode")
                .and_then(Value::as_str)
                .is_some_and(|m| m.eq_ignore_ascii_case("deny"));
            if ag_enabled && !ag_loaded && (ag_apps > 0 || deny_mode) {
                Some("App Guard rules are not loaded in the kernel".to_string())
            } else {
                None
            }
        });
    if let Some(ref ag_err) = app_guard_error {
        rows.push(("App Guard".into(), format!("Not enforcing ({ag_err})")));
    }

    let ks_degraded = d.get("kill_switch").and_then(Value::as_object).is_some_and(|ks| {
        let degraded_flag = ks.get("degraded").and_then(Value::as_bool).unwrap_or(false);
        let configured = ks.get("configured").and_then(Value::as_bool).unwrap_or(false);
        let active = ks.get("active").and_then(Value::as_bool).unwrap_or(false);
        degraded_flag || (configured && !active) || (active && status != "active")
    });
    if ks_degraded {
        rows.push(("VPN Kill Switch".into(), "Configured, not enforcing".into()));
    }

    // Check active smbd/sshd exposure on Public interfaces.
    let mut public_exposed: Vec<&'static str> = Vec::new();
    if has_public_up {
        let smbd_on = p.systemd_active("smbd.service", false) == "active";
        let sshd_on = p.systemd_active("ssh.service", false) == "active"
            || p.systemd_active("sshd.service", false) == "active";
        let open_by_default = status != "active" || matches!(inc.as_str(), "allow" | "accept");
        let inbound_allows_public = |port_needle: &str, name_needles: &[&str]| -> bool {
            if block_all_public {
                return false;
            }
            d.get("inbound")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|r| {
                    let en = r.get("enabled").and_then(Value::as_str).unwrap_or("");
                    let act = r.get("action").and_then(Value::as_str).unwrap_or("");
                    let st = r.get("status").and_then(Value::as_str).unwrap_or("");
                    let prof = r.get("profile").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                    let lp = r.get("local_port").and_then(Value::as_str).unwrap_or("");
                    let nm = r.get("name").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                    en.eq_ignore_ascii_case("yes")
                        && act.eq_ignore_ascii_case("allow")
                        && matches!(st, "active" | "")
                        && (prof.contains("public") || prof.contains("any") || prof.contains("all"))
                        && (lp.split(',').any(|tok| tok.trim() == port_needle)
                            || name_needles.iter().any(|k| nm.contains(k)))
                })
        };
        if smbd_on && (open_by_default || inbound_allows_public("445", &["file and printer sharing", "samba", "smb"])) {
            public_exposed.push("File Sharing (smbd)");
        }
        if sshd_on && (open_by_default || inbound_allows_public("22", &["ssh", "openssh"])) {
            public_exposed.push("SSH (sshd)");
        }
        if !public_exposed.is_empty() {
            rows.push(("Public exposure".into(), public_exposed.join(", ")));
        }
    }

    let src = "nfua-firewall --list --json";
    let more = vec![Action::new(
        "Allow an app through the firewall",
        "nfua-firewall",
        &["--page", "apps"],
    )];

    // Check read_error / unreachable Firewall1 BEFORE ever trusting status == "active".
    if let Some(err) = read_error {
        let reason = d
            .get("note")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(err);
        rows.push(("Why".into(), reason.to_string()));
        return make_tile(
            "firewall",
            UNKNOWN,
            "Could not read whether the firewall is on",
            rows,
            Some(Action::new("NFUA Firewall", "nfua-firewall", &[])),
            vec![],
            "",
            src,
            None,
        );
    }

    if status == "active" {
        if matches!(inc.as_str(), "allow" | "accept") {
            return make_tile(
                "firewall",
                WARN,
                "On, but incoming connections are allowed",
                rows,
                Some(fix_on),
                more,
                "Programs from other computers can connect to this PC unless a rule blocks them.",
                src,
                None,
            );
        }
        if ks_degraded {
            return make_tile(
                "firewall",
                WARN,
                "VPN Kill Switch is not enforcing",
                rows,
                Some(Action::new("NFUA Firewall", "nfua-firewall", &[])),
                more,
                "VPN Kill Switch is configured, but its blocking rule is not active in the firewall.",
                src,
                None,
            );
        }
        if let Some(ref ag_err) = app_guard_error {
            return make_tile(
                "firewall",
                WARN,
                "App Guard is not enforcing",
                rows,
                Some(Action::new("NFUA Firewall", "nfua-firewall", &["--page", "apps"])),
                more,
                format!("App Guard reported a problem: {ag_err}"),
                src,
                None,
            );
        }
        if !public_exposed.is_empty() {
            return make_tile(
                "firewall",
                WARN,
                format!("{} exposed on Public network", public_exposed.join(" & ")),
                rows,
                Some(Action::new("NFUA Firewall", "nfua-firewall", &["--page", "apps"])),
                more,
                "Network services are allowed inbound while connected to a Public network.",
                src,
                None,
            );
        }
        if !enabled {
            return make_tile(
                "firewall",
                WARN,
                "On now, but off after a restart",
                rows,
                Some(fix_on),
                more,
                "",
                src,
                None,
            );
        }
        return make_tile(
            "firewall",
            GOOD,
            "On",
            rows,
            Some(Action::new("NFUA Firewall", "nfua-firewall", &[])),
            more,
            "Connections from other computers are checked against the firewall rules.",
            src,
            None,
        );
    }
    if status == "inactive" {
        return make_tile(
            "firewall",
            WARN,
            "Off \u{2014} recommended to turn on",
            rows,
            Some(Action::new(
                "Turn on Firewall",
                "nfua-firewall",
                &["--page", "onoff"],
            )),
            more,
            "Turning on the firewall helps block unexpected incoming connections from the network.",
            src,
            Some("recommended"),
        );
    }
    let reason = d
        .get("note")
        .or_else(|| d.get("read_error"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(if status.is_empty() { "no status" } else { &status });
    rows.push(("Why".into(), reason.to_string()));
    make_tile(
        "firewall",
        UNKNOWN,
        "Could not read whether the firewall is on",
        rows,
        Some(Action::new("NFUA Firewall", "nfua-firewall", &[])),
        vec![],
        "",
        src,
        None,
    )
}

// ============================================================================
// 2. Updates
// ============================================================================

pub fn check_updates(p: &Probe) -> Tile {
    let fix = Action::new("App Installer", "nfua-install", &["--page", "updates"]);
    let (data, why) = p.app_json("nfua-install", &["--updates", "list", "--json"], Some(60.0));
    let Some(d) = data else {
        return not_read("updates", "App Installer", &why, Some(fix));
    };
    let updates_arr = d.get("updates").and_then(Value::as_array);
    let counts = d.get("counts").and_then(Value::as_object);
    let total = counts
        .and_then(|c| c.get("total"))
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or_else(|| updates_arr.map(Vec::len).unwrap_or(0));
    let sec = counts
        .and_then(|c| c.get("security"))
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or_else(|| {
            updates_arr
                .map(|arr| {
                    arr.iter()
                        .filter(|u| u.get("security").and_then(Value::as_bool).unwrap_or(false))
                        .count()
                })
                .unwrap_or(0)
        });
    let last = d.get("last_checked").and_then(json_f64).filter(|&v| v > 0.0);
    let auto_on = d
        .get("auto")
        .and_then(|a| a.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut rows = vec![
        ("Security updates waiting".into(), fmt_num(sec as i64)),
        ("All updates waiting".into(), fmt_num(total as i64)),
        (
            "Last checked".into(),
            match last {
                Some(t) => format!("{} ({})", when_text(Some(t)), ago_text(t, p.now)),
                None => "Never".into(),
            },
        ),
        (
            "Automatic updates".into(),
            if auto_on { "On" } else { "Off" }.into(),
        ),
    ];
    let mut err_msg: Option<String> = None;
    if let Some(errs) = d.get("errors").and_then(Value::as_array) {
        if let Some(first) = errs.first() {
            let txt = if let Some(obj) = first.as_object() {
                obj.get("text")
                    .or_else(|| obj.get("why"))
                    .and_then(Value::as_str)
                    .map(String::from)
                    .unwrap_or_else(|| first.to_string())
            } else if let Some(s) = first.as_str() {
                s.to_string()
            } else {
                first.to_string()
            };
            let short: String = txt.chars().take(200).collect();
            rows.push(("Problem".into(), short.clone()));
            err_msg = Some(short);
        }
    }
    let src = "nfua-install --updates list --json";
    if sec > 0 {
        return make_tile(
            "updates",
            WARN,
            format!("{} waiting", plural(sec, "security update", None)),
            rows,
            Some(fix),
            vec![],
            "Security updates close holes that are already known; install them soon.",
            src,
            None,
        );
    }
    if err_msg.is_some() {
        return make_tile(
            "updates",
            WARN,
            "Could not check all update sources",
            rows,
            Some(fix),
            vec![],
            err_msg.unwrap_or_default(),
            src,
            None,
        );
    }
    if last.map(|t| days_ago(t, p.now) > 7.0).unwrap_or(true) {
        let msg = match last {
            None => "Not checked for updates yet".to_string(),
            Some(t) => format!(
                "Not checked for updates for {} days",
                fmt_num(days_ago(t, p.now) as i64)
            ),
        };
        return make_tile("updates", WARN, msg, rows, Some(fix), vec![], "", src, None);
    }
    if total > 0 {
        return make_tile(
            "updates",
            GOOD,
            format!(
                "No security updates waiting ({})",
                plural(total, "other update", None)
            ),
            rows,
            Some(fix),
            vec![],
            "",
            src,
            None,
        );
    }
    make_tile(
        "updates",
        GOOD,
        "Up to date",
        rows,
        Some(fix),
        vec![],
        "",
        src,
        None,
    )
}

// ============================================================================
// 3. Restore points
// ============================================================================

fn parse_ymdhms_id(id: &str) -> Option<f64> {
    let bytes = id.as_bytes();
    if bytes.len() < 15
        || bytes[8] != b'-'
        || !bytes[..8].iter().all(u8::is_ascii_digit)
        || !bytes[9..15].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let year: i32 = id[0..4].parse().ok()?;
    let mon: i32 = id[4..6].parse().ok()?;
    let day: i32 = id[6..8].parse().ok()?;
    let hour: i32 = id[9..11].parse().ok()?;
    let min: i32 = id[11..13].parse().ok()?;
    let sec: i32 = id[13..15].parse().ok()?;
    if !(1..=12).contains(&mon)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = mon - 1;
    tm.tm_mday = day;
    tm.tm_hour = hour;
    tm.tm_min = min;
    tm.tm_sec = sec;
    tm.tm_isdst = -1;
    let t = unsafe { libc::mktime(&mut tm) };
    if t == -1 { None } else { Some(t as f64) }
}

fn point_time(pt: &Value) -> Option<f64> {
    for k in ["time", "created", "date", "when"] {
        if let Some(v) = pt.get(k).and_then(json_f64) {
            if v > 0.0 {
                return Some(v);
            }
        }
    }
    pt.get("id").and_then(Value::as_str).and_then(parse_ymdhms_id)
}

fn restore_protection(d: &Value) -> Option<bool> {
    for k in ["protection", "enabled", "on"] {
        if let Some(b) = d.get(k).and_then(Value::as_bool) {
            return Some(b);
        }
    }
    for sub in ["settings", "config", "protection"] {
        if let Some(obj) = d.get(sub).and_then(Value::as_object) {
            for k in ["protection", "enabled", "on"] {
                if let Some(b) = obj.get(k).and_then(Value::as_bool) {
                    return Some(b);
                }
            }
        }
    }
    None
}

pub fn check_restore(p: &Probe) -> Tile {
    let fix = Action::new("System Protection", "nfua-sysprop", &["--tab", "protection"]);
    let (data, why) = p.app_json("nfua-restore", &["--list", "--json"], Some(30.0));
    let Some(d) = data else {
        if why == "not installed" {
            return make_tile(
                "restore",
                OFF,
                "Not set up: restore points are not installed yet",
                vec![("App".into(), "Restore points".into())],
                None,
                vec![],
                "Restore points keep a copy of the system part (never your files) so a bad update or driver can be undone.",
                "nfua-restore --list --json",
                None,
            );
        }
        return not_read("restore", "Restore points", &why, Some(fix));
    };
    let points: Vec<&Value> = d
        .get("points")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|x| x.is_object()).collect())
        .unwrap_or_default();
    let newest = points
        .iter()
        .filter_map(|x| point_time(x))
        .reduce(f64::max);
    let on = restore_protection(&d);
    let rows = vec![
        (
            "System protection".into(),
            match on {
                Some(true) => "On",
                Some(false) => "Off",
                None => "Cannot tell",
            }
            .into(),
        ),
        ("Restore points".into(), fmt_num(points.len() as i64)),
        (
            "Newest point".into(),
            match newest {
                Some(t) => format!("{} ({})", when_text(Some(t)), ago_text(t, p.now)),
                None => "None".into(),
            },
        ),
    ];
    let src = "nfua-restore --list --json";
    if on == Some(false) {
        return make_tile(
            "restore",
            WARN,
            "System protection is off",
            rows,
            Some(fix),
            vec![],
            "No restore points are made before updates or driver changes.",
            src,
            None,
        );
    }
    let Some(t) = newest else {
        return make_tile(
            "restore",
            WARN,
            "No restore point yet",
            rows,
            Some(fix),
            vec![],
            "",
            src,
            None,
        );
    };
    if days_ago(t, p.now) > RESTORE_OLD_DAYS {
        return make_tile(
            "restore",
            WARN,
            format!(
                "Newest restore point is {} days old",
                fmt_num(days_ago(t, p.now) as i64)
            ),
            rows,
            Some(fix),
            vec![],
            "",
            src,
            None,
        );
    }
    make_tile(
        "restore",
        GOOD,
        format!("Newest point {}", ago_text(t, p.now)),
        rows,
        Some(fix),
        vec![],
        "",
        src,
        None,
    )
}

// ============================================================================
// 4. Backup
// ============================================================================

pub fn check_backup(p: &Probe) -> Tile {
    let fix = Action::new("Backup and Restore", "nfua-backup", &[]);
    let (data, why) = p.app_json("nfua-backup", &["--list", "--json"], Some(30.0));
    let Some(d) = data else {
        return not_read("backup", "Backup and Restore", &why, Some(fix));
    };
    let target = d
        .get("settings")
        .and_then(|s| s.get("target"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let last = d.get("last").and_then(Value::as_object);
    let last_ok = d.get("last_ok").and_then(Value::as_object);
    let sched = d.get("schedule").and_then(Value::as_object);
    let ok_t = last_ok
        .and_then(|m| m.get("finished").or_else(|| m.get("started")))
        .and_then(json_f64)
        .filter(|&v| v > 0.0);
    let sched_txt = sched
        .and_then(|m| m.get("text"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            match sched.and_then(|m| m.get("setting")).and_then(Value::as_str) {
                Some("off") | None | Some("") => "Off".to_string(),
                Some(other) => other.to_string(),
            }
        });
    let mut rows = vec![
        (
            "Backup drive".into(),
            if target.is_empty() {
                "Not chosen".into()
            } else {
                target.clone()
            },
        ),
        (
            "Last good backup".into(),
            match ok_t {
                Some(t) => format!("{} ({})", when_text(Some(t)), ago_text(t, p.now)),
                None => "Never".into(),
            },
        ),
        ("Schedule".into(), sched_txt),
    ];
    if !target.is_empty() {
        if let Some(miss) = d
            .get("target_missing")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            rows.push(("Drive now".into(), miss.to_string()));
        }
    }
    let src = "nfua-backup --list --json";
    if target.is_empty() {
        return make_tile(
            "backup",
            WARN,
            "No backup set up",
            rows,
            Some(Action::new("Set up a backup", "nfua-backup", &[])),
            vec![],
            "A copy of your files on another drive keeps them when this drive fails or a file is lost.",
            src,
            None,
        );
    }
    if let Some(l) = last {
        if l.get("done").and_then(Value::as_bool) == Some(false) {
            if let Some(why_t) = l.get("why").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                rows.push(("Why".into(), why_t.chars().take(200).collect()));
            }
            return make_tile(
                "backup",
                WARN,
                "The last backup did not finish",
                rows,
                Some(fix),
                vec![],
                "",
                src,
                None,
            );
        }
    }
    let Some(t) = ok_t else {
        return make_tile(
            "backup",
            WARN,
            "No backup made yet",
            rows,
            Some(fix),
            vec![],
            "",
            src,
            None,
        );
    };
    if days_ago(t, p.now) > BACKUP_OLD_DAYS {
        return make_tile(
            "backup",
            WARN,
            format!(
                "Last backup was {} days ago",
                fmt_num(days_ago(t, p.now) as i64)
            ),
            rows,
            Some(fix),
            vec![],
            "",
            src,
            None,
        );
    }
    make_tile(
        "backup",
        GOOD,
        format!("Last backup {}", ago_text(t, p.now)),
        rows,
        Some(fix),
        vec![],
        "",
        src,
        None,
    )
}

// ============================================================================
// 5. Disk encryption
// ============================================================================

fn unescape_octal(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let d1 = bytes[i + 1];
            let d2 = bytes[i + 2];
            let d3 = bytes[i + 3];
            if (b'0'..=b'7').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
                && (b'0'..=b'7').contains(&d3)
            {
                let v = ((d1 - b'0') as u32) * 64 + ((d2 - b'0') as u32) * 8 + ((d3 - b'0') as u32);
                if let Some(ch) = char::from_u32(v) {
                    out.push(ch);
                    i += 4;
                    continue;
                }
            }
        }
        // Preserve UTF-8 character
        if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            i += 1;
        }
    }
    out
}

fn read_mounts(p: &Probe) -> HashMap<String, (String, String)> {
    let mut out = HashMap::new();
    let txt = p.read("/proc/self/mounts").unwrap_or_default();
    for line in txt.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(src), Some(mp), Some(fs)) = (parts.next(), parts.next(), parts.next()) {
            out.insert(unescape_octal(mp), (unescape_octal(src), fs.to_string()));
        }
    }
    out
}

fn mount_of<'a>(path: &str, mounts: &'a HashMap<String, (String, String)>) -> &'a str {
    let mut best = "/";
    for mp in mounts.keys() {
        let trimmed = mp.trim_end_matches('/');
        let matches = path == mp
            || (trimmed.is_empty() && path.starts_with('/'))
            || (!trimmed.is_empty()
                && path.starts_with(trimmed)
                && path.as_bytes().get(trimmed.len()) == Some(&b'/'));
        if matches && mp.len() > best.len() {
            best = mp.as_str();
        }
    }
    best
}

fn walk_lsblk(nodes: &[Value], found: &mut Vec<(String, String)>) {
    for n in nodes {
        let ty = n.get("type").and_then(Value::as_str).unwrap_or("");
        let fs = n.get("fstype").and_then(Value::as_str).unwrap_or("");
        found.push((ty.to_string(), fs.to_string()));
        if let Some(children) = n.get("children").and_then(Value::as_array) {
            walk_lsblk(children, found);
        }
    }
}

fn crypt_chain(p: &Probe, dev: &str) -> Option<bool> {
    if !dev.starts_with("/dev/") {
        return None;
    }
    let argv: Vec<String> = ["lsblk", "-J", "-s", "-o", "NAME,TYPE,FSTYPE", dev]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let r = p.run(&argv, Some(10.0));
    if !r.ok() {
        return None;
    }
    let d = r.json()?;
    let devs = d.get("blockdevices")?.as_array()?;
    if devs.is_empty() {
        return None;
    }
    let mut found = Vec::new();
    walk_lsblk(devs, &mut found);
    Some(
        found
            .iter()
            .any(|(t, fs)| t == "crypt" || fs == "crypto_LUKS"),
    )
}

pub fn check_encryption(p: &Probe) -> Tile {
    let mounts = read_mounts(p);
    if !mounts.contains_key("/") {
        return make_tile(
            "encryption",
            UNKNOWN,
            "Could not read which drive holds the system",
            vec![],
            None,
            vec![],
            "",
            "/proc/self/mounts",
            None,
        );
    }
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();

    let mut places = vec![("/", "System drive")];
    if mounts.contains_key("/home") {
        places.push(("/home", "Home folders"));
    }
    for (mp, name) in places {
        if let Some((src, _fs)) = mounts.get(mp) {
            let enc = crypt_chain(p, src);
            let txt = match enc {
                Some(true) => "Encrypted",
                Some(false) => "Not encrypted",
                None => "Cannot tell",
            };
            rows.push((name.into(), txt.into()));
            match enc {
                Some(false) => plain.push(name.into()),
                None => unknown.push(name.into()),
                Some(true) => {}
            }
        }
    }

    let swaps = p.read("/proc/swaps").unwrap_or_default();
    for line in swaps.lines().skip(1) {
        let mut parts = line.split_whitespace();
        let (Some(raw_name), Some(kind)) = (parts.next(), parts.next()) else {
            continue;
        };
        let name = raw_name.replace("\\040", " ");
        let base = Path::new(&name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if base.starts_with("zram") {
            rows.push(("Swap in memory (zram)".into(), "Never written to a drive".into()));
            continue;
        }
        let dev = if kind == "file" {
            let mp = mount_of(&name, &mounts);
            mounts.get(mp).map(|(s, _)| s.as_str()).unwrap_or("")
        } else {
            name.as_str()
        };
        let enc = crypt_chain(p, dev);
        let label = if kind == "file" {
            "Swap file"
        } else {
            "Swap partition"
        };
        let txt = match enc {
            Some(true) => "Encrypted",
            Some(false) => "Not encrypted",
            None => "Cannot tell",
        };
        rows.push((label.into(), txt.into()));
        match enc {
            Some(false) => plain.push("swap".into()),
            None => unknown.push("swap".into()),
            Some(true) => {}
        }
    }

    let more = vec![Action::new("Disk Management", "nfua-diskmgmt", &[])];
    if plain.is_empty() && unknown.is_empty() {
        return make_tile(
            "encryption",
            GOOD,
            "The system drive is encrypted",
            rows,
            None,
            more,
            "Without the password nobody can read the files, even with the drive taken out.",
            "lsblk, /proc/self/mounts, /proc/swaps",
            None,
        );
    }
    if plain.iter().any(|x| x == "System drive") {
        return make_tile(
            "encryption",
            OFF,
            "Not encrypted (optional)",
            rows,
            None,
            more,
            "On a personal desktop, disk encryption is optional. Full-disk encryption is chosen when NFUA OS is installed; an installed system is not encrypted in place.",
            "lsblk, /proc/self/mounts, /proc/swaps",
            Some("optional"),
        );
    }
    if plain.iter().any(|x| x == "swap") {
        let lower_list = plain.join(", ").to_lowercase();
        return make_tile(
            "encryption",
            WARN,
            format!("System drive is encrypted, but {lower_list} is not"),
            rows,
            None,
            more,
            "Memory pages swapped to an unencrypted swap device or file can be read without the disk password.",
            "lsblk, /proc/self/mounts, /proc/swaps",
            None,
        );
    }
    if !plain.is_empty() {
        let lower_list = plain.join(", ").to_lowercase();
        return make_tile(
            "encryption",
            OFF,
            format!("Part of the system is not encrypted ({lower_list})"),
            rows,
            None,
            more,
            "What is written there can be read without the password.",
            "lsblk, /proc/self/mounts, /proc/swaps",
            Some("optional"),
        );
    }
    make_tile(
        "encryption",
        UNKNOWN,
        "Could not tell whether the drive is encrypted",
        rows,
        None,
        more,
        "lsblk did not describe the drive.",
        "lsblk",
        None,
    )
}

// ============================================================================
// 6. Secure Boot
// ============================================================================

fn efi_byte_guid(p: &Probe, name: &str, guid: &str) -> Option<u8> {
    let path = format!("/sys/firmware/efi/efivars/{name}-{guid}");
    let bytes = p.read_bytes(&path)?;
    bytes.get(4).copied()
}

fn efi_byte(p: &Probe, name: &str) -> Option<u8> {
    efi_byte_guid(p, name, EFI_GLOBAL)
}

fn mok_sb_validation_disabled(p: &Probe) -> bool {
    if let Some(v) = efi_byte_guid(p, "MokSBStateRT", EFI_SHIM) {
        return v != 0;
    }
    for entry in p.entries("/sys/firmware/efi/efivars") {
        if entry.starts_with("MokSBStateRT-") {
            if let Some(bytes) = p.read_bytes(&format!("/sys/firmware/efi/efivars/{entry}")) {
                return bytes.get(4).copied().unwrap_or(0) != 0;
            }
        }
    }
    false
}

pub fn check_secureboot(p: &Probe) -> Tile {
    let mut rows: Vec<(String, String)> = Vec::new();
    let tpm_entries: Vec<String> = p
        .entries("/sys/class/tpm")
        .into_iter()
        .filter(|e| e.starts_with("tpm") && !e.starts_with("tpmrm"))
        .collect();
    let tpm_text = if let Some(first) = tpm_entries.first() {
        let major = p
            .read(&format!("/sys/class/tpm/{first}/tpm_version_major"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if major.is_empty() {
            "Found".to_string()
        } else if major == "2" {
            "Found (version 2.0)".to_string()
        } else {
            format!("Found (version {major})")
        }
    } else {
        "Not found".to_string()
    };

    let lock = p.read("/sys/kernel/security/lockdown").unwrap_or_default();
    let lock_mode = lock
        .split('[')
        .nth(1)
        .and_then(|s| s.split(']').next())
        .unwrap_or("");
    let lock_text = match lock_mode {
        "none" => "Off",
        "integrity" => "Integrity",
        "confidentiality" => "Confidentiality",
        _ => "Not available",
    };

    let more = vec![Action::new("System Information", "nfua-msinfo", &[])];
    let note = "Secure Boot is switched on in the PC's firmware settings (the setup screen shown while the PC starts). Drivers that are not signed for this PC, for example some graphics drivers, stop loading once it is on: check that first.";

    if !p.exists("/sys/firmware/efi") {
        rows.push(("Start mode".into(), "Legacy BIOS".into()));
        rows.push(("Security chip (TPM)".into(), tpm_text));
        rows.push(("Kernel lockdown".into(), lock_text.into()));
        return make_tile(
            "secureboot",
            OFF,
            "Legacy BIOS mode (optional)",
            rows,
            None,
            more,
            "Secure Boot needs UEFI start mode. On a personal desktop this is optional.",
            "/sys/firmware/efi",
            Some("optional"),
        );
    }

    let mut sb = efi_byte(p, "SecureBoot");
    let setup = efi_byte(p, "SetupMode");
    let mut mok_disabled = mok_sb_validation_disabled(p);
    let mut source = "/sys/firmware/efi/efivars";
    if sb.is_none() {
        let argv = vec!["mokutil".to_string(), "--sb-state".to_string()];
        let r = p.run(&argv, Some(10.0));
        let combined = format!("{}{}", r.out, r.err).to_lowercase();
        if combined.contains("validation is disabled") {
            sb = Some(1);
            mok_disabled = true;
        } else if combined.contains("disabled") {
            sb = Some(0);
        } else if combined.contains("enabled") {
            sb = Some(1);
        }
        source = "mokutil --sb-state";
    }

    let sb_txt = match (sb, mok_disabled) {
        (Some(v), true) if v != 0 => "Off (validation disabled in shim)",
        (Some(v), false) if v != 0 => "On",
        (Some(0), _) => "Off",
        _ => "Cannot tell",
    };
    let setup_txt = match setup {
        Some(1) => "Yes (no platform key)",
        Some(0) => "No",
        _ => "Cannot tell",
    };

    rows.push(("Start mode".into(), "UEFI".into()));
    rows.push(("Secure Boot".into(), sb_txt.into()));
    rows.push(("Setup mode".into(), setup_txt.into()));
    rows.push(("Security chip (TPM)".into(), tpm_text));
    rows.push(("Kernel lockdown".into(), lock_text.into()));

    if mok_disabled && matches!(sb, Some(v) if v != 0) {
        return make_tile(
            "secureboot",
            OFF,
            "Off (validation disabled in shim)",
            rows,
            None,
            more,
            note,
            source,
            Some("optional"),
        );
    }
    match sb {
        Some(v) if v != 0 && setup == Some(1) => make_tile(
            "secureboot",
            WARN,
            "Setup mode is active (no platform key)",
            rows,
            None,
            more,
            "Firmware reports Secure Boot enabled while in Setup Mode; enroll a platform key in UEFI settings to enforce signatures.",
            source,
            None,
        ),
        Some(v) if v != 0 => make_tile(
            "secureboot",
            GOOD,
            "On",
            rows,
            None,
            more,
            "Only signed start-up programs and drivers are loaded.",
            source,
            None,
        ),
        Some(0) => make_tile(
            "secureboot",
            OFF,
            "Off (optional)",
            rows,
            None,
            more,
            note,
            source,
            Some("optional"),
        ),
        _ => make_tile(
            "secureboot",
            UNKNOWN,
            "Could not read the Secure Boot setting",
            rows,
            None,
            more,
            "",
            source,
            None,
        ),
    }
}

// ============================================================================
// 7. Account
// ============================================================================

pub fn check_account(p: &Probe) -> Tile {
    let signin = Action::new("Sign-in options", "nfua-settings", &["--page", "signin"]);
    let accounts = Action::new("User Accounts", "nfua-accounts", &[]);
    let (data, why) = p.app_json("nfua-accounts", &["--list", "--json"], Some(20.0));
    let Some(d) = data else {
        return not_read("account", "User Accounts", &why, Some(signin));
    };
    let me = d.get("me").and_then(Value::as_str).unwrap_or("");
    let users: Vec<&Value> = d
        .get("users")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|u| u.is_object()).collect())
        .unwrap_or_default();
    let mine = users.iter().copied().find(|u| {
        u.get("name").and_then(Value::as_str) == Some(me)
            || u.get("is_current_user").and_then(Value::as_bool) == Some(true)
    });
    let auto_user = d
        .get("autologin")
        .and_then(|a| a.get("effective_user"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let nopw: Vec<String> = users
        .iter()
        .filter(|u| {
            matches!(u.get("password_mode").and_then(Value::as_i64), Some(1 | 2))
                && !u.get("locked").and_then(Value::as_bool).unwrap_or(false)
        })
        .filter_map(|u| u.get("name").and_then(Value::as_str).map(String::from))
        .collect();

    let my_name = mine
        .and_then(|u| u.get("name").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or(if me.is_empty() { "?" } else { me });
    let my_type = match mine.and_then(|u| u.get("type").and_then(Value::as_str)) {
        Some("administrator") => "Administrator",
        Some("standard") => "Standard",
        Some(other) if !other.is_empty() => other,
        _ => "?",
    };
    let my_pw_mode = mine.and_then(|u| u.get("password_mode").and_then(Value::as_i64));
    let my_pw = mine
        .and_then(|u| u.get("password").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or(match my_pw_mode {
            Some(0) => "Set",
            Some(1) => "Empty (set at next sign-in)",
            Some(2) => "No password",
            _ => "?",
        });

    let mut rows = vec![
        ("Signed in as".into(), my_name.to_string()),
        ("Account type".into(), my_type.to_string()),
        ("Password".into(), my_pw.to_string()),
        (
            "Automatic sign-in".into(),
            if auto_user.is_empty() {
                "Off".into()
            } else {
                format!("On ({auto_user})")
            },
        ),
    ];

    let me_key = mine
        .and_then(|u| u.get("name").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or(me);
    let others: Vec<String> = nopw.into_iter().filter(|n| n != me_key).collect();
    if !others.is_empty() {
        rows.push(("Accounts without a password".into(), others.join(", ")));
    }

    let src = "nfua-accounts --list --json";
    if mine.is_none() {
        return make_tile(
            "account",
            WARN,
            "Could not verify your account",
            rows,
            Some(accounts),
            vec![signin],
            "Your signed-in account was not found in the account list.",
            src,
            None,
        );
    }
    if my_pw_mode == Some(2) {
        return make_tile(
            "account",
            BAD,
            "Your account has no password",
            rows,
            Some(Action::new(
                "Set a password",
                "nfua-accounts",
                &["--page", "password"],
            )),
            vec![signin],
            "Anyone at this PC, and any program that asks for an administrator, gets in without one.",
            src,
            None,
        );
    }
    if my_pw_mode == Some(1) {
        return make_tile(
            "account",
            BAD,
            "Your account has an empty password",
            rows,
            Some(Action::new(
                "Set a password",
                "nfua-accounts",
                &["--page", "password"],
            )),
            vec![signin],
            "Your account is set to ask for a password at next sign-in and currently has an empty password.",
            src,
            None,
        );
    }
    if my_pw_mode != Some(0) {
        return make_tile(
            "account",
            UNKNOWN,
            "Could not read your account password state",
            rows,
            Some(accounts),
            vec![signin],
            "",
            src,
            None,
        );
    }
    if !others.is_empty() {
        return make_tile(
            "account",
            WARN,
            format!("{} without a password", plural(others.len(), "account", None)),
            rows,
            Some(accounts),
            vec![],
            "",
            src,
            None,
        );
    }
    if !auto_user.is_empty() {
        return make_tile(
            "account",
            OFF,
            "Automatic sign-in on (optional)",
            rows,
            Some(signin),
            vec![accounts],
            format!(
                "Automatic sign-in is enabled by your choice: whoever turns the PC on gets {auto_user}'s desktop. The lock screen still asks for your password."
            ),
            src,
            Some("optional"),
        );
    }
    make_tile(
        "account",
        GOOD,
        "Password set, automatic sign-in off",
        rows,
        Some(signin),
        vec![accounts],
        "",
        src,
        None,
    )
}

// ============================================================================
// 8. Firmware
// ============================================================================

pub fn hsi_level(attrs: &[Value]) -> u32 {
    let mut level = 0u32;
    for lv in 1..=5u64 {
        let at: Vec<&Value> = attrs
            .iter()
            .filter(|a| a.get("HsiLevel").and_then(Value::as_u64) == Some(lv))
            .collect();
        let all_ok = !at.is_empty()
            && at.iter().all(|a| {
                a.get("Flags")
                    .and_then(Value::as_array)
                    .map(|flags| flags.iter().any(|f| f.as_str() == Some("success")))
                    .unwrap_or(false)
            });
        if !all_ok {
            break;
        }
        level = lv as u32;
    }
    level
}

type FwupdUpdates = Vec<(String, String, String)>;

fn firmware_updates_fwupd(p: &Probe) -> (Option<FwupdUpdates>, String) {
    let argv: Vec<String> = [
        "fwupdmgr",
        "get-updates",
        "--json",
        "--no-unreported-check",
        "--no-metadata-check",
        "--no-remote-check",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    let r = p.run(&argv, Some(30.0));
    if r.rc.is_none() {
        return (None, r.why);
    }
    if let Some(d) = r.json() {
        if d.is_object() {
            let mut out = Vec::new();
            if let Some(devs) = d.get("Devices").and_then(Value::as_array) {
                for dev in devs {
                    let rels: Vec<&Value> = dev
                        .get("Releases")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter(|x| {
                                    x.get("Flags")
                                        .and_then(Value::as_array)
                                        .map(|fl| fl.iter().any(|f| f.as_str() == Some("is-upgrade")))
                                        .unwrap_or(false)
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    if let Some(rel) = rels.first() {
                        let name = dev.get("Name").and_then(Value::as_str).unwrap_or("?");
                        let ver = dev.get("Version").and_then(Value::as_str).unwrap_or("?");
                        let nver = rel.get("Version").and_then(Value::as_str).unwrap_or("?");
                        out.push((name.to_string(), ver.to_string(), nver.to_string()));
                    }
                }
            }
            return (Some(out), String::new());
        }
    }
    if r.rc == Some(2) {
        return (Some(Vec::new()), String::new());
    }
    let src = if !r.err.trim().is_empty() {
        r.err.trim()
    } else {
        r.out.trim()
    };
    let first = src.lines().next().unwrap_or("");
    let why = if !first.is_empty() {
        first.chars().take(200).collect()
    } else {
        format!("exit {}", r.rc.unwrap_or(-1))
    };
    (None, why)
}

pub fn check_firmware(p: &Probe) -> Tile {
    let get = Action::new(
        "Install fwupd",
        "nfua-install",
        &["--page", "browse", "--package", "fwupd"],
    );
    let fix = Action::new("Device Manager", "nfua-devmgr", &["--view", "drivers"]);
    let (dm_data, _why) = p.app_json("nfua-devmgr", &["--drivers", "--firmware", "--json"], Some(60.0));

    let (source, updates): (&str, Vec<(String, String, String)>) =
        if let Some(d) = dm_data.filter(|v| v.get("devices").and_then(Value::as_array).is_some()) {
            let src = "nfua-devmgr --drivers --firmware --json";
            if d.get("present").and_then(Value::as_bool) == Some(false) {
                return make_tile(
                    "firmware",
                    OFF,
                    "Not checked: the firmware updater (fwupd) is not installed",
                    vec![],
                    Some(get),
                    vec![],
                    "fwupd, from App Installer, reads which devices of this PC have newer firmware from their makers.",
                    src,
                    None,
                );
            }
            if let Some(err) = d.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                return make_tile(
                    "firmware",
                    UNKNOWN,
                    "Could not ask the firmware updater",
                    vec![("Why".into(), err.to_string())],
                    Some(fix),
                    vec![],
                    "",
                    src,
                    None,
                );
            }
            let mut ups = Vec::new();
            if let Some(devs) = d.get("devices").and_then(Value::as_array) {
                for x in devs {
                    if let Some(u_arr) = x
                        .get("updates")
                        .and_then(Value::as_array)
                        .filter(|a| !a.is_empty())
                    {
                        let name = x.get("name").and_then(Value::as_str).unwrap_or("?");
                        let ver = x.get("version").and_then(Value::as_str).unwrap_or("?");
                        let nver = u_arr[0].get("version").and_then(Value::as_str).unwrap_or("?");
                        ups.push((name.to_string(), ver.to_string(), nver.to_string()));
                    }
                }
            }
            (src, ups)
        } else {
            let src = "fwupdmgr get-updates";
            if p.which("fwupdmgr").is_none() {
                return make_tile(
                    "firmware",
                    OFF,
                    "Not checked: the firmware updater (fwupd) is not installed",
                    vec![],
                    Some(get),
                    vec![],
                    "fwupd, from App Installer, reads which devices of this PC have newer firmware from their makers.",
                    "fwupdmgr",
                    None,
                );
            }
            let (ups_opt, why) = firmware_updates_fwupd(p);
            let Some(ups) = ups_opt else {
                return make_tile(
                    "firmware",
                    UNKNOWN,
                    "Could not ask the firmware updater",
                    vec![("Why".into(), why)],
                    Some(fix),
                    vec![],
                    "",
                    src,
                    None,
                );
            };
            (src, ups)
        };

    let mut rows: Vec<(String, String)> = updates
        .iter()
        .map(|(n, v, nv)| (n.clone(), format!("{v} \u{2192} {nv}")))
        .collect();

    let rem_argv: Vec<String> = ["fwupdmgr", "get-remotes", "--json"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let rem = p.run(&rem_argv, Some(15.0)).json();
    let newest = rem
        .as_ref()
        .and_then(|v| v.get("Remotes"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter(|x| {
                    x.get("Enabled").and_then(Value::as_bool).unwrap_or(false)
                        && x.get("Kind").and_then(Value::as_str) == Some("download")
                })
                .filter_map(|x| x.get("Mtime").and_then(json_f64))
                .filter(|&t| t > 0.0)
                .reduce(f64::max)
        });
    rows.push((
        "List of updates fetched".into(),
        match newest {
            Some(t) => format!("{} ({})", when_text(Some(t)), ago_text(t, p.now)),
            None => "Never".into(),
        },
    ));

    let sec_argv: Vec<String> = ["fwupdmgr", "security", "--json", "--no-unreported-check"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    if let Some(sec) = p.run(&sec_argv, Some(20.0)).json() {
        if let Some(attrs) = sec
            .get("SecurityAttributes")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            rows.push((
                "Host security level (fwupd)".into(),
                format!("HSI:{} of 5", hsi_level(attrs)),
            ));
        }
    }

    if !updates.is_empty() {
        return make_tile(
            "firmware",
            WARN,
            format!("{} available", plural(updates.len(), "firmware update", None)),
            rows,
            Some(fix),
            vec![],
            "Firmware updates are installed at the next restart; keep the PC on power meanwhile.",
            source,
            None,
        );
    }
    if newest
        .map(|t| days_ago(t, p.now) > FIRMWARE_LIST_OLD_DAYS)
        .unwrap_or(true)
    {
        let age_txt = match newest {
            None => "never fetched".to_string(),
            Some(t) => format!("{} days old", fmt_num(days_ago(t, p.now) as i64)),
        };
        return make_tile(
            "firmware",
            WARN,
            format!("No updates found, but the list is {age_txt}"),
            rows,
            Some(fix),
            vec![],
            "Fetch the list again in Device Manager to see newer firmware.",
            "fwupdmgr get-remotes",
            None,
        );
    }
    make_tile(
        "firmware",
        GOOD,
        "No firmware updates found",
        rows,
        Some(fix),
        vec![],
        "",
        source,
        None,
    )
}

// ============================================================================
// 9. Virus scanner
// ============================================================================

fn signature_time(p: &Probe) -> Option<f64> {
    let mut best: Option<f64> = None;
    for name in p.entries("/var/lib/clamav") {
        if name.ends_with(".cvd") || name.ends_with(".cld") {
            if let Some(t) = p.mtime(&format!("/var/lib/clamav/{name}")) {
                best = Some(best.map_or(t, |b| b.max(t)));
            }
        }
    }
    best
}

pub fn check_antivirus(p: &Probe) -> Tile {
    let get = Action::new(
        "Install ClamAV",
        "nfua-install",
        &["--page", "browse", "--package", "clamav"],
    );
    let scanner = p.which("clamscan").or_else(|| p.which("clamdscan"));
    if scanner.is_none() {
        let mut rows = Vec::new();
        let (d, _) = p.app_json("nfua-install", &["--show", "clamav", "--json"], Some(20.0));
        if let Some(ver) = d
            .as_ref()
            .and_then(|v| v.get("version"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            rows.push((
                "Available in App Installer".into(),
                format!("ClamAV {ver} (package clamav)"),
            ));
        }
        return make_tile(
            "antivirus",
            OFF,
            "None installed (optional)",
            rows,
            Some(get),
            vec![],
            "NFUA OS has no virus scanner of its own and does not pretend to. ClamAV is a free scanner you can add from App Installer; it checks files when you ask it to.",
            "clamscan",
            None,
        );
    }

    let t = signature_time(p);
    let upd = p.systemd_active("clamav-freshclam.service", false);
    let onacc = p.systemd_active("clamav-clamonacc.service", false);
    let daemon = p.systemd_active("clamav-daemon.service", false);
    let rows = vec![
        ("Scanner".into(), "ClamAV".into()),
        (
            "Virus definitions".into(),
            match t {
                Some(ts) => format!("{} ({})", when_text(Some(ts)), ago_text(ts, p.now)),
                None => "None found".into(),
            },
        ),
        (
            "Definition updates".into(),
            if upd == "active" {
                "Automatic"
            } else {
                "Not running"
            }
            .into(),
        ),
        (
            "Scan service".into(),
            if daemon == "active" {
                "Running"
            } else {
                "Not running"
            }
            .into(),
        ),
        (
            "Files checked as they open".into(),
            if onacc == "active" {
                "Yes"
            } else {
                "No (scans when asked)"
            }
            .into(),
        ),
    ];
    let fix = Action::new("App Installer", "nfua-install", &["--page", "updates"]);
    let Some(ts) = t else {
        return make_tile(
            "antivirus",
            WARN,
            "ClamAV has no virus definitions yet",
            rows,
            Some(fix),
            vec![],
            "Definitions are fetched by the clamav-freshclam service.",
            "/var/lib/clamav",
            None,
        );
    };
    if days_ago(ts, p.now) > SIGNATURES_OLD_DAYS {
        return make_tile(
            "antivirus",
            WARN,
            format!(
                "Virus definitions are {} days old",
                fmt_num(days_ago(ts, p.now) as i64)
            ),
            rows,
            Some(fix),
            vec![],
            "Definitions are fetched by the clamav-freshclam service.",
            "/var/lib/clamav",
            None,
        );
    }
    let note = if onacc == "active" {
        ""
    } else {
        "ClamAV checks files when you ask it to; it does not watch files as they are opened."
    };
    make_tile(
        "antivirus",
        GOOD,
        "ClamAV installed, definitions up to date",
        rows,
        Some(fix),
        vec![],
        note,
        "/var/lib/clamav",
        None,
    )
}

// ============================================================================
// 10. CPU Mitigations
// ============================================================================

/// Display names for sysfs vulnerability files whose plain title case reads wrong
/// ("Tsa", "Mds", "L1tf", "Spec Rstack Overflow").
const VULN_NAMES: &[(&str, &str)] = &[
    ("itlb_multihit", "iTLB Multihit"),
    ("l1tf", "L1TF"),
    ("mds", "MDS"),
    ("mmio_stale_data", "MMIO Stale Data"),
    ("reg_file_data_sampling", "RFDS"),
    ("spec_rstack_overflow", "SRSO"),
    ("spec_store_bypass", "Speculative Store Bypass"),
    ("srbds", "SRBDS"),
    ("tsa", "TSA"),
    ("tsx_async_abort", "TSX Async Abort"),
    ("vmscape", "VMScape"),
];

fn title_case_vuln(name: &str) -> String {
    if let Some((_, nice)) = VULN_NAMES.iter().find(|(k, _)| *k == name) {
        return (*nice).to_string();
    }
    name.split('_')
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// How many per-vulnerability rows the CPU Mitigations page lists.
pub const MITIGATION_ROWS: usize = 6;

pub fn check_mitigations(p: &Probe) -> Tile {
    let cmdline = p.read("/proc/cmdline").unwrap_or_default();
    let off_flags: Vec<&str> = cmdline
        .split_whitespace()
        .filter(|&t| {
            t == "mitigations=off"
                || matches!(t, "nopti" | "nospectre_v1" | "nospectre_v2")
                || t.starts_with("spectre_v2=off")
                || t.starts_with("mitigations=off")
        })
        .collect();

    let vuln_dir = "/sys/devices/system/cpu/vulnerabilities";
    let vulns = p.entries(vuln_dir);
    let mut mitigated = 0usize;
    let mut vulnerable = 0usize;
    let mut not_affected = 0usize;
    // (priority, row): vulnerable first, then mitigated, then not affected, so the
    // capped detail list never hides the entries that actually need attention.
    let mut ranked: Vec<(u8, (String, String))> = Vec::new();
    for name in &vulns {
        let val = p
            .read(&format!("{vuln_dir}/{name}"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let low = val.to_lowercase();
        let rank = if low.starts_with("not affected") {
            not_affected += 1;
            2
        } else if low.starts_with("vulnerable") || low.starts_with("unknown: no mitigations") {
            vulnerable += 1;
            0
        } else if !val.is_empty() {
            mitigated += 1;
            1
        } else {
            continue;
        };
        ranked.push((rank, (title_case_vuln(name), val.chars().take(120).collect())));
    }
    // Stable sort keeps the alphabetical order inside each group.
    ranked.sort_by_key(|(rank, _)| *rank);
    let sample_rows: Vec<(String, String)> =
        ranked.into_iter().take(MITIGATION_ROWS).map(|(_, row)| row).collect();

    let mode_off = !off_flags.is_empty();
    let has_vuln = !mode_off && vulnerable > 0;
    let mut rows = vec![(
        "Current boot".into(),
        if mode_off {
            "Off (max performance)"
        } else if has_vuln {
            "On (some vulnerabilities unmitigated)"
        } else {
            "On (safe default)"
        }
        .into(),
    )];
    if !off_flags.is_empty() {
        rows.push(("Kernel flag".into(), off_flags.join(" ")));
    }
    if !vulns.is_empty() {
        rows.push((
            "CPU checks".into(),
            format!("{mitigated} mitigated, {vulnerable} vulnerable, {not_affected} not affected"),
        ));
    }
    rows.extend(sample_rows);

    let fix = Action::new("Performance", "nfua-settings", &["--page", "performance"]);
    let more = vec![Action::new(
        "System Properties",
        "nfua-sysprop",
        &["--performance"],
    )];
    let note = "CPU hardware mitigations guard against Spectre/Meltdown-style side channels. Disabling them reduces syscall and I/O overhead on personal single-user PCs; 1 click + restart in System \u{2192} Performance restores full protection.";

    if mode_off {
        make_tile(
            "mitigations",
            OFF,
            "Off (max performance mode)",
            rows,
            Some(fix),
            more,
            note,
            "/proc/cmdline, /sys/devices/system/cpu/vulnerabilities",
            Some("optional"),
        )
    } else if has_vuln {
        make_tile(
            "mitigations",
            WARN,
            format!("Warning: {} vulnerable", plural(vulnerable, "CPU check", None)),
            rows,
            Some(fix),
            more,
            note,
            "/proc/cmdline, /sys/devices/system/cpu/vulnerabilities",
            None,
        )
    } else {
        make_tile(
            "mitigations",
            GOOD,
            "On (safe default)",
            rows,
            Some(fix),
            more,
            note,
            "/proc/cmdline, /sys/devices/system/cpu/vulnerabilities",
            None,
        )
    }
}

// ============================================================================
// Runner, Dismissal, and Summary
// ============================================================================

pub fn run_one(area: &str, probe: &Probe) -> Tile {
    let t0 = Instant::now();
    let mut t = match area {
        "firewall" => check_firewall(probe),
        "updates" => check_updates(probe),
        "restore" => check_restore(probe),
        "backup" => check_backup(probe),
        "encryption" => check_encryption(probe),
        "secureboot" => check_secureboot(probe),
        "account" => check_account(probe),
        "firmware" => check_firmware(probe),
        "antivirus" => check_antivirus(probe),
        "mitigations" => check_mitigations(probe),
        other => make_tile(
            other,
            UNKNOWN,
            "Could not check this",
            vec![("Why".into(), format!("unknown area {other}"))],
            None,
            vec![],
            "",
            "",
            None,
        ),
    };
    t.took = (t0.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
    t
}

/// Run checks concurrently on worker threads, calling `on_tile` as each completes,
/// and return tiles in the requested order.
pub fn run_all<F>(areas: Option<&[String]>, probe: &Probe, mut on_tile: F) -> Vec<Tile>
where
    F: FnMut(&Tile),
{
    let list: Vec<String> = match areas {
        Some(a) => a.iter().filter(|x| is_valid_area(x)).cloned().collect(),
        None => ORDER.iter().map(|s| (*s).to_string()).collect(),
    };
    if list.is_empty() {
        return Vec::new();
    }

    let (tx, rx) = std::sync::mpsc::channel::<Tile>();
    let mut results: HashMap<String, Tile> = HashMap::with_capacity(list.len());

    std::thread::scope(|scope| {
        for area in &list {
            let tx_c = tx.clone();
            let area_c = area.clone();
            scope.spawn(move || {
                let tile = run_one(&area_c, probe);
                let _ = tx_c.send(tile);
            });
        }
        drop(tx);
        for tile in rx {
            on_tile(&tile);
            results.insert(tile.id.clone(), tile);
        }
    });

    list.into_iter()
        .filter_map(|a| results.remove(&a))
        .collect()
}

pub fn fingerprint(t: &Tile) -> String {
    format!("{}:{}", t.state, t.status)
}

pub fn is_dismissed(t: &Tile, dismissed: &BTreeMap<String, String>) -> bool {
    let Some(fp) = dismissed.get(&t.id) else {
        return false;
    };
    matches!(t.state.as_str(), WARN | OFF | UNKNOWN) && fp == &fingerprint(t)
}

pub fn apply_dismissed(tiles: &mut [Tile], dismissed: &BTreeMap<String, String>) {
    for t in tiles.iter_mut() {
        t.dismissed = is_dismissed(t, dismissed);
    }
}

pub fn counted_state(t: &Tile) -> &str {
    if t.dismissed { GOOD } else { t.state.as_str() }
}

pub fn summary(tiles: &[Tile]) -> Summary {
    let bad: Vec<&Tile> = tiles.iter().filter(|t| counted_state(t) == BAD).collect();
    let warn: Vec<&Tile> = tiles.iter().filter(|t| counted_state(t) == WARN).collect();
    let unk: Vec<&Tile> = tiles.iter().filter(|t| counted_state(t) == UNKNOWN).collect();
    let opt: Vec<&Tile> = tiles
        .iter()
        .filter(|t| !t.dismissed && t.state == OFF)
        .collect();
    let dis: Vec<&Tile> = tiles.iter().filter(|t| t.dismissed).collect();

    let (state, title, text) = if !bad.is_empty() {
        let who = if bad.len() == 1 {
            bad[0].title.clone()
        } else {
            plural(bad.len(), "area", None)
        };
        (
            BAD.to_string(),
            "Action needed".to_string(),
            format!("{who} needs your attention now."),
        )
    } else if !warn.is_empty() {
        let who = if warn.len() == 1 {
            warn[0].title.clone()
        } else {
            plural(warn.len(), "area", None)
        };
        (
            WARN.to_string(),
            "Worth a look".to_string(),
            format!("{who} recommended to review. Everything else is fine."),
        )
    } else if !unk.is_empty() {
        (
            UNKNOWN.to_string(),
            "Mostly protected".to_string(),
            format!(
                "No active warnings, though {} could not be checked.",
                plural(unk.len(), "area", None)
            ),
        )
    } else {
        (
            GOOD.to_string(),
            "All good \u{2713}".to_string(),
            "Zero active warnings. Everything looks good on this PC.".to_string(),
        )
    };

    Summary {
        bad: bad.iter().map(|t| t.id.clone()).collect(),
        warn: warn.iter().map(|t| t.id.clone()).collect(),
        unknown: unk.iter().map(|t| t.id.clone()).collect(),
        optional: opt.iter().map(|t| t.id.clone()).collect(),
        dismissed: dis.iter().map(|t| t.id.clone()).collect(),
        state,
        title,
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn test_hsi_level() {
        assert_eq!(hsi_level(&[]), 0);
        assert_eq!(
            hsi_level(&[
                json!({"HsiLevel": 1, "Flags": ["success"]}),
                json!({"HsiLevel": 2, "Flags": ["success"]}),
                json!({"HsiLevel": 3, "Flags": []}),
            ]),
            2
        );
        assert_eq!(
            hsi_level(&[
                json!({"HsiLevel": 1, "Flags": []}),
                json!({"HsiLevel": 2, "Flags": ["success"]}),
            ]),
            0
        );
    }

    #[test]
    fn test_dismiss_and_summary() {
        let mut tiles = vec![
            make_tile("firewall", WARN, "Off", vec![], None, vec![], "", "", None),
            make_tile("account", BAD, "No pw", vec![], None, vec![], "", "", None),
            make_tile("encryption", OFF, "Not encrypted", vec![], None, vec![], "", "", None),
        ];
        let mut dis = BTreeMap::new();
        dis.insert("firewall".into(), fingerprint(&tiles[0]));
        dis.insert("account".into(), "*".into());
        dis.insert("encryption".into(), "*".into());
        apply_dismissed(&mut tiles, &dis);
        assert!(tiles[0].dismissed);
        assert!(!tiles[1].dismissed, "BAD red alert must never be dismissed");
        assert!(!tiles[2].dismissed, "wildcard '*' must not hide warnings");

        dis.insert("encryption".into(), fingerprint(&tiles[2]));
        apply_dismissed(&mut tiles, &dis);
        assert!(tiles[2].dismissed);

        let s = summary(&tiles);
        assert_eq!(s.state, BAD);
        assert_eq!(s.title, "Action needed");

        // Changing status un-dismisses fingerprint-tied warning
        tiles[0].status = "Incoming allowed".into();
        apply_dismissed(&mut tiles, &dis);
        assert!(!tiles[0].dismissed);
    }

    #[test]
    fn test_laser7_security_edge_cases() {
        // Non-ASCII restore-point ID where byte 8 == b'-' must return None without panicking.
        assert_eq!(parse_ymdhms_id("йййй-0102030405"), None);
        assert_eq!(parse_ymdhms_id("2026\u{00e9}1-02030400"), None);
        assert!(parse_ymdhms_id("20261119-090000").is_some());

        // Missing sibling app in not_read -> WARN, not OFF.
        let t_fw = not_read("firewall", "NFUA Firewall", "not installed", None);
        assert_eq!(t_fw.state, WARN);

        // Missing / mode 1 account never reports GOOD "Password set".
        let root = std::env::temp_dir().join(format!("nfua-sec-laser7-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        let sysroot = root.join("sys");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(sysroot.join("sys/firmware/efi/efivars")).unwrap();
        std::fs::create_dir_all(sysroot.join("sys/devices/system/cpu/vulnerabilities")).unwrap();
        std::fs::create_dir_all(sysroot.join("proc")).unwrap();

        let mk = |name: &str, body: &str| {
            let p = bin.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
        };

        // 1. Account missing & mode 1
        mk("nfua-accounts", "echo '{\"me\":\"alice\",\"users\":[],\"autologin\":{\"effective_user\":\"\"}}'");
        let mut env = HashMap::new();
        env.insert("PATH".into(), format!("{}:/usr/bin:/bin", bin.display()));
        env.insert("NFUA_SYSROOT".into(), sysroot.to_string_lossy().into_owned());
        let p = Probe::from_env(env.clone());
        assert_ne!(check_account(&p).state, GOOD);

        mk("nfua-accounts", "echo '{\"me\":\"alice\",\"users\":[{\"name\":\"alice\",\"type\":\"administrator\",\"password_mode\":1,\"is_current_user\":true}],\"autologin\":{\"effective_user\":\"\"}}'");
        assert_eq!(check_account(&p).state, BAD);

        // 2. Updates error reported -> WARN instead of Up to date
        mk("nfua-install", "echo '{\"counts\":{\"total\":0,\"security\":0},\"last_checked\":9999999999,\"auto\":{\"enabled\":true},\"errors\":[{\"text\":\"repo failed\"}],\"updates\":[]}'");
        assert_eq!(check_updates(&p).state, WARN);

        // 3. MokSBStateRT disables Secure Boot validation even when SecureBoot == 1
        let efi_sb = sysroot.join(format!("sys/firmware/efi/efivars/SecureBoot-{EFI_GLOBAL}"));
        let efi_mok = sysroot.join(format!("sys/firmware/efi/efivars/MokSBStateRT-{EFI_SHIM}"));
        std::fs::write(&efi_sb, [6u8, 0, 0, 0, 1]).unwrap();
        std::fs::write(&efi_mok, [6u8, 0, 0, 0, 1]).unwrap();
        assert_eq!(check_secureboot(&p).state, OFF);
        assert!(check_secureboot(&p).status.contains("validation disabled in shim"));

        // 4. Mitigations "Unknown: No mitigations" / "Vulnerable" without cmdline off -> WARN
        std::fs::write(sysroot.join("proc/cmdline"), "ro quiet\n").unwrap();
        std::fs::write(sysroot.join("sys/devices/system/cpu/vulnerabilities/tsa"), "Unknown: No mitigations\n").unwrap();
        assert_eq!(check_mitigations(&p).state, WARN);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Regression (2026-12-04 manual QA): the detail list showed the first six entries
    /// alphabetically, all "Not affected", and hid every "Vulnerable" one.
    #[test]
    fn test_mitigation_rows_list_vulnerable_entries_first() {
        let root = std::env::temp_dir().join(format!(
            "nfua-security-mitig-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let vdir = root.join("sys/devices/system/cpu/vulnerabilities");
        std::fs::create_dir_all(&vdir).unwrap();
        std::fs::create_dir_all(root.join("proc")).unwrap();
        std::fs::write(root.join("proc/cmdline"), "quiet mitigations=off\n").unwrap();
        let entries = [
            ("aaa", "Not affected"),
            ("bbb", "Not affected"),
            ("ccc", "Not affected"),
            ("ddd", "Not affected"),
            ("eee", "Not affected"),
            ("fff", "Not affected"),
            ("ggg", "Not affected"),
            ("mmm", "Mitigation: something"),
            ("yyy", "Vulnerable"),
            ("zzz", "Vulnerable: no barriers"),
        ];
        for (n, v) in entries {
            std::fs::write(vdir.join(n), format!("{v}\n")).unwrap();
        }
        let mut env = HashMap::new();
        env.insert("NFUA_SYSROOT".to_string(), root.to_string_lossy().into_owned());
        let tile = check_mitigations(&crate::probes::Probe::from_env(env));
        let _ = std::fs::remove_dir_all(&root);

        let names: Vec<&str> = tile.details.iter().map(|r| r[0].as_str()).collect();
        let cpu_rows: Vec<&str> = names
            .iter()
            .copied()
            .filter(|n| !matches!(*n, "Current boot" | "Kernel flag" | "CPU checks"))
            .collect();
        assert_eq!(cpu_rows.len(), MITIGATION_ROWS);
        assert_eq!(&cpu_rows[..3], &["Yyy", "Zzz", "Mmm"], "rows: {names:?}");
        assert!(tile
            .details
            .iter()
            .any(|r| r[0] == "CPU checks" && r[1] == "1 mitigated, 2 vulnerable, 7 not affected"));
    }

    /// Stage-1 polish: sysfs names read as proper acronyms, unknown ones fall back to title case.
    #[test]
    fn test_vulnerability_display_names() {
        assert_eq!(title_case_vuln("tsa"), "TSA");
        assert_eq!(title_case_vuln("mds"), "MDS");
        assert_eq!(title_case_vuln("l1tf"), "L1TF");
        assert_eq!(title_case_vuln("spec_rstack_overflow"), "SRSO");
        assert_eq!(title_case_vuln("itlb_multihit"), "iTLB Multihit");
        assert_eq!(title_case_vuln("spectre_v2"), "Spectre V2");
        assert_eq!(title_case_vuln("some_new_bug"), "Some New Bug");
        assert_eq!(title_case_vuln(""), "");
        assert_eq!(title_case_vuln("__"), "  ");
        for (k, v) in VULN_NAMES {
            assert!(v.chars().count() <= 24, "{k} display name too long for the key column");
        }
    }

    #[test]
    fn test_firewall_check_accept_read_error_degraded_ks_and_public_exposure() {
        let root = std::env::temp_dir().join(format!("nfua-sec-fw-fx2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let mk = |name: &str, body: &str| {
            let p = bin.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
        };
        mk("systemctl", "echo inactive");
        let mut env = HashMap::new();
        env.insert("PATH".into(), format!("{}:/usr/bin:/bin", bin.display()));
        let p = Probe::from_env(env);

        // 1. DEFAULT_INPUT_POLICY="ACCEPT" emitted as "accept" MUST produce WARN, never GOOD.
        mk("nfua-firewall", r#"echo '{"status":"active","enabled":true,"defaults":{"incoming":"accept"},"networks":[]}'"#);
        let t_acc = check_firewall(&p);
        assert_eq!(t_acc.state, WARN);
        assert!(t_acc.status.contains("incoming connections are allowed"));

        // 2. read_error present even with status=="active" MUST produce UNKNOWN, never GOOD.
        mk("nfua-firewall", r#"echo '{"status":"active","enabled":true,"defaults":{"incoming":"drop"},"read_error":"NotInstalled","note":"helper down","networks":[]}'"#);
        let t_err = check_firewall(&p);
        assert_eq!(t_err.state, UNKNOWN);

        // 3. Degraded VPN Kill Switch MUST produce WARN.
        mk("nfua-firewall", r#"echo '{"status":"active","enabled":true,"defaults":{"incoming":"drop"},"kill_switch":{"active":false,"configured":true,"degraded":true},"networks":[]}'"#);
        let t_ks = check_firewall(&p);
        assert_eq!(t_ks.state, WARN);
        assert!(t_ks.status.contains("Kill Switch"));

        // 4. Active smbd with Public inbound allow rule MUST produce WARN.
        mk("systemctl", r#"if [ "$2" = "smbd.service" ]; then echo active; else echo inactive; fi"#);
        mk("nfua-firewall", r#"echo '{"status":"active","enabled":true,"defaults":{"incoming":"drop"},"networks":[{"name":"wlan0","state":"up","category":"public"}],"inbound":[{"name":"File and Printer Sharing","enabled":"Yes","action":"Allow","status":"active","profile":"Public","local_port":"445"}]}'"#);
        let t_smb = check_firewall(&p);
        assert_eq!(t_smb.state, WARN);
        assert!(t_smb.status.contains("smbd"));

        // 5. Degraded App Guard error MUST produce WARN.
        mk("systemctl", "echo inactive");
        mk("nfua-firewall", r#"echo '{"status":"active","enabled":true,"defaults":{"incoming":"drop"},"app_guard":{"enabled":true,"loaded":false,"error":"BPF map load failed"},"networks":[]}'"#);
        let t_ag = check_firewall(&p);
        assert_eq!(t_ag.state, WARN);
        assert!(t_ag.status.contains("App Guard"));

        // 6. Healthy active firewall with drop default -> GOOD.
        mk("nfua-firewall", r#"echo '{"status":"active","enabled":true,"defaults":{"incoming":"drop"},"networks":[{"name":"wlan0","state":"up","category":"public"}],"inbound":[]}'"#);
        assert_eq!(check_firewall(&p).state, GOOD);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_p2_13_secure_boot_setup_mode_and_unencrypted_swap_warn() {
        let root = std::env::temp_dir().join(format!("nfua-sec-p213-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let efivars = root.join("sys/firmware/efi/efivars");
        std::fs::create_dir_all(&efivars).unwrap();
        // SecureBoot=1 AND SetupMode=1 firmware quirk MUST produce WARN, never GOOD.
        std::fs::write(efivars.join("SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c"), [0, 0, 0, 0, 1]).unwrap();
        std::fs::write(efivars.join("SetupMode-8be4df61-93ca-11d2-aa0d-00e098032b8c"), [0, 0, 0, 0, 1]).unwrap();

        // Encrypted root + unencrypted swap partition MUST produce WARN.
        let proc_dir = root.join("proc");
        let proc_self = proc_dir.join("self");
        std::fs::create_dir_all(&proc_self).unwrap();
        std::fs::write(proc_self.join("mounts"), "/dev/mapper/cryptroot / ext4 rw 0 0\n").unwrap();
        std::fs::write(proc_dir.join("swaps"), "Filename\tType\tSize\tUsed\tPriority\n/dev/nvme0n1p3\tpartition\t8388604\t0\t-2\n").unwrap();

        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let lsblk = bin.join("lsblk");
        std::fs::write(
            &lsblk,
            "#!/bin/sh\nif echo \"$*\" | grep -q cryptroot; then echo '{\"blockdevices\":[{\"name\":\"cryptroot\",\"type\":\"crypt\",\"fstype\":\"ext4\"}]}'; else echo '{\"blockdevices\":[{\"name\":\"nvme0n1p3\",\"type\":\"part\",\"fstype\":\"swap\"}]}'; fi\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&lsblk, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut env = HashMap::new();
        env.insert("PATH".into(), format!("{}:/usr/bin:/bin", bin.display()));
        env.insert("NFUA_SYSROOT".into(), root.to_string_lossy().into_owned());
        let p = Probe::from_env(env);

        let sb_tile = check_secureboot(&p);
        assert_eq!(sb_tile.state, WARN, "SetupMode=1 with SecureBoot=1 must be WARN: {:?}", sb_tile.status);

        let enc_tile = check_encryption(&p);
        assert_eq!(enc_tile.state, WARN, "Encrypted root with plain swap must be WARN: {:?}", enc_tile.status);
        assert!(enc_tile.status.contains("swap"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_check_account_warns_other_passwordless_even_with_autologin() {
        let root = std::env::temp_dir().join(format!("nfua-sec-acct-p116-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_cli = bin.join("nfua-accounts");
        std::fs::write(
            &fake_cli,
            "#!/bin/sh\necho '{\"me\":\"me\",\"users\":[{\"name\":\"me\",\"is_current_user\":true,\"password_mode\":0,\"locked\":false,\"autologin\":true},{\"name\":\"guest2\",\"is_current_user\":false,\"password_mode\":2,\"locked\":false,\"autologin\":false}],\"autologin\":{\"effective_user\":\"me\"}}'\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut env = HashMap::new();
        env.insert("PATH".into(), format!("{}:/usr/bin:/bin", bin.display()));
        let p = Probe::from_env(env);
        let tile = check_account(&p);
        assert_eq!(tile.state, WARN, "other passwordless account must not be hidden by autologin");
        assert!(tile.status.contains("without a password"), "{}", tile.status);
        let _ = std::fs::remove_dir_all(&root);
    }
}
