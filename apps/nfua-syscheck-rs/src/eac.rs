//! Tab 1 (part C): Read-only 8-point Anti-Cheat Readiness (Kernel & Boot Security) checklist.
//!
//! Every gate is a plain sysfs/procfs/devfs read below a root directory, so tests run against a
//! fake tree. `mokutil` is spawned only on a real UEFI system whose `SecureBoot` variable is unreadable.

use crate::sysroot;
use serde::Serialize;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

pub const TITLE: &str = "Anti-Cheat Readiness (Kernel & Boot Security)";
pub const GATE_COUNT: usize = 8;
pub const KEXEC_PARAM: &str = "sysctl.kernel.kexec_load_disabled=1";
/// Boot parameters the game launcher's anti-cheat readiness check looks for in `/proc/cmdline`.
pub const BOOT_PARAMS: [&str; 4] = [
    "lockdown=integrity",
    KEXEC_PARAM,
    "iommu.passthrough=0",
    "intel_iommu=on",
];
/// Always writes all four: the file is replaced, so it must not depend on what is missing today.
pub const BOOT_PARAMS_FIX_COMMAND: &str = "echo 'GRUB_CMDLINE_LINUX=\"$GRUB_CMDLINE_LINUX lockdown=integrity sysctl.kernel.kexec_load_disabled=1 iommu.passthrough=0 intel_iommu=on\"' | sudo tee /etc/default/grub.d/99-nfua-eac.cfg && sudo update-grub";

const FIX_SECURE_BOOT: &str = "Enable UEFI Secure Boot in the firmware setup (UEFI / Standard mode, not CSM / Legacy).";
const FIX_TPM: &str =
    "Enable AMD fTPM / Intel PTT (TPM 2.0) under BIOS → Security → Trusted Computing.";
const FIX_MEASURED: &str = "Requires UEFI Secure Boot + TPM 2.0 enabled.";
const FIX_LOCKDOWN: &str =
    "Automatically enabled when booting a signed kernel under UEFI Secure Boot.";
const FIX_BPF: &str = "Boot an Ubuntu 26.04+ / NFUA OS kernel with BPF LSM enabled.";
const FIX_IOMMU: &str =
    "Enable AMD-Vi / Intel VT-d (IOMMU) in BIOS and remove iommu=pt from kernel cmdline.";
const FIX_KEXEC: &str = "Add sysctl.kernel.kexec_load_disabled=1 to the kernel boot parameters, run sudo update-grub, and reboot.";
/// Exact undo for [`BOOT_PARAMS_FIX_COMMAND`]: removes the file it writes and rebuilds the boot menu.
pub const BOOT_PARAMS_UNDO_COMMAND: &str =
    "sudo rm -f /etc/default/grub.d/99-nfua-eac.cfg && sudo update-grub";
/// `/proc/sys/kernel/tainted` bit 12: an out-of-tree module was loaded.
pub const TAINT_OOT_MODULE: u64 = 4096;
/// `/proc/sys/kernel/tainted` bit 13: an unsigned module was loaded.
pub const TAINT_UNSIGNED_MODULE: u64 = 8192;
const FIX_BOOT_PARAMS: &str = "Copy the fix command, run it in a terminal, and reboot. It adds lockdown=integrity, sysctl.kernel.kexec_load_disabled=1, iommu.passthrough=0 and intel_iommu=on (AMD processors ignore the last one). Lockdown only loads signed kernel modules, so make sure your graphics driver is signed first.";

#[derive(Debug, Clone, Serialize)]
pub struct EacGate {
    pub id: &'static str,
    pub title: &'static str,
    /// `ok`, `warn` (could not be determined) or `fail`.
    pub severity: &'static str,
    pub detail: String,
    /// Plain-English fix; empty when the gate passes.
    pub fix: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix_command: Option<&'static str>,
    /// Red warning shown next to the fix (e.g. lockdown with an out-of-tree GPU driver loaded).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Copyable command that reverts `fix_command`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo_command: Option<&'static str>,
}

impl EacGate {
    pub fn ok(&self) -> bool {
        self.severity == "ok"
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct EacScan {
    pub ready: bool,
    pub passed: usize,
    pub total: usize,
    pub summary: String,
    pub gates: Vec<EacGate>,
    /// Module / taint / BTF / Setup Mode facts behind the warnings.
    pub kernel: KernelFacts,
    pub elapsed_ms: f64,
}

impl EacScan {
    /// Copyable fix command of the first failing gate that has one.
    pub fn fix_command(&self) -> Option<&'static str> {
        self.gates.iter().find_map(|g| g.fix_command)
    }

    /// Red warning attached to the gate that offers the fix command, if any.
    pub fn fix_warning(&self) -> Option<&str> {
        self.gates
            .iter()
            .find(|g| g.fix_command.is_some())
            .and_then(|g| g.warning.as_deref())
    }
}

/// A gate verdict before it gets its id, title and fix text.
type Verdict = (&'static str, String);

fn pass(detail: impl Into<String>) -> Verdict {
    ("ok", detail.into())
}

fn fail(detail: impl Into<String>) -> Verdict {
    ("fail", detail.into())
}

/// A missing file fails the gate; any other read error leaves it undetermined.
fn read_error(what: &str, kind: ErrorKind) -> Verdict {
    if kind == ErrorKind::NotFound {
        fail(format!("{what} is not available."))
    } else {
        ("warn", format!("{what} could not be read ({kind})."))
    }
}

fn at(root: &Path, abs_path: &str) -> PathBuf {
    root.join(abs_path.trim_start_matches('/'))
}

fn read(root: &Path, abs_path: &str) -> Result<String, ErrorKind> {
    fs::read(at(root, abs_path))
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .map_err(|e| e.kind())
}

/// Last byte of the `SecureBoot-<guid>` variable (4 attribute bytes + 1 value byte).
fn secure_boot_var(root: &Path) -> Option<u8> {
    let dir = fs::read_dir(at(root, "/sys/firmware/efi/efivars")).ok()?;
    dir.flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("SecureBoot-"))
        .find_map(|e| fs::read(e.path()).ok()?.last().copied())
}

/// Last byte of the `MokSBStateRT-<guid>` variable: non-zero means shim disabled Secure Boot validation.
fn mok_sb_validation_disabled(root: &Path) -> bool {
    let Ok(dir) = fs::read_dir(at(root, "/sys/firmware/efi/efivars")) else {
        return false;
    };
    dir.flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("MokSBStateRT-"))
        .find_map(|e| fs::read(e.path()).ok()?.get(4).copied())
        .is_some_and(|b| b != 0)
}

/// Parse `mokutil --sb-state`; `None` when the output states neither.
/// Checks `"validation is disabled"` BEFORE `"secureboot enabled"` because mokutil prints both
/// lines when shim validation is disabled.
fn parse_mokutil(text: &str) -> Option<bool> {
    let low = text.to_ascii_lowercase();
    if low.contains("validation is disabled")
        || low.contains("secureboot disabled")
        || low.contains("doesn't support secure boot")
    {
        Some(false)
    } else if low.contains("secureboot enabled") {
        Some(true)
    } else {
        None
    }
}

fn mokutil_state() -> Option<bool> {
    let out = Command::new("mokutil")
        .arg("--sb-state")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = [out.stdout, out.stderr].concat();
    parse_mokutil(&String::from_utf8_lossy(&text))
}

/// Last byte of the `SetupMode-<guid>` variable: 1 = no Platform Key enrolled.
fn setup_mode_var(root: &Path) -> Option<bool> {
    let dir = fs::read_dir(at(root, "/sys/firmware/efi/efivars")).ok()?;
    dir.flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("SetupMode-"))
        .find_map(|e| fs::read(e.path()).ok()?.last().map(|b| *b == 1))
}

fn check_secure_boot(root: &Path, allow_tools: bool) -> Verdict {
    if let Some(value) = secure_boot_var(root) {
        if setup_mode_var(root) == Some(true) {
            return fail("Secure Boot is not enforcing: the firmware is in Setup Mode (no platform key enrolled). Restore the factory keys in the firmware setup.");
        }
        if mok_sb_validation_disabled(root) {
            return fail("Secure Boot validation is disabled in shim (MokSBStateRT=1).");
        }
        return if value == 1 {
            pass("Secure Boot is enabled.")
        } else {
            fail("Secure Boot is turned off.")
        };
    }
    if !at(root, "/sys/firmware/efi").is_dir() {
        return fail("The system was started in legacy BIOS mode, not UEFI.");
    }
    match allow_tools.then(mokutil_state).flatten() {
        Some(true) => pass("Secure Boot is enabled (reported by mokutil)."),
        Some(false) => fail("Secure Boot is turned off (reported by mokutil)."),
        None => ("warn", "The Secure Boot state could not be read.".into()),
    }
}

fn check_tpm(root: &Path) -> Verdict {
    let Some(node) = ["/dev/tpmrm0", "/dev/tpm0"]
        .into_iter()
        .find(|d| at(root, d).exists())
    else {
        return fail("No TPM device found.");
    };
    match read(root, "/sys/class/tpm/tpm0/tpm_version_major") {
        Ok(v) if v == "2" => pass(format!("TPM 2.0 is active ({node}).")),
        Ok(v) => fail(format!("TPM version {v} found; version 2 is required.")),
        Err(kind) => read_error("The TPM version", kind),
    }
}

fn check_measured_boot(root: &Path) -> Verdict {
    match read(root, "/sys/class/tpm/tpm0/pcr-sha256/0") {
        Ok(v) if v.is_empty() => fail("The SHA-256 PCR 0 value is empty."),
        // PCR 0 starts at zero and changes with the first firmware measurement.
        Ok(v) if v.bytes().all(|b| b == b'0') => {
            fail("SHA-256 PCR 0 is all zeros: the firmware measured nothing.")
        }
        Ok(_) => pass("SHA-256 PCR measurements are present."),
        Err(kind) => read_error("The SHA-256 PCR bank", kind),
    }
}

fn check_lockdown(root: &Path) -> Verdict {
    match read(root, "/sys/kernel/security/lockdown") {
        Ok(v) if v.contains("[integrity]") => pass("Lockdown mode: integrity."),
        Ok(v) if v.contains("[confidentiality]") => pass("Lockdown mode: confidentiality."),
        Ok(_) => fail("Kernel lockdown is off."),
        Err(kind) => read_error("The kernel lockdown state", kind),
    }
}

fn check_bpf_lsm(root: &Path) -> Verdict {
    match read(root, "/sys/kernel/security/lsm") {
        Ok(v) if v.split(',').any(|t| t.trim() == "bpf") => {
            if at(root, "/sys/kernel/btf/vmlinux").exists() {
                pass("The BPF LSM is active and kernel BTF type data is present.")
            } else {
                (
                    "warn",
                    "The BPF LSM is active, but /sys/kernel/btf/vmlinux is missing, so BPF security programs may not load.".into(),
                )
            }
        }
        Ok(_) => fail("The BPF LSM is not in the active LSM list."),
        Err(kind) => read_error("The active LSM list", kind),
    }
}

/// Boot parameters that turn the IOMMU off or into passthrough mode.
fn iommu_blockers(cmdline: &str) -> Vec<&str> {
    cmdline
        .split_whitespace()
        .filter(|tok| match tok.split_once('=') {
            Some(("iommu" | "amd_iommu" | "intel_iommu", vals)) => {
                vals.split(',').any(|v| matches!(v, "pt" | "off"))
            }
            Some(("iommu.passthrough", v)) => v == "1",
            _ => false,
        })
        .collect()
}

fn check_iommu(root: &Path, cmdline: &Result<String, ErrorKind>) -> Verdict {
    let units = fs::read_dir(at(root, "/sys/class/iommu"))
        .map(|rd| rd.flatten().count())
        .unwrap_or(0);
    let cmdline = match cmdline {
        Ok(c) => c,
        Err(kind) => return read_error("The kernel command line", *kind),
    };
    let blockers = iommu_blockers(cmdline);
    if !blockers.is_empty() {
        fail(format!("Boot parameter found: {}.", blockers.join(", ")))
    } else if units == 0 {
        fail("No active IOMMU found.")
    } else {
        pass(format!("{units} IOMMU unit(s) active, no passthrough parameter."))
    }
}

/// CPU vendor from `/proc/cpuinfo` (`vendor_id`), which decides the IOMMU boot parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuVendor {
    Amd,
    Intel,
    Other,
}

/// Pure parser for `/proc/cpuinfo` text.
pub fn cpu_vendor(cpuinfo: &str) -> CpuVendor {
    let vendor = cpuinfo.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k.trim() == "vendor_id").then(|| v.trim())
    });
    match vendor {
        Some("AuthenticAMD" | "HygonGenuine") => CpuVendor::Amd,
        Some("GenuineIntel") => CpuVendor::Intel,
        _ => CpuVendor::Other,
    }
}

/// The [`BOOT_PARAMS`] this CPU needs: AMD skips `intel_iommu=on` (AMD-Vi is on by default and
/// ignores it; `iommu.passthrough=0` covers both). Intel / unknown keep the full list.
pub fn required_boot_params(vendor: CpuVendor) -> Vec<&'static str> {
    BOOT_PARAMS
        .into_iter()
        .filter(|p| vendor != CpuVendor::Amd || !p.starts_with("intel_iommu="))
        .collect()
}

/// Required boot parameters for `vendor` that are not on the kernel command line.
fn missing_boot_params(cmdline: &str, vendor: CpuVendor) -> Vec<&'static str> {
    required_boot_params(vendor)
        .into_iter()
        .filter(|p| !cmdline.split_whitespace().any(|t| t == *p))
        .collect()
}

fn check_kexec(root: &Path) -> Verdict {
    match read(root, "/proc/sys/kernel/kexec_load_disabled") {
        Ok(v) if v == "1" => pass("Loading another kernel with kexec is disabled."),
        Ok(_) => fail("kexec is still enabled."),
        Err(kind) => read_error("The kexec_load_disabled setting", kind),
    }
}

fn check_boot_params(cmdline: &Result<String, ErrorKind>, vendor: CpuVendor) -> Verdict {
    let required = required_boot_params(vendor);
    let missing = match cmdline {
        Ok(c) => missing_boot_params(c, vendor),
        Err(kind) => return read_error("The kernel command line", *kind),
    };
    if missing.is_empty() {
        pass(format!("All {} present: {}.", required.len(), required.join(", ")))
    } else {
        fail(format!(
            "{} of {} missing: {}.",
            missing.len(),
            required.len(),
            missing.join(", ")
        ))
    }
}

/// One `/proc/modules` entry that is out-of-tree (`O`) and/or unsigned (`E`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaintedModule {
    pub name: String,
    pub out_of_tree: bool,
    pub unsigned: bool,
    /// A graphics driver (e.g. a DKMS-built proprietary GPU module).
    pub gpu: bool,
}

/// Read-only kernel facts that decide whether the lockdown fix is safe.
#[derive(Debug, Clone, Default, Serialize)]
pub struct KernelFacts {
    pub tainted_modules: Vec<TaintedModule>,
    /// `/proc/sys/kernel/tainted`; `None` when unreadable.
    pub taint: Option<u64>,
    pub btf_vmlinux: bool,
    /// EFI `SetupMode`; `None` on BIOS systems or when unreadable.
    pub setup_mode: Option<bool>,
}

impl KernelFacts {
    pub fn gpu_modules(&self) -> Vec<&str> {
        self.tainted_modules
            .iter()
            .filter(|m| m.gpu)
            .map(|m| m.name.as_str())
            .collect()
    }

    /// Taint bit 4096 set, or any module flagged `O`.
    pub fn has_out_of_tree(&self) -> bool {
        self.taint.is_some_and(|t| t & TAINT_OOT_MODULE != 0)
            || self.tainted_modules.iter().any(|m| m.out_of_tree)
    }
}

fn is_gpu_module(name: &str) -> bool {
    name.starts_with("nvidia")
        || matches!(name, "amdgpu" | "radeon" | "i915" | "xe" | "nouveau" | "fglrx")
}

/// Pure parser for `/proc/modules`: entries whose trailing taint flags contain `O` or `E`.
/// Line format: `name size refcount deps state address [(flags)]`.
pub fn parse_tainted_modules(text: &str) -> Vec<TaintedModule> {
    text.lines()
        .filter_map(|line| {
            let mut tokens = line.split_whitespace();
            let name = tokens.next()?;
            let flags = tokens
                .last()
                .filter(|t| t.len() > 2 && t.starts_with('(') && t.ends_with(')'))?;
            let flags = &flags[1..flags.len() - 1];
            let out_of_tree = flags.contains('O');
            let unsigned = flags.contains('E');
            (out_of_tree || unsigned).then(|| TaintedModule {
                name: name.to_string(),
                out_of_tree,
                unsigned,
                gpu: is_gpu_module(name),
            })
        })
        .collect()
}

/// Parse `/proc/sys/kernel/tainted`.
pub fn parse_taint(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

pub fn kernel_facts(root: &Path) -> KernelFacts {
    KernelFacts {
        tainted_modules: read(root, "/proc/modules")
            .map(|t| parse_tainted_modules(&t))
            .unwrap_or_default(),
        taint: read(root, "/proc/sys/kernel/tainted").ok().and_then(|t| parse_taint(&t)),
        btf_vmlinux: at(root, "/sys/kernel/btf/vmlinux").exists(),
        setup_mode: setup_mode_var(root),
    }
}

/// Red warning for the `lockdown=integrity` fix when out-of-tree / unsigned modules are loaded.
/// Lockdown refuses modules that are not signed with a key the kernel trusts, so a DKMS GPU
/// driver without an enrolled signing key would stop loading after the reboot.
pub fn lockdown_warning(facts: &KernelFacts) -> Option<String> {
    let gpu = facts.gpu_modules();
    let undo = format!("To undo the fix: {BOOT_PARAMS_UNDO_COMMAND} — then reboot.");
    if !gpu.is_empty() {
        return Some(format!(
            "WARNING: out-of-tree graphics driver loaded ({}). lockdown=integrity only loads signed modules: unless this driver is signed with a key enrolled in Secure Boot (MOK), the next boot may fall back to a black screen or a basic display. {undo}",
            gpu.join(", ")
        ));
    }
    let unsigned = facts.taint.is_some_and(|t| t & TAINT_UNSIGNED_MODULE != 0)
        || facts.tainted_modules.iter().any(|m| m.unsigned);
    if facts.has_out_of_tree() || unsigned {
        let names: Vec<&str> = facts.tainted_modules.iter().map(|m| m.name.as_str()).collect();
        let which = if names.is_empty() {
            "kernel taint flags 4096 / 8192".to_string()
        } else {
            names.join(", ")
        };
        return Some(format!(
            "WARNING: out-of-tree or unsigned kernel modules are loaded ({which}). lockdown=integrity refuses modules that are not signed with an enrolled key, so they may stop loading. {undo}"
        ));
    }
    None
}

/// Run all gates against the live system, or the fake root when one is set.
pub fn scan() -> EacScan {
    let root = sysroot::root();
    if root.is_empty() {
        scan_root(Path::new("/"), true)
    } else {
        scan_root(Path::new(&root), false)
    }
}

/// `allow_tools` permits the `mokutil` fallback, which always reports the real machine.
pub fn scan_root(root: &Path, allow_tools: bool) -> EacScan {
    let t0 = Instant::now();
    let cmdline = read(root, "/proc/cmdline");
    let vendor = read(root, "/proc/cpuinfo").map_or(CpuVendor::Other, |c| cpu_vendor(&c));
    let gate = |id, title, (severity, detail): Verdict, fix: &'static str| EacGate {
        id,
        title,
        severity,
        detail,
        fix: if severity == "ok" { "" } else { fix },
        fix_command: None,
        warning: None,
        undo_command: None,
    };
    let mut gates = vec![
        gate(
            "secure_boot",
            "UEFI Secure Boot",
            check_secure_boot(root, allow_tools),
            FIX_SECURE_BOOT,
        ),
        gate("tpm2", "TPM 2.0 Device", check_tpm(root), FIX_TPM),
        gate(
            "measured_boot",
            "Measured Boot (SHA-256 PCRs)",
            check_measured_boot(root),
            FIX_MEASURED,
        ),
        gate(
            "kernel_lockdown",
            "Kernel Lockdown",
            check_lockdown(root),
            FIX_LOCKDOWN,
        ),
        gate(
            "bpf_lsm",
            "BPF Linux Security Module",
            check_bpf_lsm(root),
            FIX_BPF,
        ),
        gate(
            "iommu",
            "IOMMU Enabled (No Passthrough)",
            check_iommu(root, &cmdline),
            FIX_IOMMU,
        ),
        gate(
            "kexec_disabled",
            "kexec Disabled at Boot",
            check_kexec(root),
            FIX_KEXEC,
        ),
        gate(
            "boot_params",
            "Kernel Boot Parameters",
            check_boot_params(&cmdline, vendor),
            FIX_BOOT_PARAMS,
        ),
    ];
    // Only offered when a parameter is really missing, not when /proc/cmdline is unreadable.
    let kernel = kernel_facts(root);
    if let Some(params) = gates.last_mut() {
        if params.severity == "fail" && cmdline.is_ok() {
            params.fix_command = Some(BOOT_PARAMS_FIX_COMMAND);
            params.undo_command = Some(BOOT_PARAMS_UNDO_COMMAND);
            // The risk only exists while lockdown=integrity is still to be added.
            let adds_lockdown = cmdline
                .as_ref()
                .is_ok_and(|c| !c.split_whitespace().any(|t| t == "lockdown=integrity"));
            if adds_lockdown {
                params.warning = lockdown_warning(&kernel);
            }
        }
    }

    let total = gates.len();
    let passed = gates.iter().filter(|g| g.ok()).count();
    let summary = match total - passed {
        0 => format!("{passed}/{total} Ready"),
        1 => format!("{passed}/{total} — 1 item needs attention"),
        n => format!("{passed}/{total} — {n} items need attention"),
    };
    EacScan {
        ready: passed == total,
        passed,
        total,
        summary,
        gates,
        kernel,
        elapsed_ms: (t0.elapsed().as_secs_f64() * 100_000.0).round() / 100.0,
    }
}

/// Plain-text checklist for `--eac` and the Support Report.
pub fn text_lines(scan: &EacScan) -> Vec<String> {
    let mut lines = vec![format!("{TITLE}: {}", scan.summary)];
    for g in &scan.gates {
        lines.push(format!(
            "  [{:<4}] {}: {}",
            g.severity.to_ascii_uppercase(),
            g.title,
            g.detail
        ));
        if !g.fix.is_empty() {
            lines.push(format!("         Fix: {}", g.fix));
        }
        if let Some(cmd) = g.fix_command {
            lines.push(format!("         Command: {cmd}"));
        }
        if let Some(w) = &g.warning {
            lines.push(format!("         {w}"));
        }
        if let Some(cmd) = g.undo_command {
            lines.push(format!("         Undo: {cmd}"));
        }
    }
    lines
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const SB_VAR: &str =
        "/sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c";
    const PCR0: &str = "/sys/class/tpm/tpm0/pcr-sha256/0";

    pub(crate) struct FakeRoot(pub PathBuf);

    impl FakeRoot {
        /// A machine that passes all gates.
        pub(crate) fn green() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "nfua-rust-lab-eac-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            let r = Self(dir);
            r.write(SB_VAR, &[6, 0, 0, 0, 1]);
            // Vendor variable with a similar name that must never be picked up.
            r.write(
                "/sys/firmware/efi/efivars/SecureBootSetup-7b59104a-c00d-4158-87ff-f04d6396a915",
                &[6, 0, 0, 0, 0],
            );
            r.write("/dev/tpmrm0", b"");
            r.write("/sys/class/tpm/tpm0/tpm_version_major", b"2\n");
            r.write(PCR0, b"3D458CFE55CC03EA1F443F1562BEEC8DF51C75E14A9FCF9A7234A13F198E7969\n");
            r.write(
                "/sys/kernel/security/lockdown",
                b"none [integrity] confidentiality\n",
            );
            r.write(
                "/sys/kernel/security/lsm",
                b"lockdown,capability,landlock,yama,apparmor,bpf,ima,evm",
            );
            r.write("/sys/class/iommu/ivhd0/uevent", b"");
            r.write("/proc/sys/kernel/kexec_load_disabled", b"1\n");
            r.write("/sys/kernel/btf/vmlinux", b"");
            r.write("/proc/sys/kernel/tainted", b"0\n");
            r.write(
                "/proc/modules",
                b"snd_hda_intel 61440 3 - Live 0x0000000000000000\nkvm 1404928 1 kvm_amd, Live 0x0000000000000000\n",
            );
            r.cmdline(&format!("quiet splash {}", BOOT_PARAMS.join(" ")));
            r
        }
        pub(crate) fn write(&self, rel: &str, data: &[u8]) {
            let p = at(&self.0, rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, data).unwrap();
        }
        fn remove(&self, rel: &str) {
            let p = at(&self.0, rel);
            if p.is_dir() {
                fs::remove_dir_all(p).unwrap();
            } else {
                fs::remove_file(p).unwrap();
            }
        }
        pub(crate) fn cmdline(&self, args: &str) {
            self.write(
                "/proc/cmdline",
                format!("BOOT_IMAGE=/boot/vmlinuz root=/dev/sda2 ro {args}\n").as_bytes(),
            );
        }
        fn scan(&self) -> EacScan {
            scan_root(&self.0, false)
        }
        fn not_ok(&self) -> Vec<(&'static str, &'static str)> {
            let s = self.scan();
            assert_eq!(s.ready, s.passed == GATE_COUNT);
            s.gates
                .iter()
                .filter(|g| !g.ok())
                .map(|g| (g.id, g.severity))
                .collect()
        }
    }

    impl Drop for FakeRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn amd_does_not_need_intel_iommu_but_intel_does() {
        let amd = "processor\t: 0\nvendor_id\t: AuthenticAMD\ncpu family\t: 25\n";
        let intel = "processor\t: 0\nvendor_id\t: GenuineIntel\n";
        assert_eq!(cpu_vendor(amd), CpuVendor::Amd);
        assert_eq!(cpu_vendor(intel), CpuVendor::Intel);
        assert_eq!(cpu_vendor(""), CpuVendor::Other);
        assert!(!required_boot_params(CpuVendor::Amd).contains(&"intel_iommu=on"));
        assert!(required_boot_params(CpuVendor::Intel).contains(&"intel_iommu=on"));
        assert_eq!(required_boot_params(CpuVendor::Other), BOOT_PARAMS.to_vec());

        let without_intel = "quiet lockdown=integrity sysctl.kernel.kexec_load_disabled=1 iommu.passthrough=0";
        assert!(missing_boot_params(without_intel, CpuVendor::Amd).is_empty());
        assert_eq!(missing_boot_params(without_intel, CpuVendor::Intel), vec!["intel_iommu=on"]);

        // Same through the fake root: AMD passes, Intel fails only on intel_iommu=on.
        let r = FakeRoot::green();
        r.cmdline(without_intel);
        r.write("/proc/cpuinfo", amd.as_bytes());
        assert!(r.not_ok().is_empty(), "{:?}", r.not_ok());
        r.write("/proc/cpuinfo", intel.as_bytes());
        assert_eq!(r.not_ok(), vec![("boot_params", "fail")]);
        let s = r.scan();
        let g = s.gates.iter().find(|g| g.id == "boot_params").unwrap();
        assert!(g.detail.contains("1 of 4 missing: intel_iommu=on"), "{}", g.detail);
    }

    #[test]
    fn all_gates_green() {
        let r = FakeRoot::green();
        let s = r.scan();
        assert!(s.ready, "{:?}", s.gates);
        assert_eq!((s.passed, s.total), (8, GATE_COUNT));
        assert_eq!(s.summary, "8/8 Ready");
        assert!(s.gates.iter().all(|g| g.fix.is_empty()));
        assert!(s.fix_command().is_none());
    }

    #[test]
    fn missing_tpm_and_secure_boot_off() {
        let r = FakeRoot::green();
        r.write(SB_VAR, &[6, 0, 0, 0, 0]);
        r.remove("/dev/tpmrm0");
        r.remove("/sys/class/tpm/tpm0");
        r.write(
            "/sys/kernel/security/lockdown",
            b"[none] integrity confidentiality\n",
        );
        assert_eq!(
            r.not_ok(),
            [
                ("secure_boot", "fail"),
                ("tpm2", "fail"),
                ("measured_boot", "fail"),
                ("kernel_lockdown", "fail"),
            ]
        );
        let s = r.scan();
        assert_eq!(s.summary, "4/8 — 4 items need attention");
        assert_eq!(s.gates[0].fix, FIX_SECURE_BOOT);
        assert_eq!(s.gates[1].fix, FIX_TPM);
    }

    #[test]
    fn secure_boot_without_variable() {
        let r = FakeRoot::green();
        r.remove(SB_VAR);
        assert_eq!(r.not_ok(), [("secure_boot", "warn")]);
        r.remove("/sys/firmware/efi");
        assert_eq!(r.not_ok(), [("secure_boot", "fail")]);
        assert!(r.scan().gates[0].detail.contains("legacy BIOS"));

        assert_eq!(parse_mokutil("SecureBoot enabled\n"), Some(true));
        assert_eq!(
            parse_mokutil("SecureBoot disabled\nPlatform is in Setup Mode\n"),
            Some(false)
        );
        assert_eq!(
            parse_mokutil("This system doesn't support Secure Boot"),
            Some(false)
        );
        assert_eq!(parse_mokutil(""), None);
    }

    #[test]
    fn tpm_version_and_device_fallback() {
        let r = FakeRoot::green();
        r.remove("/dev/tpmrm0");
        r.write("/dev/tpm0", b"");
        assert!(r.not_ok().is_empty());
        r.write("/sys/class/tpm/tpm0/tpm_version_major", b"1\n");
        assert_eq!(r.not_ok(), [("tpm2", "fail")]);
    }

    #[test]
    fn measured_boot_needs_a_real_pcr_value() {
        let r = FakeRoot::green();
        r.write(PCR0, b"\n");
        assert_eq!(r.not_ok(), [("measured_boot", "fail")]);
        r.write(PCR0, "0".repeat(64).as_bytes());
        assert_eq!(r.not_ok(), [("measured_boot", "fail")]);
    }

    #[test]
    fn lockdown_modes_and_bpf_token() {
        let r = FakeRoot::green();
        r.write(
            "/sys/kernel/security/lockdown",
            b"none integrity [confidentiality]\n",
        );
        assert!(r.not_ok().is_empty());
        // Only the exact list entry counts.
        r.write("/sys/kernel/security/lsm", b"lockdown,bpfilter,apparmor");
        assert_eq!(r.not_ok(), [("bpf_lsm", "fail")]);
    }

    #[test]
    fn iommu_passthrough_trap() {
        let r = FakeRoot::green();
        for bad in [
            "iommu=pt",
            "iommu=off",
            "amd_iommu=off",
            "intel_iommu=on,pt",
            "iommu.passthrough=1",
        ] {
            r.cmdline(&format!("{} {bad}", BOOT_PARAMS.join(" ")));
            assert_eq!(r.not_ok(), [("iommu", "fail")], "{bad}");
            assert!(r.scan().gates[5].detail.contains(bad));
        }
        r.cmdline(&format!("amd_iommu=on iommu=force {}", BOOT_PARAMS.join(" ")));
        assert!(r.not_ok().is_empty());
        r.remove("/sys/class/iommu/ivhd0");
        assert_eq!(r.not_ok(), [("iommu", "fail")]);
    }

    #[test]
    fn kexec_enabled_fails_although_the_parameter_is_set() {
        let r = FakeRoot::green();
        r.write("/proc/sys/kernel/kexec_load_disabled", b"0\n");
        assert_eq!(r.not_ok(), [("kexec_disabled", "fail")]);
        let s = r.scan();
        assert_eq!(s.gates[6].fix, FIX_KEXEC);
        // Adding the parameters again would not help.
        assert!(s.fix_command().is_none());
        assert_eq!(s.summary, "7/8 — 1 item needs attention");
    }

    #[test]
    fn every_boot_parameter_is_required() {
        let r = FakeRoot::green();
        for skip in BOOT_PARAMS {
            let rest: Vec<&str> = BOOT_PARAMS.into_iter().filter(|p| *p != skip).collect();
            r.cmdline(&rest.join(" "));
            assert_eq!(r.not_ok(), [("boot_params", "fail")], "{skip}");
            let s = r.scan();
            assert_eq!(s.gates[7].detail, format!("1 of 4 missing: {skip}."));
            assert_eq!(s.fix_command(), Some(BOOT_PARAMS_FIX_COMMAND));
            assert!(BOOT_PARAMS_FIX_COMMAND.contains(skip));
            assert!(FIX_BOOT_PARAMS.contains(skip));

            // Neither a longer value nor a longer name is the parameter.
            r.cmdline(&format!("{} {skip}0 x{skip}", rest.join(" ")));
            assert_eq!(r.not_ok(), [("boot_params", "fail")], "{skip}");
        }
        r.cmdline("quiet splash");
        assert!(r.scan().gates[7].detail.starts_with("4 of 4 missing: lockdown=integrity, "));
    }

    #[test]
    fn missing_cmdline_offers_no_fix_command() {
        let r = FakeRoot::green();
        r.remove("/proc/cmdline");
        assert_eq!(r.not_ok(), [("iommu", "fail"), ("boot_params", "fail")]);
        assert!(r.scan().fix_command().is_none());
    }

    #[test]
    fn empty_root_fails_every_gate_without_panicking() {
        let r = FakeRoot::green();
        r.remove("/");
        let s = r.scan();
        assert_eq!(s.passed, 0);
        assert!(s.gates.iter().all(|g| g.severity == "fail" && !g.fix.is_empty()));
    }

    #[test]
    fn text_and_json_output() {
        let r = FakeRoot::green();
        r.cmdline("quiet");
        let s = r.scan();
        let text = text_lines(&s).join("\n");
        assert!(text.contains("[OK  ] UEFI Secure Boot"));
        assert!(text.contains("[FAIL] Kernel Boot Parameters"));
        assert!(text.contains(BOOT_PARAMS_FIX_COMMAND));
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["ready"], false);
        assert_eq!(v["gates"].as_array().unwrap().len(), GATE_COUNT);
        assert_eq!(v["gates"][7]["fix_command"], BOOT_PARAMS_FIX_COMMAND);
        assert!(v["gates"][0].get("fix_command").is_none());
    }

    #[test]
    fn fix_texts_use_clean_vendor_neutral_names() {
        // Regression: the Secure Boot hint named a proprietary OS's firmware mode.
        let banned = ["windows", "microsoft", "win10", "win7", "segoe", "fortnite", "epic games"];
        for text in [
            TITLE,
            FIX_SECURE_BOOT,
            FIX_TPM,
            FIX_MEASURED,
            FIX_LOCKDOWN,
            FIX_BPF,
            FIX_IOMMU,
            FIX_KEXEC,
            FIX_BOOT_PARAMS,
            BOOT_PARAMS_FIX_COMMAND,
            BOOT_PARAMS_UNDO_COMMAND,
        ] {
            let low = text.to_ascii_lowercase();
            for b in banned {
                assert!(!low.contains(b), "{b:?} in fix text {text:?}");
            }
        }
    }

    const NVIDIA_MODULES: &str = "\
nvidia_uvm 2088960 0 - Live 0x0000000000000000 (O)
nvidia_drm 147456 9 - Live 0x0000000000000000 (O)
nvidia_modeset 1748992 13 nvidia_drm, Live 0x0000000000000000 (POE)
nvidia 14823424 163 nvidia_uvm,nvidia_modeset, Live 0x0000000000000000 (O)
snd_hda_intel 61440 3 - Live 0x0000000000000000
";

    #[test]
    fn parses_out_of_tree_and_unsigned_modules() {
        let mods = parse_tainted_modules(NVIDIA_MODULES);
        let names: Vec<&str> = mods.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["nvidia_uvm", "nvidia_drm", "nvidia_modeset", "nvidia"]);
        assert!(mods.iter().all(|m| m.gpu && m.out_of_tree));
        assert!(mods[2].unsigned && !mods[0].unsigned);
        // Proprietary-only (P) is not out-of-tree; an unsigned in-tree-looking module counts.
        let other = parse_tainted_modules(
            "vboxdrv 700416 2 - Live 0x0 (OE)\nfoo 1 0 - Live 0x0 (P)\nbar 1 0 - Live 0x0 (E)\nbaz 1 0 - Live 0x0\n",
        );
        assert_eq!(other.len(), 2);
        assert!(other[0].out_of_tree && other[0].unsigned && !other[0].gpu);
        assert!(!other[1].out_of_tree && other[1].unsigned);
        assert!(parse_tainted_modules("").is_empty());
        assert_eq!(parse_taint("4096\n"), Some(4096));
        assert_eq!(parse_taint("x"), None);
    }

    #[test]
    fn undo_command_reverts_the_exact_fix_file() {
        assert_eq!(
            BOOT_PARAMS_UNDO_COMMAND,
            "sudo rm -f /etc/default/grub.d/99-nfua-eac.cfg && sudo update-grub"
        );
        assert!(BOOT_PARAMS_FIX_COMMAND.contains("/etc/default/grub.d/99-nfua-eac.cfg"));
        let r = FakeRoot::green();
        r.cmdline("quiet");
        let s = r.scan();
        let g = &s.gates[7];
        assert_eq!(g.undo_command, Some(BOOT_PARAMS_UNDO_COMMAND));
        // Clean in-tree modules: no warning.
        assert!(g.warning.is_none());
        assert!(text_lines(&s).join("\n").contains(&format!("Undo: {BOOT_PARAMS_UNDO_COMMAND}")));
    }

    #[test]
    fn out_of_tree_gpu_driver_warns_on_lockdown_fix() {
        let r = FakeRoot::green();
        r.cmdline("quiet");
        r.write("/proc/modules", NVIDIA_MODULES.as_bytes());
        r.write("/proc/sys/kernel/tainted", b"12289\n");
        let s = r.scan();
        let w = s.fix_warning().expect("red warning");
        assert!(w.starts_with("WARNING: out-of-tree graphics driver loaded (nvidia_uvm"), "{w}");
        assert!(w.contains("lockdown=integrity"));
        assert!(w.contains(BOOT_PARAMS_UNDO_COMMAND));
        assert_eq!(s.kernel.taint, Some(12289));
        assert!(s.kernel.has_out_of_tree());
        assert_eq!(s.kernel.gpu_modules().len(), 4);
        let v = serde_json::to_value(&s).unwrap();
        assert!(v["gates"][7]["warning"].as_str().unwrap().contains("nvidia"));
        assert_eq!(v["gates"][7]["undo_command"], BOOT_PARAMS_UNDO_COMMAND);
        assert!(text_lines(&s).join("\n").contains("WARNING: out-of-tree graphics driver"));

        // lockdown=integrity already on the command line: nothing new to warn about.
        r.cmdline(&BOOT_PARAMS[..3].join(" "));
        let s = r.scan();
        assert!(s.fix_command().is_some());
        assert!(s.fix_warning().is_none());
    }

    #[test]
    fn taint_bit_alone_gives_generic_warning() {
        let r = FakeRoot::green();
        r.cmdline("quiet");
        r.write("/proc/modules", b"");
        r.write("/proc/sys/kernel/tainted", b"4096\n");
        let w = r.scan().fix_warning().unwrap().to_string();
        assert!(w.contains("kernel taint flags 4096"), "{w}");
        assert!(w.contains(BOOT_PARAMS_UNDO_COMMAND));
        r.write("/proc/sys/kernel/tainted", b"1\n");
        assert!(r.scan().fix_warning().is_none());
    }

    #[test]
    fn missing_btf_and_setup_mode() {
        let r = FakeRoot::green();
        r.remove("/sys/kernel/btf/vmlinux");
        assert_eq!(r.not_ok(), [("bpf_lsm", "warn")]);
        assert!(!r.scan().kernel.btf_vmlinux);
        r.write("/sys/kernel/btf/vmlinux", b"");
        r.write(SB_VAR, &[6, 0, 0, 0, 0]);
        r.write(
            "/sys/firmware/efi/efivars/SetupMode-8be4df61-93ca-11d2-aa0d-00e098032b8c",
            &[6, 0, 0, 0, 1],
        );
        let s = r.scan();
        assert_eq!(s.kernel.setup_mode, Some(true));
        assert!(s.gates[0].detail.contains("Setup Mode"), "{}", s.gates[0].detail);

        // P1-16: SetupMode==1 MUST fail even when SecureBoot==1, and MokSBStateRT==1 MUST fail.
        r.write(SB_VAR, &[6, 0, 0, 0, 1]);
        assert_eq!(check_secure_boot(&r.0, false).0, "fail");
        r.write(
            "/sys/firmware/efi/efivars/SetupMode-8be4df61-93ca-11d2-aa0d-00e098032b8c",
            &[6, 0, 0, 0, 0],
        );
        r.write(
            "/sys/firmware/efi/efivars/MokSBStateRT-605dab50-e046-4300-abb6-3dd810dd8b23",
            &[6, 0, 0, 0, 1],
        );
        assert_eq!(check_secure_boot(&r.0, false).0, "fail");
        // parse_mokutil must check "validation is disabled" BEFORE "secureboot enabled".
        assert_eq!(
            parse_mokutil("SecureBoot enabled\nSecureBoot validation is disabled in shim\n"),
            Some(false)
        );
        assert_eq!(parse_mokutil("SecureBoot enabled\n"), Some(true));
    }
}
