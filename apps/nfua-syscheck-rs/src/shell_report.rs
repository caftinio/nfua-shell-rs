//! Tab 5: Shell Integrity (`nfua-shell --doctor`, failed units, crashes) & Privacy-Scrubbed Support Export.

use crate::audio_net::AudioNetScan;
use crate::gpu_display::GpuDisplayScan;
use crate::hw_audit::HwAuditScan;
use crate::processes::{ActionResult, ProcessScan};
use crate::storage_mem::StorageMemScan;
use crate::{eac, esports_grade, privacy, safety, sysroot};
use nfua_common_rs::paths::{self, XdgKind};
use serde::Serialize;
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn which_path(bin: &str) -> Option<PathBuf> {
    let path_env = env::var("PATH").unwrap_or_default();
    for dir in path_env.split(':') {
        if dir.is_empty() {
            continue;
        }
        let cand = Path::new(dir).join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn find_nfua_shell() -> Option<PathBuf> {
    which_path("nfua-shell")
}

fn match_resident_issue(s: &str) -> Option<String> {
    let (left, right) = s.split_once(':')?;
    let name = left.trim();
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return None;
    }
    let rhs = right.trim_start();
    let is_issue = rhs.starts_with("stopped")
        || rhs.starts_with("unknown")
        || rhs.starts_with("part not running");
    if is_issue {
        Some(name.to_string())
    } else {
        None
    }
}

pub fn extract_stopped_residents_from_checks(checks: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for c in checks {
        let Some(obj) = c.as_object() else {
            continue;
        };
        if obj.get("check").and_then(Value::as_str) == Some("every resident app is running")
            && !obj.get("ok").and_then(Value::as_bool).unwrap_or(false)
        {
            let detail = obj.get("detail").and_then(Value::as_str).unwrap_or("");
            for part in detail.split("; ") {
                if let Some(name) = match_resident_issue(part.trim()) {
                    if !out.contains(&name) {
                        out.push(name);
                    }
                }
            }
        }
    }
    out
}

pub fn extract_stopped_residents_from_lines(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for ln in lines {
        let mut s = ln.trim();
        if let Some(rest) = s.strip_prefix("- ") {
            s = rest.trim();
        }
        if let Some(name) = match_resident_issue(s) {
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorResult {
    pub ran: bool,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returncode: Option<i32>,
    pub summary: String,
    pub lines: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
    pub stopped_residents: Vec<String>,
}

pub fn run_doctor() -> DoctorResult {
    let allow_doc = env::var("NFUA_SYSCHECK_ALLOW_DOCTOR")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if sysroot::is_mocked() || (paths::in_test() && !allow_doc) {
        return DoctorResult {
            ran: false,
            ok: true,
            returncode: None,
            summary: "Skipped in test environment.".into(),
            lines: Vec::new(),
            problems: Vec::new(),
            stopped_residents: Vec::new(),
        };
    }
    let Some(exe) = find_nfua_shell() else {
        return DoctorResult {
            ran: false,
            ok: false,
            returncode: None,
            summary: "nfua-shell not found.".into(),
            lines: Vec::new(),
            problems: Vec::new(),
            stopped_residents: Vec::new(),
        };
    };

    match Command::new(&exe).args(["--doctor", "--json"]).output() {
        Ok(out) => {
            let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let rc = out.status.code().unwrap_or(1);
            if raw.starts_with('[') {
                if let Ok(Value::Array(checks)) = serde_json::from_str::<Value>(&raw) {
                    let mut lines = Vec::new();
                    let mut bad = Vec::new();
                    for c in &checks {
                        let Some(obj) = c.as_object() else {
                            continue;
                        };
                        if obj.get("skipped").and_then(Value::as_bool).unwrap_or(false) {
                            continue;
                        }
                        let word = if obj.get("unknown").and_then(Value::as_bool).unwrap_or(false) {
                            "UNKNOWN"
                        } else if obj.get("known").and_then(Value::as_bool).unwrap_or(false) {
                            "KNOWN"
                        } else if obj.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                            "OK"
                        } else {
                            "PROBLEM"
                        };
                        let chk = obj.get("check").and_then(Value::as_str).unwrap_or("");
                        let det = obj.get("detail").and_then(Value::as_str).unwrap_or("");
                        let line = format!("{word:<8} {chk}: {det}");
                        lines.push(line.clone());
                        if !obj.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                            bad.push(line);
                        }
                    }
                    let stopped = extract_stopped_residents_from_checks(&checks);
                    let ok = rc == 0 && bad.is_empty();
                    let summary = if ok {
                        "All shell checks OK".into()
                    } else {
                        format!("{} issue(s) reported", bad.len().max(1))
                    };
                    lines.truncate(80);
                    bad.truncate(20);
                    return DoctorResult {
                        ran: true,
                        ok,
                        returncode: Some(rc),
                        summary,
                        lines,
                        problems: bad,
                        stopped_residents: stopped,
                    };
                }
            }
            // Fallback to plain `--doctor`
            if let Ok(o2) = Command::new(&exe).arg("--doctor").output() {
                let rc2 = o2.status.code().unwrap_or(1);
                let txt = String::from_utf8_lossy(&o2.stdout);
                let mut lines: Vec<String> = txt
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(str::to_string)
                    .collect();
                let mut bad: Vec<String> = lines
                    .iter()
                    .filter(|l| l.contains("PROBLEM") || l.contains("FAIL") || l.contains("DOWN"))
                    .cloned()
                    .collect();
                let stopped = extract_stopped_residents_from_lines(&lines);
                let ok = rc2 == 0 && bad.is_empty();
                let summary = if ok {
                    "All shell checks OK".into()
                } else {
                    format!("{} issue(s) reported", bad.len().max(1))
                };
                lines.truncate(80);
                bad.truncate(20);
                return DoctorResult {
                    ran: true,
                    ok,
                    returncode: Some(rc2),
                    summary,
                    lines,
                    problems: bad,
                    stopped_residents: stopped,
                };
            }
            DoctorResult {
                ran: false,
                ok: false,
                returncode: Some(rc),
                summary: "nfua-shell --doctor failed.".into(),
                lines: Vec::new(),
                problems: Vec::new(),
                stopped_residents: Vec::new(),
            }
        }
        Err(e) => DoctorResult {
            ran: false,
            ok: false,
            returncode: None,
            summary: format!("nfua-shell --doctor failed: {e}"),
            lines: Vec::new(),
            problems: Vec::new(),
            stopped_residents: Vec::new(),
        },
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FailedUnits {
    pub user: Vec<String>,
    pub system: Vec<String>,
}

pub fn failed_units() -> FailedUnits {
    if sysroot::is_mocked() || which_path("systemctl").is_none() {
        return FailedUnits {
            user: Vec::new(),
            system: Vec::new(),
        };
    }
    let collect = |args: &[&str]| -> Vec<String> {
        Command::new("systemctl")
            .args(args)
            .output()
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter_map(|l| l.split_whitespace().next().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    FailedUnits {
        user: collect(&["--user", "--failed", "--no-legend", "--plain"]),
        system: collect(&["--failed", "--no-legend", "--plain"]),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CrashEntry {
    pub app: String,
    pub last: String,
    pub count: usize,
}

pub fn recent_crashes(limit: usize) -> Vec<CrashEntry> {
    let cache_base = paths::xdg_base(XdgKind::Cache).join("nfua");
    let Ok(rd) = fs::read_dir(&cache_base) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    let mut entries = Vec::new();
    for d in dirs {
        let log_path = d.join("crash.log");
        if !log_path.is_file() {
            continue;
        }
        let app_name = d
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if let Ok(txt) = fs::read_to_string(&log_path) {
            let headers: Vec<&str> = txt.lines().filter(|l| l.starts_with("[20")).collect();
            if let Some(&last) = headers.last() {
                entries.push(CrashEntry {
                    app: app_name,
                    last: last.to_string(),
                    count: headers.len(),
                });
            }
        }
    }
    entries.truncate(limit);
    entries
}

pub fn restart_shell_service(target: &str) -> ActionResult {
    if let Some(why) = safety::gate(false) {
        return ActionResult {
            ok: false,
            refused: true,
            message: why,
        };
    }
    let t = target.trim();
    if t.is_empty() {
        return ActionResult {
            ok: false,
            refused: false,
            message: "No service selected.".into(),
        };
    }
    if t.starts_with('-') || t.contains('\0') {
        return ActionResult {
            ok: false,
            refused: true,
            message: "Invalid service name.".into(),
        };
    }
    if t.ends_with(".service") {
        return match Command::new("systemctl")
            .args(["--user", "restart", "--", t])
            .output()
        {
            Ok(o) if o.status.success() => ActionResult {
                ok: true,
                refused: false,
                message: format!("Restarted user unit {t}."),
            },
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                ActionResult {
                    ok: false,
                    refused: false,
                    message: if err.is_empty() {
                        "Restart failed.".into()
                    } else {
                        err
                    },
                }
            }
            Err(e) => ActionResult {
                ok: false,
                refused: false,
                message: format!("Restart failed: {e}"),
            },
        };
    }
    let Some(exe) = find_nfua_shell() else {
        return ActionResult {
            ok: false,
            refused: false,
            message: "nfua-shell not found.".into(),
        };
    };
    match Command::new(exe).args(["--restart", t]).output() {
        Ok(o) if o.status.success() => ActionResult {
            ok: true,
            refused: false,
            message: format!("Restarted {t}."),
        },
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            let out = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let msg = if !err.is_empty() {
                err
            } else if !out.is_empty() {
                out
            } else {
                "Restart failed.".into()
            };
            ActionResult {
                ok: false,
                refused: false,
                message: msg,
            }
        }
        Err(e) => ActionResult {
            ok: false,
            refused: false,
            message: format!("Restart failed: {e}"),
        },
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ShellScan {
    pub doctor: DoctorResult,
    pub failed_units: FailedUnits,
    pub crashes: Vec<CrashEntry>,
    pub ok: bool,
}

pub fn scan() -> ShellScan {
    let doc = run_doctor();
    let units = failed_units();
    let crashes = recent_crashes(15);
    let ok = doc.ok && units.user.is_empty() && units.system.is_empty();
    ShellScan {
        doctor: doc,
        failed_units: units,
        crashes,
        ok,
    }
}

#[derive(Debug, Default, Clone)]
pub struct FullReportData {
    pub processes: Option<ProcessScan>,
    pub hw_audit: Option<HwAuditScan>,
    pub eac: Option<eac::EacScan>,
    pub esports_grade: Option<esports_grade::EsportsGradeReport>,
    pub gpu_display: Option<GpuDisplayScan>,
    pub audio_net: Option<AudioNetScan>,
    pub storage_mem: Option<StorageMemScan>,
    pub shell: Option<ShellScan>,
}

impl FullReportData {
    pub fn has_any(&self) -> bool {
        self.processes.is_some()
            || self.hw_audit.is_some()
            || self.eac.is_some()
            || self.esports_grade.is_some()
            || self.gpu_display.is_some()
            || self.audio_net.is_some()
            || self.storage_mem.is_some()
            || self.shell.is_some()
    }
}

/// Build complete multi-tab text Support Report and scrub every personal/secret identifier.
pub fn build_support_report(data: &FullReportData) -> String {
    let mut lines = vec!["=== NFUA OS System Check Support Report ===".to_string()];

    lines.push("\n[1. Processes & Gaming Hardware]".into());
    if let Some(ref proc) = data.processes {
        lines.push(format!("Stuck hidden GPU processes: {}", proc.stuck_gpu.len()));
        for p in &proc.stuck_gpu {
            lines.push(format!(
                "  - {} (pid={}, idle={}m, reasons={})",
                p.name,
                p.pid,
                p.idle_min,
                p.reasons.join("; ")
            ));
        }
        lines.push(format!("Orphaned game/Wine helpers: {}", proc.orphans.len()));
    } else {
        lines.push("Stuck hidden GPU processes: 0".into());
        lines.push("Orphaned game/Wine helpers: 0".into());
    }
    if let Some(ref hw) = data.hw_audit {
        for u in &hw.usb_peripherals {
            let iss = if u.issues.is_empty() {
                "clean".to_string()
            } else {
                u.issues.join(", ")
            };
            lines.push(format!(
                "  USB: {} ({}) -> {} [{}]",
                u.name, u.role, u.controller_label, iss
            ));
        }
        for pcie in &hw.pcie_devices {
            lines.push(format!(
                "  PCIe {} ({}): current {} / max {} - {}",
                pcie.dev_type, pcie.driver, pcie.current, pcie.max, pcie.note
            ));
        }
    }

    if let Some(ref eg) = data.esports_grade {
        lines.push(String::new());
        lines.extend(esports_grade::text_lines(eg));
    }

    if let Some(ref e) = data.eac {
        lines.extend(eac::text_lines(e));
    }

    lines.push("\n[2. Graphics, Display & Video]".into());
    if let Some(ref gd) = data.gpu_display {
        let comp = match gd.compositor_on {
            Some(true) => "True",
            Some(false) => "False",
            None => "None",
        };
        lines.push(format!(
            "Driver family: {} | Hybrid: {} | Vulkan ICDs: {} | 32-bit libs: {} | Compositor: {} | Scale: {}",
            gd.driver_family,
            if gd.hybrid_dual_gpu { "True" } else { "False" },
            gd.vulkan_icds.len(),
            if gd.has_32bit_libs { "True" } else { "False" },
            comp,
            gd.shell_scale
        ));
        for conn in &gd.display_links.connectors {
            lines.push(format!(
                "  Display {}: {} ({}) | {} | {} | Cable: {}",
                conn.connector, conn.mode, conn.link, conn.dsc_state, conn.monitor, conn.cable_health
            ));
        }
        for err in &gd.vram.errors {
            lines.push(format!("  VRAM Error: {err}"));
        }
    }

    lines.push("\n[3. Audio & Network]".into());
    if let Some(ref an) = data.audio_net {
        let svcs: Vec<String> = an
            .audio
            .services
            .iter()
            .map(|(k, v)| format!("'{k}': '{v}'"))
            .collect();
        lines.push(format!(
            "Audio sink: {} | Dummy Output: {} | Services: {{{}}}",
            an.audio.default_sink,
            if an.audio.dummy_output { "True" } else { "False" },
            svcs.join(", ")
        ));
        let bt_extra = if an.bluetooth.issues.is_empty() {
            String::new()
        } else {
            format!(" | Issues: {}", an.bluetooth.issues.join("; "))
        };
        lines.push(format!(
            "Bluetooth ok={}{}",
            if an.bluetooth.ok { "True" } else { "False" },
            bt_extra
        ));
        lines.push(format!(
            "Network link_ok={} router_ok={} dns_ok={} stuck_vpn={}",
            if an.network.link_ok { "True" } else { "False" },
            if an.network.router_ok { "True" } else { "False" },
            if an.network.dns_ok { "True" } else { "False" },
            if an.network.stuck_vpn_dns {
                "True"
            } else {
                "False"
            }
        ));
    }

    lines.push("\n[4. Storage, Memory & Packages]".into());
    if let Some(ref sm) = data.storage_mem {
        if let Some(ref rf) = sm.storage.root {
            lines.push(format!(
                "  /: {:.2} GB free ({:.1}% used)",
                rf.free_gb, rf.used_pct
            ));
        }
        if let Some(ref ef) = sm.storage.efi {
            lines.push(format!(
                "  /boot/efi: {} MB free ({:.1}% used)",
                ef.free_mb, ef.used_pct
            ));
        }
        lines.push(format!(
            "  TRIM timer: {} | NTFS ro: {}",
            sm.storage.trim_timer,
            sm.storage.ntfs_ro.len()
        ));
        lines.push(format!(
            "  RAM: {} MB total, {} MB free | Channel: {} | EDAC CE/UE: {}/{} | OOM: {}",
            sm.ram.total_mb,
            sm.ram.available_mb.unwrap_or(0),
            sm.ram.dmi.channel_mode,
            sm.ram.edac_ce,
            sm.ram.edac_ue,
            sm.ram.oom_kills
        ));
        lines.push(format!(
            "  Packages OK: {}",
            if sm.packages.ok { "True" } else { "False" }
        ));
    }

    lines.push("\n[5. Shell Integrity]".into());
    if let Some(ref sh) = data.shell {
        lines.push(format!("Doctor: {}", sh.doctor.summary));
        lines.push(format!(
            "Failed units: user={:?} system={:?}",
            sh.failed_units.user, sh.failed_units.system
        ));
        for cr in &sh.crashes {
            lines.push(format!(
                "  Crash log {}: {} entries ({})",
                cr.app, cr.count, cr.last
            ));
        }
    }

    format!("{}\n", privacy::scrub(&lines.join("\n"), &[]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_shell_service_rejects_option_injection() {
        let res = restart_shell_service("--root=/tmp/evil.service");
        assert!(!res.ok);
        assert!(res.refused);
    }
}
