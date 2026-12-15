//! System information readers (`computer`, `workgroup`, `pretty`, `mitigations`,
//! `swaps`, `profiles`, `backups`, `restore`, `effects`, `remote`) and `--list`
//! JSON + text output matching `sysinfo.py`, `restore.py`, and `run.py` 1:1.

use crate::envd;
use crate::rules;
use crate::sysbus::{self, HelperClient, HostnamedClient, SystemdClient, TimedatedClient};
use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::ffi::CStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const NFUA_REMOTE_BIN: &str = "nfua-remote";
pub const NFUA_REMOTE_UNIT: &str = "nfua-remote-host.service";
/// NFUA Remote ports: udp/47990 (discovery), tcp/47991 (control), udp/47992 (media),
/// tcp/47993 (pairing/QR). Formatted as `PROTO/PORT` for `nfua-firewall --allow-port`.
pub const NFUA_REMOTE_FIREWALL_PORTS: &str = "any/47990-47993";
pub const NFUA_REMOTE_FIREWALL_NAME: &str = "NFUA Remote";

pub const RESTORE_NAME: &str = "nfua-restore";
pub const RESTORE_ROW_TITLE: &str = "System disk (system)";
pub const RESTORE_NO_HELPER: &str =
    "The Restore points helper is not installed yet: run its installer from the Desktop (it asks for your password once).";

pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_timestamp(secs: f64) -> String {
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    let hour12 = match tm.tm_hour % 12 {
        0 => 12,
        h => h,
    };
    let ampm = if tm.tm_hour >= 12 { "PM" } else { "AM" };
    format!(
        "{:02}/{:02}/{:04} {:02}:{:02} {ampm}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_year + 1900,
        hour12,
        tm.tm_min
    )
}

pub fn format_date(secs: f64) -> String {
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!(
        "{:02}/{:02}/{:04}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_year + 1900
    )
}

pub fn current_user_name() -> String {
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            return CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned();
        }
    }
    env::var("USER").unwrap_or_else(|_| "you".into())
}

// ---------------------------------------------------------------------------
// Tool resolution (honors NFUA_SYSPROP_TOOLS_DIR & harness isolation)
// ---------------------------------------------------------------------------

fn is_executable(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

pub fn tool(name: &str) -> Option<PathBuf> {
    if let Ok(d) = env::var("NFUA_SYSPROP_TOOLS_DIR") {
        if !d.is_empty() {
            let p = PathBuf::from(d).join(name);
            return if is_executable(&p) { Some(p) } else { None };
        }
    }
    if sysbus::in_harness() {
        return None;
    }
    let local_bin = paths::home_dir().join(".local").join("bin").join(name);
    if is_executable(&local_bin) {
        return Some(local_bin);
    }
    let path_var = env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
    for dir in path_var.split(':').filter(|s| !s.is_empty()) {
        let p = PathBuf::from(dir).join(name);
        if is_executable(&p) {
            return Some(p);
        }
    }
    None
}

pub fn run_cmd(prog: &Path, args: &[&str]) -> (i32, String, String) {
    match Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(o) => (
            o.status.code().unwrap_or(1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        ),
        Err(e) => (127, String::new(), e.to_string()),
    }
}

pub fn launch_detached(prog: &Path, args: &[String]) -> Result<(), String> {
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, _) in env::vars() {
        if k.starts_with("NFUA_SYSPROP_") {
            cmd.env_remove(&k);
        }
    }
    let child = cmd.spawn().map_err(|e| e.to_string())?;
    crate::idle::reap_in_background(child);
    Ok(())
}

// ---------------------------------------------------------------------------
// Computer name / workgroup / pretty hostname
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct ComputerInfo {
    pub static_name: String,
    pub kernel_name: String,
    pub pending: bool,
    pub workgroup: Option<String>,
    pub tidy: bool,
    pub old_name: String,
    pub base: String,
}

pub fn workgroup() -> Option<String> {
    let text = rules::read_text(&sysbus::real_path("/etc/samba/smb.conf"));
    if text.is_empty() {
        return None;
    }
    let mut section = String::new();
    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') || s.starts_with(';') {
            continue;
        }
        if s.starts_with('[') && s.ends_with(']') {
            section = s[1..s.len() - 1].trim().to_ascii_lowercase();
            continue;
        }
        if section == "global" {
            if let Some((k, v)) = s.split_once('=') {
                if k.trim().eq_ignore_ascii_case("workgroup") {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    Some("WORKGROUP".to_string())
}

pub fn computer() -> ComputerInfo {
    let hn_path = sysbus::real_path("/etc/hostname");
    let hosts_path = sysbus::real_path("/etc/hosts");
    let static_raw = rules::read_text(&hn_path).trim().to_string();
    let kernel = rules::read_text(&sysbus::real_path("/proc/sys/kernel/hostname"))
        .trim()
        .to_string();
    let hosts = rules::read_text(&hosts_path);
    let journal: Value =
        serde_json::from_str(&rules::read_text(&sysbus::state_file("hostname.json")))
            .unwrap_or_else(|_| json!({}));
    let old = journal
        .get("old")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let names = rules::hosts_names(&hosts);
    let static_name = if static_raw.is_empty() {
        kernel.clone()
    } else {
        static_raw.clone()
    };
    let pending = !static_raw.is_empty() && static_raw != kernel;
    let tidy = !old.is_empty()
        && old != static_name
        && kernel == static_name
        && names.iter().any(|n| n == &old);
    let base_concat = format!(
        "{}{}",
        rules::sha256_file(&hn_path),
        rules::sha256_file(&hosts_path)
    );
    ComputerInfo {
        static_name,
        kernel_name: kernel,
        pending,
        workgroup: workgroup(),
        tidy,
        old_name: old,
        base: rules::sha256_bytes(base_concat.as_bytes()),
    }
}

pub fn pretty() -> (String, Option<String>) {
    match HostnamedClient.pretty() {
        Ok(s) => (s, None),
        Err(e) => {
            let info = rules::read_text(&sysbus::real_path("/etc/machine-info"));
            let mut val = String::new();
            for line in info.lines() {
                if let Some(rest) = line.strip_prefix("PRETTY_HOSTNAME=") {
                    val = rest.trim().trim_matches('"').to_string();
                    break;
                }
            }
            (val, Some(e.kind))
        }
    }
}

// ---------------------------------------------------------------------------
// Mitigations
// ---------------------------------------------------------------------------

pub fn mitigations() -> rules::MitigationsState {
    match HelperClient.mitigations() {
        Ok(mut st) => {
            st.helper_installed = true;
            st.read_only = sysbus::gate().is_some();
            st.gate = sysbus::gate();
            st
        }
        Err(e) => {
            let mut st = rules::read_mitigations_state(
                &sysbus::real_path("/etc/default/grub"),
                &sysbus::real_path("/etc/default/grub.d"),
                &sysbus::real_path("/proc/cmdline"),
                &sysbus::real_path("/sys/devices/system/cpu/vulnerabilities"),
            );
            st.helper_installed = HelperClient.installed();
            st.helper_error = Some(format!("{}: {}", e.kind, e.message));
            st.read_only = true;
            st.gate = sysbus::gate().or_else(|| Some(sysbus::INSTALL_HINT.to_string()));
            st
        }
    }
}

// ---------------------------------------------------------------------------
// Swap / Virtual memory
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwapArea {
    pub name: String,
    pub kind: String,
    pub label: String,
    pub detail: String,
    pub size: u64,
    pub used: u64,
    pub priority: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SwapInfo {
    pub areas: Vec<SwapArea>,
    pub total: u64,
    pub ram: u64,
    pub swappiness: String,
    pub page_cluster: String,
}

pub fn swaps() -> SwapInfo {
    let mut areas = Vec::new();
    let text = rules::read_text(Path::new("/proc/swaps"));
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 5 {
            continue;
        }
        let name = f[0].to_string();
        let raw_kind = f[1];
        let size = f[2].parse::<u64>().unwrap_or(0).saturating_mul(1024);
        let used = f[3].parse::<u64>().unwrap_or(0).saturating_mul(1024);
        let priority = f[4].parse::<i32>().unwrap_or(0);
        let (kind, label, detail) = if name.starts_with("/dev/zram") {
            let dev = Path::new(&name)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "zram0".into());
            let alg_raw = rules::read_text(Path::new(&format!("/sys/block/{dev}/comp_algorithm")));
            let alg = alg_raw
                .split('[')
                .nth(1)
                .and_then(|r| r.split(']').next())
                .unwrap_or("?");
            (
                "zram".to_string(),
                format!("Compressed swap in RAM ({dev})"),
                format!("zram, {alg}, set in /etc/systemd/zram-generator.conf"),
            )
        } else if raw_kind == "file" {
            (
                "file".to_string(),
                format!("{name} on the system drive"),
                "/etc/fstab".to_string(),
            )
        } else {
            (
                "partition".to_string(),
                name.clone(),
                "/etc/fstab".to_string(),
            )
        };
        areas.push(SwapArea {
            name,
            kind,
            label,
            detail,
            size,
            used,
            priority,
        });
    }
    let total = areas.iter().map(|a| a.size).sum();
    let swappiness = rules::read_text(Path::new("/proc/sys/vm/swappiness"))
        .trim()
        .to_string();
    let page_cluster = rules::read_text(Path::new("/proc/sys/vm/page-cluster"))
        .trim()
        .to_string();
    let mut ram = 0u64;
    for line in rules::read_text(Path::new("/proc/meminfo")).lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            if let Some(kb) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                ram = kb.saturating_mul(1024);
            }
            break;
        }
    }
    SwapInfo {
        areas,
        total,
        ram,
        swappiness,
        page_cluster,
    }
}

// ---------------------------------------------------------------------------
// User profiles
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileRow {
    pub name: String,
    pub uid: u32,
    pub home: String,
    pub modified: Option<f64>,
    pub size: Option<u64>,
    pub current: bool,
    pub kind: String,
    pub status: String,
}

pub fn profiles() -> Vec<ProfileRow> {
    let me = unsafe { libc::getuid() };
    let mut out = Vec::new();
    let passwd = rules::read_text(Path::new("/etc/passwd"));
    for line in passwd.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() < 6 {
            continue;
        }
        let Ok(uid) = parts[2].parse::<u32>() else {
            continue;
        };
        let home = parts[5];
        if !(1000..60000).contains(&uid) || !home.starts_with("/home/") {
            continue;
        }
        let modified = fs::metadata(home)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64());
        out.push(ProfileRow {
            name: parts[0].to_string(),
            uid,
            home: home.to_string(),
            modified,
            size: None,
            current: uid == me,
            kind: "Local".to_string(),
            status: "Local".to_string(),
        });
    }
    out
}

pub fn du_bytes(path: &str) -> Option<u64> {
    let out = Command::new("du")
        .args(["-sxb", "--", path])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    s.split_whitespace().next()?.parse::<u64>().ok()
}

// ---------------------------------------------------------------------------
// Backups & Restore points
// ---------------------------------------------------------------------------

pub fn backups_file() -> PathBuf {
    paths::config_dir("sysprop")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("sysprop"))
        .join("backups.json")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupRow {
    pub title: String,
    pub timer: String,
    pub service: String,
    pub user: bool,
    pub icon: String,
    pub what: String,
    pub where_str: String,
    pub restore: String,
    pub size_path: Option<String>,
    pub size_hint: String,
    pub run_note: String,
    pub installed: Option<bool>,
    pub on: Option<bool>,
    pub enabled: Option<String>,
    pub running: bool,
    pub result: Option<String>,
    pub last_start: Option<f64>,
    pub last_trigger: Option<f64>,
    pub next: Option<f64>,
    pub error: Option<String>,
}

pub fn backup_rows() -> Vec<BackupRow> {
    let raw = rules::read_text(&backups_file());
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else { continue };
        let (Some(title), Some(timer), Some(service)) = (
            obj.get("title").and_then(Value::as_str).filter(|s| !s.is_empty()),
            obj.get("timer").and_then(Value::as_str).filter(|s| !s.is_empty()),
            obj.get("service").and_then(Value::as_str).filter(|s| !s.is_empty()),
        ) else {
            continue;
        };
        let user = obj.get("user").and_then(Value::as_bool).unwrap_or(false);
        let icon = match obj.get("icon").and_then(Value::as_str) {
            Some("cloud") => "cloud".to_string(),
            _ => "drive".to_string(),
        };
        let mut row = BackupRow {
            title: title.to_string(),
            timer: timer.to_string(),
            service: service.to_string(),
            user,
            icon,
            what: obj.get("what").and_then(Value::as_str).unwrap_or("").into(),
            where_str: obj.get("where").and_then(Value::as_str).unwrap_or("").into(),
            restore: obj.get("restore").and_then(Value::as_str).unwrap_or("").into(),
            size_path: obj
                .get("size_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    if let Some(rest) = s.strip_prefix("~/") {
                        paths::home_dir().join(rest).to_string_lossy().into_owned()
                    } else {
                        s.to_string()
                    }
                }),
            size_hint: obj.get("size_hint").and_then(Value::as_str).unwrap_or("").into(),
            run_note: obj.get("run_note").and_then(Value::as_str).unwrap_or("").into(),
            installed: None,
            on: None,
            enabled: None,
            running: false,
            result: None,
            last_start: None,
            last_trigger: None,
            next: None,
            error: None,
        };
        let sd = SystemdClient::new(user);
        match (
            sd.unit_props(timer, &["Unit", "Timer"]),
            sd.unit_props(service, &["Unit", "Service"]),
        ) {
            (Ok(t), Ok(s)) => {
                row.installed = Some(sysbus::prop_str(&t, "LoadState") == "loaded");
                row.on = Some(sysbus::prop_str(&t, "ActiveState") == "active");
                let ufs = sysbus::prop_str(&t, "UnitFileState");
                row.enabled = if ufs.is_empty() { None } else { Some(ufs) };
                row.next = sysbus::prop_u64(&t, "NextElapseUSecRealtime").map(|u| u as f64 / 1e6);
                row.last_trigger = sysbus::prop_u64(&t, "LastTriggerUSec").map(|u| u as f64 / 1e6);
                let sa = sysbus::prop_str(&s, "ActiveState");
                row.running = sa == "active" || sa == "activating";
                let res = sysbus::prop_str(&s, "Result");
                row.result = if res.is_empty() { None } else { Some(res) };
                row.last_start = sysbus::prop_u64(&s, "ExecMainStartTimestamp").map(|u| u as f64 / 1e6);
            }
            (Err(e), _) | (_, Err(e)) => {
                row.error = Some(format!("{}: {}", e.kind, e.message));
            }
        }
        rows.push(row);
    }
    rows
}

pub fn restore_status() -> Option<Value> {
    let cmd = tool(RESTORE_NAME)?;
    let (rc, out, err) = run_cmd(&cmd, &["--status", "--json"]);
    if rc != 0 {
        let msg = if !err.trim().is_empty() {
            err.trim().lines().last().unwrap_or("error").to_string()
        } else if !out.trim().is_empty() {
            out.trim().lines().last().unwrap_or("error").to_string()
        } else {
            format!("exit {rc}")
        };
        return Some(json!({ "error": msg }));
    }
    match serde_json::from_str::<Value>(&out) {
        Ok(v) if v.is_object() => Some(v),
        _ => Some(json!({ "error": format!("unreadable answer from {RESTORE_NAME} --status --json") })),
    }
}

pub fn restore_helper_ok(st: &Value) -> bool {
    st.get("helper")
        .and_then(|h| h.get("installed"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn restore_state_text(st: &Value) -> String {
    if st.get("error").is_some() {
        return "Unknown".into();
    }
    if st.get("running").and_then(Value::as_bool).unwrap_or(false) {
        return "Running".into();
    }
    if st.get("protection").and_then(Value::as_bool).unwrap_or(false) {
        "On".into()
    } else {
        "Off".into()
    }
}

pub fn restore_detail(st: &Value) -> String {
    if let Some(err) = st.get("error").and_then(Value::as_str) {
        return format!("Restore points do not answer: {err}");
    }
    let prot = st.get("protection").and_then(Value::as_bool).unwrap_or(false);
    let n = st.get("points").and_then(Value::as_u64).unwrap_or(0);
    let mut text = if !prot && n == 0 {
        "Protection is off: no restore points are made.".to_string()
    } else if n == 0 {
        "No restore points yet.".to_string()
    } else {
        let used = st
            .get("used_bytes")
            .and_then(Value::as_u64)
            .map(format_size)
            .unwrap_or_else(|| "space not measured yet".into());
        let mut s = format!(
            "{n} restore point{}, using {used}",
            if n == 1 { "" } else { "s" }
        );
        if let Some(new) = st.get("newest").and_then(Value::as_object) {
            let when = new
                .get("time")
                .and_then(Value::as_f64)
                .map(format_timestamp)
                .or_else(|| new.get("created").and_then(Value::as_str).map(String::from))
                .unwrap_or_default();
            let desc = new.get("description").and_then(Value::as_str).unwrap_or("");
            s.push_str(&format!("; newest: {when} {desc}"));
        }
        format!("{}.", s.trim_end())
    };
    if let Some(id) = st
        .get("pending")
        .and_then(|p| p.get("id"))
        .and_then(Value::as_str)
    {
        text.push_str(&format!("\nA restore to {id} runs at the next start."));
    }
    if !restore_helper_ok(st) {
        text.push('\n');
        text.push_str(RESTORE_NO_HELPER);
    }
    text
}

// ---------------------------------------------------------------------------
// Visual effects
// ---------------------------------------------------------------------------

/// Every Visual Effects row in Performance Options: `(key, label)`, in display order. Each one is a
/// real switch of the shell (window manager, taskbar, desktop, Explorer, theme or fonts).
pub const EFFECTS: &[(&str, &str)] = &[
    ("font_smoothing", "Smooth edges of screen fonts"),
    ("rounded_corners", "Rounded window corners"),
    ("window_physics", "Animate windows with Crisp Springs motion"),
    ("edge_snap", "Snap windows automatically when dragged to screen edges"),
    ("snap_assist", "Show Snap Assist to tile neighboring windows"),
    ("snap_bar", "Show top-edge Snap Layouts bar when dragging windows"),
    ("snap_layouts_hover", "Show Snap Layouts grid when hovering Maximize"),
    ("shift_zones", "Hold Shift while dragging for power layout zones"),
    ("snap_resize_adjacent", "Resize adjacent snapped windows together"),
    ("window_memory", "Remember last window position and size"),
    ("taskbar_previews", "Show live window preview thumbnails on taskbar hover"),
    ("thumbnails", "Show thumbnails instead of icons on the desktop"),
    ("folder_previews", "Show content previews on folder icons"),
    ("icon_shadows", "Use drop shadows for icon labels on the desktop"),
    ("modern_ui", "Modern Titanium Neon shell style"),
];

/// Corner radius written when "Rounded window corners" is switched on.
pub const ROUNDED_CORNER_LPX: i64 = 8;

/// Effects that are on under "Let NFUA OS choose what's best for my computer": crisp, low-latency
/// window handling without extra drawing.
const AUTO_ON: &[&str] = &[
    "edge_snap",
    "snap_assist",
    "shift_zones",
    "snap_resize_adjacent",
    "window_memory",
    "taskbar_previews",
    "thumbnails",
    "folder_previews",
    "icon_shadows",
];

/// Values of preset `idx` (0 = let NFUA OS choose, 1 = best appearance, 2 = best performance);
/// `None` for Custom.
pub fn effects_preset(idx: usize) -> Option<BTreeMap<String, bool>> {
    let on: fn(&str) -> bool = match idx {
        0 => |k| AUTO_ON.contains(&k),
        1 => |_| true,
        2 => |_| false,
        _ => return None,
    };
    Some(EFFECTS.iter().map(|&(k, _)| (k.to_string(), on(k))).collect())
}

/// Preset index (0-2) whose values are exactly `vals`, else 3 (Custom).
pub fn matching_preset(vals: &BTreeMap<String, bool>) -> usize {
    (0..3)
        .find(|&i| effects_preset(i).is_some_and(|p| p.iter().all(|(k, v)| vals.get(k) == Some(v))))
        .unwrap_or(3)
}

fn app_config_dir(app: &str) -> PathBuf {
    paths::config_dir(app).unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(app))
}

fn dir_override(var: &str, app: &str) -> PathBuf {
    env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| app_config_dir(app))
}

pub fn desktop_config_path() -> PathBuf {
    dir_override("NFUA_DESKTOP_CONFIG_DIR", "desktop").join("config.json")
}

pub fn taskbar_config_path() -> PathBuf {
    dir_override("NFUA_TASKBAR_CONFIG_DIR", "taskbar").join("config.json")
}

pub fn explorer_config_path() -> PathBuf {
    env::var_os("NFUA_EXPLORER_CONFIG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::xdg_base(XdgKind::Config).join("nfua").join("explorer").join("config.json"))
}

pub fn wm_config_path() -> PathBuf {
    app_config_dir("wm").join("config.json")
}

/// The window manager's frame-look files, first one wins per key: `frames/config.json`, the older
/// `frames/settings.json`, then `wm/config.json`.
pub fn frame_look_paths() -> [PathBuf; 3] {
    let frames = app_config_dir("frames");
    [frames.join("config.json"), frames.join("settings.json"), wm_config_path()]
}

type BoolEffectSpec = (&'static str, fn() -> PathBuf, &'static str, bool);

/// On/off switches stored as one JSON boolean: `(effect, file, dotted key, default)`.
const BOOL_EFFECTS: &[BoolEffectSpec] = &[
    ("edge_snap", wm_config_path, "edge_snap", true),
    ("snap_assist", wm_config_path, "snap_assist", true),
    ("snap_bar", wm_config_path, "snap_bar", false),
    ("snap_layouts_hover", wm_config_path, "snap_layouts_hover", false),
    ("shift_zones", wm_config_path, "shift_zones", true),
    ("snap_resize_adjacent", wm_config_path, "snap_resize_adjacent", true),
    ("window_memory", wm_config_path, "window_memory", true),
    ("taskbar_previews", taskbar_config_path, "tasks.previews", true),
    ("thumbnails", desktop_config_path, "thumbnails", true),
    ("folder_previews", explorer_config_path, "folder_previews", true),
    ("icon_shadows", desktop_config_path, "label.shadow", true),
];

fn as_int(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f.round() as i64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

/// `window_physics` as the window manager reads it: springs / elastic are motion, any other word is
/// off, `true` / `false` mean springs / off.
fn physics_on(v: &Value) -> Option<bool> {
    match v {
        Value::String(s) => Some(matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "springs" | "spring" | "crisp" | "crisp_springs" | "crisp-springs" | "elastic" | "elastic_physics"
                | "elastic-physics" | "bouncy"
        )),
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

fn frame_look_maps() -> Vec<Map<String, Value>> {
    frame_look_paths().iter().map(|p| config::read(p)).collect()
}

fn first_in<T>(maps: &[Map<String, Value>], key: &str, f: impl Fn(&Value) -> Option<T>) -> Option<T> {
    maps.iter().find_map(|m| m.get(key).and_then(&f))
}

fn corner_radius() -> i64 {
    first_in(&frame_look_maps(), "corner_radius", as_int).unwrap_or(0)
}

fn window_physics_on() -> bool {
    first_in(&frame_look_maps(), "window_physics", physics_on).unwrap_or(false)
}

/// Current state of every effect in [`EFFECTS`]. All of them are real switches, so every value is
/// `Some`.
pub fn effects() -> HashMap<String, Option<bool>> {
    let mut out = HashMap::new();
    out.insert("font_smoothing".into(), Some(theme::font_smoothing().is_smooth()));
    out.insert("rounded_corners".into(), Some(corner_radius() > 0));
    out.insert("window_physics".into(), Some(window_physics_on()));
    for &(k, file, key, default) in BOOL_EFFECTS {
        let m = config::read(&file());
        let v = config::get_in(&m, key).and_then(Value::as_bool).unwrap_or(default);
        out.insert(k.into(), Some(v));
    }
    out.insert(
        "modern_ui".into(),
        Some(theme::read_ui_style_from(&theme::theme_file()).is_modern()),
    );
    out
}

fn write_one(path: &Path, key: &str, v: Value) -> Result<(), String> {
    let mut map = Map::new();
    map.insert(key.into(), v);
    config::merge_write(path, &map, &[], true).map(|_| ())
}

fn set_one(k: &str, v: bool, live: bool) -> Result<(), String> {
    match k {
        "font_smoothing" => {
            theme::apply_font_smoothing_in(v, &theme::fonts_file(), &theme::fontconfig_file(), live)
        }
        "rounded_corners" => {
            // Keep a radius the user already picked; only 0 <-> 8 is switched here.
            if v == (corner_radius() > 0) {
                return Ok(());
            }
            let r = if v { ROUNDED_CORNER_LPX } else { 0 };
            write_one(&frame_look_paths()[0], "corner_radius", json!(r))
        }
        "window_physics" => {
            // Keep elastic motion when it is already on.
            if v == window_physics_on() {
                return Ok(());
            }
            let mode = if v { "springs" } else { "off" };
            // frames/config.json wins over wm/config.json and is what Settings & Personalize read;
            // always write it there (plus legacy frames/settings.json if it already has the key)
            // and keep wm/config.json in sync.
            let [frames, legacy, wm] = frame_look_paths();
            write_one(&frames, "window_physics", json!(mode))?;
            if config::read(&legacy).contains_key("window_physics") {
                write_one(&legacy, "window_physics", json!(mode))?;
            }
            write_one(&wm, "window_physics", json!(mode))
        }
        "modern_ui" => write_one(
            &theme::theme_file(),
            "ui_style",
            json!(if v { theme::UiStyle::Modern } else { theme::UiStyle::Classic }.as_str()),
        ),
        _ => match BOOL_EFFECTS.iter().find(|e| e.0 == k) {
            Some(&(_, file, key, _)) => write_one(&file(), key, json!(v)),
            None => Err(format!("unknown visual effect: {k}")),
        },
    }
}

/// Shell programs that must re-read their settings after `changes`.
pub fn effects_reload_targets(changes: &BTreeMap<String, bool>) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    let mut add = |d: &'static str| {
        if !out.contains(&d) {
            out.push(d);
        }
    };
    for k in changes.keys() {
        match k.as_str() {
            "rounded_corners" | "window_physics" | "edge_snap" | "snap_assist" | "snap_bar"
            | "snap_layouts_hover" | "shift_zones" | "snap_resize_adjacent" | "window_memory" => add("nfua-wm"),
            "taskbar_previews" => add("nfua-taskbar"),
            "thumbnails" | "icon_shadows" => add("nfua-desktop"),
            "modern_ui" => {
                add("nfua-wm");
                add("nfua-taskbar");
                add("nfua-desktop");
            }
            _ => {}
        }
    }
    out
}

/// Write `changes` (only keys whose value differs should be passed) and make the running shell show
/// them. Nothing is reloaded inside a test harness.
pub fn set_effects(changes: &BTreeMap<String, bool>) -> Vec<(String, Option<String>)> {
    set_effects_with(changes, !paths::in_test() && !sysbus::in_harness())
}

/// [`set_effects`]; `live` = merge the X font resources and ask the shell daemons to reload.
pub fn set_effects_with(changes: &BTreeMap<String, bool>, live: bool) -> Vec<(String, Option<String>)> {
    let results: Vec<(String, Option<String>)> =
        changes.iter().map(|(k, &v)| (k.clone(), set_one(k, v, live).err())).collect();
    if live {
        theme::reload_shell_daemons(&effects_reload_targets(changes));
    }
    results
}

// ---------------------------------------------------------------------------
// Remote access & streaming (NFUA Remote / SSH / xrdp)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NfuaRemoteState {
    pub installed: bool,
    pub binary: Option<String>,
    pub unit: String,
    pub unit_loaded: bool,
    pub active_state: String,
    pub unit_file_state: String,
    pub running: bool,
    pub running_via_service: bool,
    pub autostart: bool,
    pub socket_live: bool,
    pub launch_argv: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClassicRemoteState {
    pub installed: bool,
    pub state: String,
    pub unit: String,
    /// Socket-activation unit when loaded (SSH only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<String>,
    /// The service unit starts at boot (`UnitFileState` enabled / enabled-runtime).
    #[serde(default)]
    pub service_enabled: bool,
    /// The socket unit starts at boot (SSH only).
    #[serde(default)]
    pub socket_enabled: bool,
    /// The socket unit is listening now (SSH only).
    #[serde(default)]
    pub socket_active: bool,
}

/// `UnitFileState` values that start the unit at boot.
pub fn unit_file_enabled(state: &str) -> bool {
    matches!(state, "enabled" | "enabled-runtime")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemoteTools {
    pub installer: bool,
    pub firewall: bool,
    pub services: bool,
    /// The root package helper (`io.github.nfuaos.Install1`) can install packages from here.
    #[serde(default)]
    pub pkg_helper: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemoteState {
    pub nfua_remote: NfuaRemoteState,
    pub ssh: ClassicRemoteState,
    pub xrdp: ClassicRemoteState,
    #[serde(default)]
    pub ssh_port: crate::remote_ssh::SshPortState,
    pub tools: RemoteTools,
}

fn find_nfua_remote_in(dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        let p = dir.join(NFUA_REMOTE_BIN);
        if is_executable(&p) {
            return Some(p);
        }
    }
    None
}

/// Detect the native `nfua-remote` binary in standard NFUA OS locations or `$PATH`.
/// Honors `$NFUA_SYSPROP_TOOLS_DIR` and test-harness isolation.
pub fn find_nfua_remote() -> Option<PathBuf> {
    if let Ok(d) = env::var("NFUA_SYSPROP_TOOLS_DIR") {
        if !d.is_empty() {
            return find_nfua_remote_in(&[PathBuf::from(d)]);
        }
    }
    if sysbus::in_harness() {
        return None;
    }
    let candidates = [
        paths::home_dir().join(".local").join("bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/usr/libexec/nfua"),
    ];
    find_nfua_remote_in(&candidates).or_else(|| tool(NFUA_REMOTE_BIN))
}

fn nfua_remote_socket_paths_in(runtime_dir: &Path) -> [PathBuf; 2] {
    [
        runtime_dir.join("nfua-remote").join("host.sock"),
        runtime_dir.join("nfua-remote-host.sock"),
    ]
}

/// Candidate Unix IPC sockets exposed by a live `nfua-remote` host instance.
pub fn nfua_remote_socket_paths() -> Vec<PathBuf> {
    let Ok(dir) = env::var("XDG_RUNTIME_DIR") else {
        return Vec::new();
    };
    if dir.is_empty() {
        return Vec::new();
    }
    nfua_remote_socket_paths_in(Path::new(&dir)).into_iter().collect()
}

fn nfua_remote_socket_live_in(runtime_dir: &Path) -> bool {
    nfua_remote_socket_paths_in(runtime_dir)
        .iter()
        .any(|p| std::os::unix::net::UnixStream::connect(p).is_ok())
}

/// Returns true only when a live `nfua-remote` host is actively listening on its Unix IPC socket
/// (stale socket files on disk return `false`).
pub fn nfua_remote_socket_live() -> bool {
    if sysbus::in_harness() {
        return false;
    }
    let Ok(dir) = env::var("XDG_RUNTIME_DIR") else {
        return false;
    };
    if dir.is_empty() {
        return false;
    }
    nfua_remote_socket_live_in(Path::new(&dir))
}

fn stop_nfua_remote_via_socket() -> bool {
    if sysbus::in_harness() {
        return false;
    }
    use std::io::{Read, Write};
    use std::time::Duration;
    for p in nfua_remote_socket_paths() {
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&p) {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
            if stream.write_all(b"STOP\n").is_ok() {
                let _ = stream.flush();
                let mut buf = [0u8; 64];
                let _ = stream.read(&mut buf);
                return true;
            }
        }
    }
    false
}

/// True when a headless `nfua-remote --host` process owned by the current user is running.
/// Client-only `nfua-remote` GUI windows without `--host` do not match.
fn nfua_remote_host_proc_running() -> bool {
    if sysbus::in_harness() {
        return false;
    }
    let uid = unsafe { libc::getuid() };
    let Ok(rd) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in rd.flatten() {
        let fname = entry.file_name().to_string_lossy().into_owned();
        if !fname.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let base = entry.path();
        if let Ok(meta) = fs::metadata(&base) {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != uid {
                continue;
            }
        }
        let Ok(bytes) = fs::read(base.join("cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = bytes.split(|&b| b == 0).filter(|a| !a.is_empty()).collect();
        let Some(argv0) = args.first() else {
            continue;
        };
        let argv0_s = String::from_utf8_lossy(argv0);
        let exe_name = Path::new(argv0_s.as_ref())
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if exe_name == NFUA_REMOTE_BIN && args.iter().skip(1).any(|a| *a == b"--host") {
            return true;
        }
    }
    false
}

pub fn nfua_remote_unit_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("systemd")
        .join("user")
        .join(NFUA_REMOTE_UNIT)
}

/// Quote an executable path for a systemd `ExecStart=` line, refusing empty strings or line breaks.
pub fn systemd_exec_arg(arg: &str) -> Result<String, String> {
    if arg.trim().is_empty() || arg.contains(['\n', '\r', '\0']) {
        return Err("The host executable path is empty or contains a line break.".into());
    }
    let plain = arg.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | ':' | '=' | '@')
    });
    if plain {
        return Ok(arg.to_string());
    }
    let mut quoted = String::from("\"");
    for c in arg.chars() {
        match c {
            '"' | '\\' => {
                quoted.push('\\');
                quoted.push(c);
            }
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    Ok(quoted)
}

pub fn nfua_remote_unit_content(binary: &str) -> Result<String, String> {
    let exec = systemd_exec_arg(binary)?;
    Ok(format!(
        "[Unit]\n\
         Description=NFUA Remote Streaming Host\n\
         After=graphical-session.target network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec} --host\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    ))
}

pub fn ensure_nfua_remote_unit_at(path: &Path, binary: &str) -> Result<bool, String> {
    if path.is_file() {
        return Ok(false);
    }
    let content = nfua_remote_unit_content(binary)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = PathBuf::from(format!("{}.tmp.{}", path.display(), std::process::id()));
    fs::write(&tmp, content).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Ensure `~/.config/systemd/user/nfua-remote-host.service` exists, creating it atomically if missing.
/// Returns `Ok(true)` when a new unit file was written, or `Ok(false)` when it already existed.
pub fn ensure_nfua_remote_unit(binary: &str) -> Result<bool, String> {
    ensure_nfua_remote_unit_at(&nfua_remote_unit_path(), binary)
}

fn systemctl_user_query(subcmd: &str, unit: &str) -> Option<String> {
    if sysbus::in_harness() {
        return None;
    }
    let sc = tool("systemctl")?;
    let (_rc, out, _err) = run_cmd(&sc, &["--user", subcmd, unit]);
    let s = out.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn systemctl_user_run(args: &[&str]) -> Result<(), String> {
    if sysbus::in_harness() {
        return Err("Inside a test harness only the stand-in services may be changed.".into());
    }
    let sc = tool("systemctl").ok_or_else(|| "systemctl was not found.".to_string())?;
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push("--user");
    full.extend_from_slice(args);
    let (rc, out, err) = run_cmd(&sc, &full);
    if rc == 0 {
        return Ok(());
    }
    let msg = if !err.trim().is_empty() {
        err.trim().to_string()
    } else if !out.trim().is_empty() {
        out.trim().to_string()
    } else {
        format!("systemctl exited with code {rc}")
    };
    Err(msg)
}

pub fn set_nfua_remote_autostart(
    binary: &str,
    unit_loaded: bool,
    enable: bool,
) -> Result<(), String> {
    if enable {
        if !unit_loaded && ensure_nfua_remote_unit(binary)? {
            let _ = systemctl_user_run(&["daemon-reload"]);
        }
        systemctl_user_run(&["enable", NFUA_REMOTE_UNIT])
    } else {
        systemctl_user_run(&["disable", NFUA_REMOTE_UNIT])
    }
}

pub fn set_nfua_remote_running(
    binary: &str,
    unit_loaded: bool,
    running_via_service: bool,
    start: bool,
) -> Result<(), String> {
    if start {
        if !unit_loaded && ensure_nfua_remote_unit(binary)? {
            let _ = systemctl_user_run(&["daemon-reload"]);
        }
        systemctl_user_run(&["start", NFUA_REMOTE_UNIT])
    } else if running_via_service || unit_loaded || nfua_remote_unit_path().is_file() {
        let res = systemctl_user_run(&["stop", NFUA_REMOTE_UNIT]);
        if nfua_remote_socket_live() {
            let _ = stop_nfua_remote_via_socket();
        }
        res
    } else if nfua_remote_socket_live() {
        if stop_nfua_remote_via_socket() {
            Ok(())
        } else {
            Err("Could not stop NFUA Remote host.".into())
        }
    } else {
        systemctl_user_run(&["stop", NFUA_REMOTE_UNIT])
    }
}

fn unit_state(sd: &SystemdClient, names: &[&str]) -> (String, bool, String, String) {
    for &u in names {
        match sd.unit_props(u, &["Unit"]) {
            Ok(p) => {
                if sysbus::prop_str(&p, "LoadState") == "loaded" {
                    return (
                        u.to_string(),
                        true,
                        sysbus::prop_str(&p, "ActiveState"),
                        sysbus::prop_str(&p, "UnitFileState"),
                    );
                }
            }
            Err(e) if e.kind == "Refused" => {
                return (u.to_string(), false, String::new(), String::new());
            }
            Err(_) => continue,
        }
    }
    (names.first().copied().unwrap_or_default().to_string(), false, String::new(), String::new())
}

fn sys_bin_exists(path: &str) -> bool {
    if sysbus::in_harness() && sysbus::stand_in(false).is_none() {
        return false;
    }
    sysbus::real_path(path).exists()
}

/// SSH port 22/tcp as the firewall sees it, from its read-only `--list --json` listing.
/// Never runs inside a test harness (reports "unknown" there).
fn ssh_port_state() -> crate::remote_ssh::SshPortState {
    if sysbus::in_harness() {
        return Default::default();
    }
    let Some(fw) = tool("nfua-firewall") else {
        return Default::default();
    };
    let (rc, out, _) = run_cmd(&fw, &["--list", "--json"]);
    if rc != 0 {
        return Default::default();
    }
    serde_json::from_str::<Value>(&out)
        .map(|v| crate::remote_ssh::ssh_port_from_listing(&v))
        .unwrap_or_default()
}

/// The SSH server as systemd sees it now (also read again after an install).
pub fn ssh_remote_state() -> ClassicRemoteState {
    let s_sd = SystemdClient::new(false);
    let (ssh_u_name, ssh_u_loaded, ssh_u_active, ssh_u_file) = unit_state(&s_sd, &["ssh.service", "sshd.service"]);
    let (ssh_s_name, ssh_s_loaded, ssh_s_active, ssh_s_file) = unit_state(&s_sd, &["ssh.socket"]);
    let ssh_installed = ssh_u_loaded || ssh_s_loaded || sys_bin_exists("/usr/sbin/sshd");
    let ssh_state = if ssh_u_active == "active" || ssh_u_active == "activating" {
        "running"
    } else if ssh_s_active == "active" || ssh_s_active == "activating" {
        "listening"
    } else if ssh_installed {
        "stopped"
    } else {
        "not_installed"
    };
    let ssh_unit = if ssh_u_loaded {
        ssh_u_name
    } else if ssh_s_loaded {
        ssh_s_name
    } else {
        "ssh.service".into()
    };

    ClassicRemoteState {
        installed: ssh_installed,
        state: ssh_state.into(),
        unit: ssh_unit,
        socket: ssh_s_loaded.then(|| crate::remote_ssh::SSH_SOCKET.to_string()),
        service_enabled: ssh_u_loaded && unit_file_enabled(&ssh_u_file),
        socket_enabled: ssh_s_loaded && unit_file_enabled(&ssh_s_file),
        socket_active: ssh_s_loaded && matches!(ssh_s_active.as_str(), "active" | "activating"),
    }
}

pub fn remote() -> RemoteState {
    let nr_bin = find_nfua_remote();
    let u_sd = SystemdClient::new(true);
    let (_, mut nr_loaded, mut nr_active, mut nr_fstate) = unit_state(&u_sd, &[NFUA_REMOTE_UNIT]);
    if sysbus::stand_in(true).is_none() && !sysbus::in_harness() {
        if let Some(a) = systemctl_user_query("is-active", NFUA_REMOTE_UNIT) {
            nr_active = a;
        }
        if let Some(e) = systemctl_user_query("is-enabled", NFUA_REMOTE_UNIT) {
            nr_fstate = e;
        }
        if !nr_loaded
            && ((!nr_fstate.is_empty() && nr_fstate != "not-found")
                || nfua_remote_unit_path().is_file())
        {
            nr_loaded = true;
        }
    }
    let nr_installed = nr_bin.is_some();
    let nr_via_service = matches!(nr_active.as_str(), "active" | "activating");
    let nr_socket_live = nfua_remote_socket_live();
    let nr_proc_live = !nr_via_service && !nr_socket_live && nfua_remote_host_proc_running();
    let nr_running = nr_via_service || nr_socket_live || nr_proc_live;
    let nr_autostart = matches!(nr_fstate.as_str(), "enabled" | "enabled-runtime");
    let nr_launch = nr_bin
        .as_ref()
        .map(|b| vec![b.to_string_lossy().into_owned()]);

    let s_sd = SystemdClient::new(false);
    let ssh = ssh_remote_state();

    let (_, xrdp_loaded, xrdp_active, _) = unit_state(&s_sd, &["xrdp.service"]);
    let xrdp_installed = xrdp_loaded || sys_bin_exists("/usr/sbin/xrdp");
    let xrdp_state = if xrdp_active == "active" || xrdp_active == "activating" {
        "running"
    } else if xrdp_installed {
        "stopped"
    } else {
        "not_installed"
    };

    RemoteState {
        nfua_remote: NfuaRemoteState {
            installed: nr_installed,
            binary: nr_bin.map(|p| p.to_string_lossy().into_owned()),
            unit: NFUA_REMOTE_UNIT.into(),
            unit_loaded: nr_loaded,
            active_state: nr_active,
            unit_file_state: nr_fstate,
            running: nr_running,
            running_via_service: nr_via_service,
            autostart: nr_autostart,
            socket_live: nr_socket_live,
            launch_argv: nr_launch,
        },
        ssh,
        xrdp: ClassicRemoteState {
            installed: xrdp_installed,
            state: xrdp_state.into(),
            unit: "xrdp.service".into(),
            ..Default::default()
        },
        ssh_port: ssh_port_state(),
        tools: RemoteTools {
            installer: tool("nfua-install").is_some(),
            firewall: tool("nfua-firewall").is_some(),
            services: tool("nfua-services").is_some(),
            pkg_helper: sysbus::system_name_available(crate::ssh_install::BUS_NAME),
        },
    }
}

// ---------------------------------------------------------------------------
// `--list` JSON builder and human-readable printer (1:1 with run.py)
// ---------------------------------------------------------------------------

pub fn session_env() -> HashMap<String, String> {
    env::vars().collect()
}

pub fn build_listing(include_values: bool, import_all: bool) -> Value {
    let helper = HelperClient;
    let gate_reason = sysbus::gate();
    let c = computer();
    let (pretty_val, pretty_err) = pretty();

    let grub_vals = rules::effective_default_grub(
        &sysbus::real_path("/etc/default/grub"),
        &sysbus::real_path("/etc/default/grub.d"),
    );

    let (boot_val, osp_in_menu, osp_on_opt) = match helper.boot_state() {
        Ok(b) => {
            let entries: Vec<String> = b
                .get("entries")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter(|e| e.get("os").and_then(Value::as_bool).unwrap_or(false))
                        .filter_map(|e| e.get("path").and_then(Value::as_str).map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let osp_menu = b
                .get("os_prober")
                .and_then(|o| o.get("in_menu"))
                .cloned();
            let osp_on = b
                .get("os_prober")
                .and_then(|o| o.get("on"))
                .and_then(Value::as_bool);
            let bv = json!({
                "default": b.get("values").and_then(|v| v.get("GRUB_DEFAULT")),
                "default_entry": b.get("default_entry"),
                "os_prober": b.get("os_prober"),
                "values": b.get("values"),
                "menu_forced": b.get("menu_forced"),
                "overrides": b.get("overrides"),
                "entries": entries,
            });
            (bv, osp_menu, osp_on)
        }
        Err(e) => {
            let mut filtered = Map::new();
            for &k in rules::GRUB_KEYS {
                filtered.insert(
                    k.to_string(),
                    grub_vals
                        .get(k)
                        .map(|s| Value::String(s.clone()))
                        .unwrap_or(Value::Null),
                );
            }
            (
                json!({
                    "values": Value::Object(filtered),
                    "entries": Value::Null,
                    "note": format!("boot menu not readable without the helper ({})", e.kind),
                }),
                None,
                None,
            )
        }
    };

    let osp_setting = grub_vals.get("GRUB_DISABLE_OS_PROBER").cloned();
    let osp_on = osp_on_opt
        .or_else(|| rules::os_prober_on(osp_setting.as_deref(), None));
    let clock_val = match TimedatedClient.state() {
        Ok(clk) => json!({
            "local_rtc": clk.local_rtc,
            "ntp": clk.ntp,
            "timezone": clk.timezone,
        }),
        Err(e) => json!({ "error": e.kind }),
    };

    let env_map = session_env();
    let row_to_json = |r: &envd::EnvRow| -> Value {
        let mut m = Map::new();
        m.insert("name".into(), json!(r.name));
        m.insert("file".into(), if r.path.is_empty() { Value::Null } else { json!(r.path) });
        m.insert("editable".into(), json!(r.editable));
        m.insert("why".into(), if r.why.is_empty() { Value::Null } else { json!(r.why) });
        if include_values {
            let shown = rules::display_value(&r.name, &r.template);
            if shown != r.template {
                m.insert("hidden".into(), json!(true));
            }
            m.insert("value".into(), json!(shown));
        }
        Value::Object(m)
    };
    let urows: Vec<Value> = envd::user_rows(&env_map, None, envd::SYSTEM_DIRS)
        .iter()
        .map(row_to_json)
        .collect();
    let srows: Vec<Value> = envd::system_rows(
        &env_map,
        &sysbus::real_path(envd::ETC_ENVIRONMENT),
        envd::SYSTEM_DIRS,
    )
    .iter()
    .map(row_to_json)
    .collect();

    let imp = envd::signin_compute(&env_map, import_all, None);
    let backups_json: Vec<Value> = backup_rows()
        .into_iter()
        .map(|r| {
            json!({
                "title": r.title,
                "timer": r.timer,
                "service": r.service,
                "user": r.user,
                "on": r.on,
                "running": r.running,
                "result": r.result,
                "last_start": r.last_start,
                "next": r.next,
                "error": r.error,
            })
        })
        .collect();
    let sw = swaps();
    let sw_areas: Vec<Value> = sw
        .areas
        .iter()
        .map(|a| {
            json!({
                "name": a.name,
                "kind": a.kind,
                "size": a.size,
                "priority": a.priority,
            })
        })
        .collect();
    let mit = mitigations();
    let profs: Vec<Value> = profiles()
        .into_iter()
        .map(|p| {
            json!({
                "name": p.name,
                "home": p.home,
                "current": p.current,
            })
        })
        .collect();
    let rem = remote();

    json!({
        "helper": {
            "installed": helper.installed(),
            "current": sysbus::helper_copy_exists().map(|_| true),
        },
        "changes_allowed": gate_reason.is_none(),
        "gate": gate_reason,
        "computer": {
            "name": c.static_name,
            "running_name": c.kernel_name,
            "pending_restart": c.pending,
            "workgroup": c.workgroup,
            "description": pretty_val,
            "description_error": pretty_err,
            "old_name_in_hosts": c.tidy,
        },
        "boot": boot_val,
        "dual_boot": {
            "os_prober_setting": osp_setting,
            "os_prober_on": osp_on,
            "os_prober_installed": is_executable(Path::new("/usr/bin/os-prober")),
            "other_systems_in_menu": osp_in_menu,
            "clock": clock_val,
        },
        "user_variables": urows,
        "system_variables": srows,
        "signin_import": {
            "import_all": imp.import_all,
            "export": imp.export,
            "skipped": imp.skipped,
            "path_before": imp.path_before,
            "path_after": imp.path_after,
        },
        "backups": backups_json,
        "swap": {
            "total": sw.total,
            "areas": sw_areas,
            "sysctl": {
                "swappiness": sw.swappiness,
                "page-cluster": sw.page_cluster,
            },
        },
        "mitigations": {
            "current_boot": mit.current_boot,
            "current_label": mit.current_label,
            "next_boot": mit.next_boot,
            "next_label": mit.next_label,
            "pending_reboot": mit.pending_reboot,
            "managed_file": mit.managed_file,
            "managed_exists": mit.managed_exists,
            "external_off": mit.external_off,
            "summary": mit.summary,
        },
        "profiles": profs,
        "remote": rem,
    })
}

pub fn print_listing(d: &Value) {
    let c = &d["computer"];
    let pending = if c["pending_restart"].as_bool().unwrap_or(false) {
        format!(
            " (after the restart; running as {})",
            c["running_name"].as_str().unwrap_or("")
        )
    } else {
        String::new()
    };
    println!(
        "Computer name: {}{}   Workgroup: {}   Description: {}",
        c["name"].as_str().unwrap_or("-"),
        pending,
        c["workgroup"].as_str().unwrap_or("-"),
        c["description"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("-")
    );
    let b = &d["boot"];
    let bv = &b["values"];
    println!(
        "Boot: GRUB_DEFAULT={}  timeout={} style={} recovery={}",
        bv["GRUB_DEFAULT"].as_str().unwrap_or("None"),
        bv["GRUB_TIMEOUT"].as_str().unwrap_or("None"),
        bv["GRUB_TIMEOUT_STYLE"].as_str().unwrap_or("None"),
        bv["GRUB_RECORDFAIL_TIMEOUT"].as_str().unwrap_or("(30)")
    );
    if let Some(entries) = b["entries"].as_array() {
        for e in entries {
            if let Some(s) = e.as_str() {
                println!("  {s}");
            }
        }
    }
    let db = &d["dual_boot"];
    println!(
        "Other systems at startup (os-prober): {} (GRUB_DISABLE_OS_PROBER={})",
        if db["os_prober_on"].as_bool().unwrap_or(false) {
            "on"
        } else {
            "off"
        },
        db["os_prober_setting"]
            .as_str()
            .unwrap_or("(unset = auto)")
    );
    let clk = &db["clock"];
    if let Some(err) = clk.get("error").and_then(Value::as_str) {
        println!("Hardware clock: error {err}");
    } else {
        println!(
            "Hardware clock: {} ({}, network time {})",
            if clk["local_rtc"].as_bool().unwrap_or(false) {
                "local time"
            } else {
                "UTC"
            },
            clk["timezone"].as_str().unwrap_or("?"),
            if clk["ntp"].as_bool().unwrap_or(false) {
                "on"
            } else {
                "off"
            }
        );
    }
    for (title, key) in [
        ("User variables", "user_variables"),
        ("System variables", "system_variables"),
    ] {
        println!("{title}");
        if let Some(rows) = d[key].as_array() {
            for r in rows {
                let name = r["name"].as_str().unwrap_or("");
                let val_part = r
                    .get("value")
                    .and_then(Value::as_str)
                    .map(|v| format!("= {v}  "))
                    .unwrap_or_default();
                let src = r
                    .get("why")
                    .and_then(Value::as_str)
                    .or_else(|| r.get("file").and_then(Value::as_str))
                    .unwrap_or("");
                println!("  {name:<28} {val_part}{src}");
            }
        }
    }
    println!("Sign-in import: {}", d["signin_import"]);
    if let Some(bks) = d["backups"].as_array() {
        for r in bks {
            let st = match r["on"].as_bool() {
                Some(true) => "on",
                Some(false) => "off",
                None => r["error"].as_str().unwrap_or("unknown"),
            };
            println!("Backup: {}: {st}", r["title"].as_str().unwrap_or(""));
        }
    }
    let sw_total = d["swap"]["total"].as_u64().unwrap_or(0);
    let sw_cnt = d["swap"]["areas"].as_array().map_or(0, Vec::len);
    println!("Swap: {} MB in {} areas", sw_total / 1_048_576, sw_cnt);
    let mit = &d["mitigations"];
    println!(
        "CPU mitigations: current={}  next={}",
        mit["current_label"].as_str().unwrap_or("?"),
        mit["next_label"].as_str().unwrap_or("?")
    );
    let rem = &d["remote"];
    let nr = &rem["nfua_remote"];
    let nr_s = if nr["installed"].as_bool().unwrap_or(false) {
        if nr["running"].as_bool().unwrap_or(false) {
            if nr["running_via_service"].as_bool().unwrap_or(false) {
                "running (user service)"
            } else {
                "running"
            }
        } else {
            "stopped"
        }
    } else {
        "not installed"
    };
    println!(
        "Remote: NFUA Remote={}  SSH={}  xrdp={}  SSH port 22/tcp: firewall={} allowed={}",
        nr_s,
        rem["ssh"]["state"].as_str().unwrap_or("not_installed"),
        rem["xrdp"]["state"].as_str().unwrap_or("not_installed"),
        rem["ssh_port"]["firewall"].as_str().unwrap_or("unknown"),
        rem["ssh_port"]["allowed"].as_bool().unwrap_or(false)
    );
    println!("Helper: {}", d["helper"]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn nfua_remote_unit_generation_and_quoting_rules() {
        assert_eq!(systemd_exec_arg("/usr/bin/nfua-remote").unwrap(), "/usr/bin/nfua-remote");
        assert_eq!(
            systemd_exec_arg("/opt/my host/nfua-remote").unwrap(),
            "\"/opt/my host/nfua-remote\""
        );
        assert_eq!(
            systemd_exec_arg("/a\"b\\c").unwrap(),
            "\"/a\\\"b\\\\c\""
        );
        for bad in ["/usr/bin/x\nExecStart=/tmp/evil", "x\r", "", "   ", "a\0b"] {
            assert!(systemd_exec_arg(bad).is_err(), "{bad:?}");
            assert!(nfua_remote_unit_content(bad).is_err(), "{bad:?}");
        }

        let dir = env::temp_dir().join(format!("nfua-sysprop-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let unit_file = dir.join("systemd/user/nfua-remote-host.service");
        let created = ensure_nfua_remote_unit_at(&unit_file, "/usr/bin/nfua-remote").unwrap();
        assert!(created);
        let text = fs::read_to_string(&unit_file).unwrap();
        assert!(text.contains("ExecStart=/usr/bin/nfua-remote --host"));
        assert!(text.contains("WantedBy=default.target"));
        // Calling again leaves the existing unit untouched and reports false.
        fs::write(&unit_file, "# custom\n").unwrap();
        let created_again = ensure_nfua_remote_unit_at(&unit_file, "/usr/bin/other").unwrap();
        assert!(!created_again);
        assert_eq!(fs::read_to_string(&unit_file).unwrap(), "# custom\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nfua_remote_socket_live_detects_bound_listener_and_ignores_stale_file() {
        let dir = env::temp_dir().join(format!("nfua-sysprop-sock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("nfua-remote")).unwrap();

        assert!(!nfua_remote_socket_live_in(&dir));

        let sock1 = dir.join("nfua-remote-host.sock");
        let listener1 = std::os::unix::net::UnixListener::bind(&sock1).unwrap();
        assert!(nfua_remote_socket_live_in(&dir));
        drop(listener1);
        // Stale socket file left on disk must not count as running.
        assert!(sock1.exists());
        assert!(!nfua_remote_socket_live_in(&dir));

        let sock2 = dir.join("nfua-remote").join("host.sock");
        let listener2 = std::os::unix::net::UnixListener::bind(&sock2).unwrap();
        assert!(nfua_remote_socket_live_in(&dir));
        drop(listener2);
        assert!(!nfua_remote_socket_live_in(&dir));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_nfua_remote_in_detects_executable_only() {
        let dir = env::temp_dir().join(format!("nfua-sysprop-tools-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert!(find_nfua_remote_in(std::slice::from_ref(&dir)).is_none());
        let bin = dir.join("nfua-remote");
        fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(find_nfua_remote_in(std::slice::from_ref(&dir)).is_none());
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(find_nfua_remote_in(std::slice::from_ref(&dir)), Some(bin));

        let _ = fs::remove_dir_all(&dir);
    }

    /// Sandboxed `XDG_CONFIG_HOME` with every config override cleared; restored on drop.
    struct EffectsSandbox {
        dir: PathBuf,
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    static EFFECTS_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const SANDBOX_VARS: &[&str] = &[
        "XDG_CONFIG_HOME",
        "NFUA_SHELL_FONT_SMOOTHING",
        "NFUA_SHELL_FONTS_FILE",
        "NFUA_SHELL_THEME_FILE",
        "NFUA_SHELL_UI_STYLE",
        "NFUA_DESKTOP_CONFIG_DIR",
        "NFUA_TASKBAR_CONFIG_DIR",
        "NFUA_EXPLORER_CONFIG",
    ];

    impl EffectsSandbox {
        fn new(tag: &str) -> Self {
            let lock = EFFECTS_ENV.lock().unwrap_or_else(|e| e.into_inner());
            let dir = env::temp_dir().join(format!("nfua-sysprop-effects-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let saved = SANDBOX_VARS.iter().map(|&k| (k, env::var_os(k))).collect();
            for k in SANDBOX_VARS {
                env::remove_var(k);
            }
            env::set_var("XDG_CONFIG_HOME", &dir);
            Self { dir, saved, _lock: lock }
        }

        fn file(&self, rel: &str) -> PathBuf {
            self.dir.join(rel)
        }

        fn seed(&self, rel: &str, v: Value) {
            let p = self.file(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, v.to_string()).unwrap();
        }

        fn read(&self, rel: &str) -> Map<String, Value> {
            config::read(&self.file(rel))
        }
    }

    impl Drop for EffectsSandbox {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(v) => env::set_var(k, v),
                    None => env::remove_var(k),
                }
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn effect_map(pairs: &[(&str, bool)]) -> BTreeMap<String, bool> {
        pairs.iter().map(|&(k, v)| (k.to_string(), v)).collect()
    }

    fn current() -> BTreeMap<String, bool> {
        effects().into_iter().map(|(k, v)| (k, v.expect("every effect is a real switch"))).collect()
    }

    #[test]
    fn every_visual_effect_is_live_on_a_clean_system() {
        let _sb = EffectsSandbox::new("clean");
        let e = effects();
        assert_eq!(e.len(), 15);
        for &(k, _) in EFFECTS {
            assert!(matches!(e.get(k), Some(Some(_))), "{k} is greyed out");
        }
        // A clean system inherits `theme::DEFAULT_FONT_SMOOTHING`.
        let expect = effect_map(&[
            ("font_smoothing", nfua_common_rs::theme::DEFAULT_FONT_SMOOTHING.is_smooth()),
            ("rounded_corners", false),
            ("window_physics", false),
            ("edge_snap", true),
            ("snap_assist", true),
            ("snap_bar", false),
            ("snap_layouts_hover", false),
            ("shift_zones", true),
            ("snap_resize_adjacent", true),
            ("window_memory", true),
            ("taskbar_previews", true),
            ("thumbnails", true),
            ("folder_previews", true),
            ("icon_shadows", true),
            ("modern_ui", false),
        ]);
        assert_eq!(current(), expect);
        // Labels are unique and EFFECTS lists every key exactly once.
        let keys: HashSet<&str> = EFFECTS.iter().map(|e| e.0).collect();
        assert_eq!(keys.len(), EFFECTS.len());
    }

    #[test]
    fn set_effects_round_trips_and_keeps_sibling_keys() {
        let sb = EffectsSandbox::new("roundtrip");
        sb.seed("nfua/wm/config.json", json!({"focus_mode": "sloppy", "workspaces": 6}));
        sb.seed("nfua/frames/config.json", json!({"button_side": "left"}));
        sb.seed("nfua/taskbar/config.json", json!({"tasks": {"labels": "never"}, "style": "modern"}));
        sb.seed("nfua/desktop/config.json", json!({"label": {"color": "#ffffff"}, "icon_size": 48}));
        sb.seed("nfua/explorer/config.json", json!({"view": "details"}));
        sb.seed("nfua/shell/theme.json", json!({"accent": "#00ffcc", "shell": "dark"}));
        sb.seed("nfua/shell/fonts.json", json!({"ui_size": 10, "smoothing": "off"}));

        let flipped: BTreeMap<String, bool> = current().into_iter().map(|(k, v)| (k, !v)).collect();
        let res = set_effects_with(&flipped, false);
        assert!(res.iter().all(|(_, e)| e.is_none()), "{res:?}");
        assert_eq!(current(), flipped);

        let wm = sb.read("nfua/wm/config.json");
        assert_eq!(wm["window_physics"], json!("springs"));
        assert_eq!(wm["snap_bar"], json!(true));
        assert_eq!(wm["snap_layouts_hover"], json!(true));
        assert_eq!(wm["edge_snap"], json!(false));
        assert_eq!(wm["focus_mode"], json!("sloppy"));
        assert_eq!(wm["workspaces"], json!(6));
        let fr = sb.read("nfua/frames/config.json");
        assert_eq!(fr["corner_radius"], json!(8));
        assert_eq!(fr["window_physics"], json!("springs"));
        assert_eq!(fr["button_side"], json!("left"));
        let tb = sb.read("nfua/taskbar/config.json");
        assert_eq!(tb["tasks"]["previews"], json!(false));
        assert_eq!(tb["tasks"]["labels"], json!("never"));
        assert_eq!(tb["style"], json!("modern"));
        let dk = sb.read("nfua/desktop/config.json");
        assert_eq!(dk["thumbnails"], json!(false));
        assert_eq!(dk["label"]["shadow"], json!(false));
        assert_eq!(dk["label"]["color"], json!("#ffffff"));
        assert_eq!(dk["icon_size"], json!(48));
        let ex = sb.read("nfua/explorer/config.json");
        assert_eq!(ex["folder_previews"], json!(false));
        assert_eq!(ex["view"], json!("details"));
        let th = sb.read("nfua/shell/theme.json");
        assert_eq!(th["ui_style"], json!("modern"));
        assert_eq!(th["accent"], json!("#00ffcc"));
        let fo = sb.read("nfua/shell/fonts.json");
        assert_eq!(fo["smoothing"], json!("on"));
        assert_eq!(fo["ui_size"], json!(10));
        let fc = fs::read_to_string(sb.file("fontconfig/fonts.conf")).unwrap();
        assert!(fc.contains(r#"name="antialias"><bool>true</bool>"#));

        // And back again.
        let back: BTreeMap<String, bool> = flipped.iter().map(|(k, &v)| (k.clone(), !v)).collect();
        assert!(set_effects_with(&back, false).iter().all(|(_, e)| e.is_none()));
        assert_eq!(current(), back);
        assert_eq!(sb.read("nfua/frames/config.json")["corner_radius"], json!(0));
        assert_eq!(sb.read("nfua/frames/config.json")["window_physics"], json!("off"));
        assert_eq!(sb.read("nfua/wm/config.json")["window_physics"], json!("off"));
        assert_eq!(sb.read("nfua/shell/theme.json")["ui_style"], json!("classic"));
        assert_eq!(sb.read("nfua/shell/fonts.json")["smoothing"], json!("off"));
        assert!(fs::read_to_string(sb.file("fontconfig/fonts.conf")).unwrap().contains(r#"name="antialias"><bool>false</bool>"#));
        assert_eq!(sb.read("nfua/taskbar/config.json")["tasks"]["previews"], json!(true));
        assert_eq!(sb.read("nfua/explorer/config.json")["folder_previews"], json!(true));
    }

    #[test]
    fn corners_and_motion_keep_user_choices_and_frames_precedence() {
        let sb = EffectsSandbox::new("frames");
        // A radius the user picked and elastic motion both count as on and are left alone.
        sb.seed("nfua/frames/config.json", json!({"corner_radius": 12}));
        sb.seed("nfua/wm/config.json", json!({"window_physics": "elastic"}));
        assert_eq!(effects()["rounded_corners"], Some(true));
        assert_eq!(effects()["window_physics"], Some(true));
        set_effects_with(&effect_map(&[("rounded_corners", true), ("window_physics", true)]), false);
        assert_eq!(sb.read("nfua/frames/config.json")["corner_radius"], json!(12));
        assert_eq!(sb.read("nfua/wm/config.json")["window_physics"], json!("elastic"));

        // frames/config.json wins over wm/config.json: an "off" there is what the WM uses ...
        sb.seed("nfua/frames/config.json", json!({"window_physics": "off", "corner_radius": "0"}));
        assert_eq!(effects()["window_physics"], Some(false));
        assert_eq!(effects()["rounded_corners"], Some(false));
        // ... so turning motion on switches it there too and it is never shadowed.
        set_effects_with(&effect_map(&[("window_physics", true), ("rounded_corners", true)]), false);
        assert_eq!(sb.read("nfua/frames/config.json")["window_physics"], json!("springs"));
        assert_eq!(sb.read("nfua/wm/config.json")["window_physics"], json!("springs"));
        assert_eq!(sb.read("nfua/frames/config.json")["corner_radius"], json!(8));
        assert_eq!(effects()["window_physics"], Some(true));
        set_effects_with(&effect_map(&[("window_physics", false)]), false);
        assert_eq!(sb.read("nfua/frames/config.json")["window_physics"], json!("off"));
        assert_eq!(effects()["window_physics"], Some(false));

        assert!(set_effects_with(&effect_map(&[("drag_contents", true)]), false)[0].1.is_some());
    }

    #[test]
    fn visual_effect_presets_match_their_maps() {
        let auto = effect_map(&[
            ("window_physics", false),
            ("edge_snap", true),
            ("snap_assist", true),
            ("shift_zones", true),
            ("snap_resize_adjacent", true),
            ("window_memory", true),
            ("taskbar_previews", true),
            ("thumbnails", true),
            ("folder_previews", true),
            ("icon_shadows", true),
            ("font_smoothing", false),
            ("rounded_corners", false),
            ("snap_bar", false),
            ("snap_layouts_hover", false),
            ("modern_ui", false),
        ]);
        assert_eq!(effects_preset(0).unwrap(), auto);
        let all = |v: bool| -> BTreeMap<String, bool> { EFFECTS.iter().map(|&(k, _)| (k.to_string(), v)).collect() };
        assert_eq!(effects_preset(1).unwrap(), all(true));
        assert_eq!(effects_preset(2).unwrap(), all(false));
        assert_eq!(effects_preset(3), None);
        for i in 0..3 {
            assert_eq!(matching_preset(&effects_preset(i).unwrap()), i);
        }
        let mut custom = auto.clone();
        custom.insert("snap_bar".into(), true);
        assert_eq!(matching_preset(&custom), 3);
        assert_eq!(matching_preset(&BTreeMap::new()), 3);
    }

    #[test]
    fn effect_changes_reload_only_the_programs_that_show_them() {
        assert_eq!(effects_reload_targets(&effect_map(&[("snap_bar", true)])), vec!["nfua-wm"]);
        assert_eq!(effects_reload_targets(&effect_map(&[("taskbar_previews", false)])), vec!["nfua-taskbar"]);
        assert_eq!(
            effects_reload_targets(&effect_map(&[("icon_shadows", true), ("thumbnails", false)])),
            vec!["nfua-desktop"]
        );
        assert_eq!(
            effects_reload_targets(&effect_map(&[("modern_ui", true)])),
            vec!["nfua-wm", "nfua-taskbar", "nfua-desktop"]
        );
        assert!(effects_reload_targets(&effect_map(&[("folder_previews", true), ("font_smoothing", true)])).is_empty());
    }
}
