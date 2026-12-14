//! On-demand privacy-scrubbed security posture baseline (`--security-baseline --json`).
//!
//! Captures kernel confinement primitives (Landlock ABI, seccomp, `SO_PEERPIDFD`,
//! active LSMs), hardening sysctls, and UEFI/lockdown state into a deterministic JSON
//! snapshot and appends JSONL history when recording is permitted.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths::{self, XdgKind};
use serde::{Deserialize, Serialize};

use crate::{privacy, safety, settings, sysroot};

pub const SCHEMA_VERSION: u32 = 1;

const TRACKED_SYSCTLS: &[&str] = &[
    "kernel.yama.ptrace_scope",
    "kernel.kptr_restrict",
    "kernel.dmesg_restrict",
    "kernel.unprivileged_bpf_disabled",
    "kernel.perf_event_paranoid",
    "kernel.randomize_va_space",
    "kernel.kexec_load_disabled",
    "fs.protected_symlinks",
    "fs.protected_hardlinks",
    "fs.protected_fifos",
    "fs.protected_regular",
    "fs.suid_dumpable",
    "vm.mmap_min_addr",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootSecuritySnapshot {
    pub secure_boot: Option<bool>,
    pub setup_mode: Option<bool>,
    pub mok_validation_disabled: bool,
    pub lockdown: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityBaseline {
    pub schema_version: u32,
    pub timestamp_unix: u64,
    pub kernel_release: String,
    pub landlock_abi: Option<u32>,
    pub seccomp_filter: bool,
    pub peerpidfd: bool,
    pub active_lsms: Vec<String>,
    pub sysctls: BTreeMap<String, String>,
    pub boot_security: BootSecuritySnapshot,
    pub regressions: Vec<String>,
    pub privacy_scrubbed: bool,
}

pub fn baseline_log_path() -> PathBuf {
    paths::app_dir(XdgKind::State, settings::STATE_APP)
        .unwrap_or_else(|_| {
            paths::xdg_base(XdgKind::State)
                .join("nfua")
                .join(settings::STATE_APP)
        })
        .join("security-baseline.jsonl")
}

/// Collect a security posture snapshot rooted at `sysroot` (or live `/` when unmocked).
pub fn collect(prev: Option<&SecurityBaseline>) -> SecurityBaseline {
    let mocked = sysroot::is_mocked();
    let timestamp_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let kernel_release = privacy::scrub(
        &sysroot::read_text("/proc/sys/kernel/osrelease").unwrap_or_default(),
        &[],
    );

    let active_lsms: Vec<String> = sysroot::read_text("/sys/kernel/security/lsm")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| privacy::scrub(s, &[]))
        .collect();

    let (landlock_abi, seccomp_filter, peerpidfd) = if mocked {
        let ll = if active_lsms.iter().any(|l| l == "landlock") {
            Some(11)
        } else {
            None
        };
        (ll, true, true)
    } else {
        let probe = nfua_cap::probe_host();
        (probe.landlock_abi, probe.seccomp_filter, probe.peerpidfd)
    };

    let mut sysctls = BTreeMap::new();
    for &key in TRACKED_SYSCTLS {
        let proc_path = format!("/proc/sys/{}", key.replace('.', "/"));
        if let Some(val) = sysroot::read_text(&proc_path) {
            sysctls.insert(key.to_string(), privacy::scrub(&val, &[]));
        }
    }

    let boot_security = read_boot_security();

    let mut snap = SecurityBaseline {
        schema_version: SCHEMA_VERSION,
        timestamp_unix,
        kernel_release,
        landlock_abi,
        seccomp_filter,
        peerpidfd,
        active_lsms,
        sysctls,
        boot_security,
        regressions: Vec::new(),
        privacy_scrubbed: true,
    };

    if let Some(previous) = prev {
        snap.regressions = detect_regressions(previous, &snap);
    }

    snap
}

fn read_boot_security() -> BootSecuritySnapshot {
    let efivars = sysroot::path("/sys/firmware/efi/efivars");
    let read_efi_last = |prefix: &str| -> Option<u8> {
        let dir = fs::read_dir(&efivars).ok()?;
        dir.flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
            .find_map(|e| fs::read(e.path()).ok()?.last().copied())
    };
    let secure_boot = read_efi_last("SecureBoot-").map(|b| b == 1);
    let setup_mode = read_efi_last("SetupMode-").map(|b| b == 1);
    let mok_validation_disabled = fs::read_dir(&efivars)
        .ok()
        .and_then(|dir| {
            dir.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("MokSBStateRT-"))
                .find_map(|e| fs::read(e.path()).ok()?.get(4).copied())
        })
        .is_some_and(|b| b != 0);

    let lockdown_raw = sysroot::read_text("/sys/kernel/security/lockdown").unwrap_or_default();
    let lockdown = lockdown_raw
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix('[').and_then(|t| t.strip_suffix(']')))
        .unwrap_or("unknown")
        .to_string();

    BootSecuritySnapshot {
        secure_boot,
        setup_mode,
        mok_validation_disabled,
        lockdown,
    }
}

/// Compare `cur` against `prev` and report any security posture downgrades.
pub fn detect_regressions(prev: &SecurityBaseline, cur: &SecurityBaseline) -> Vec<String> {
    let mut out = Vec::new();
    match (prev.landlock_abi, cur.landlock_abi) {
        (Some(old), None) => out.push(format!("landlock disabled (was ABI v{old})")),
        (Some(old), Some(new)) if new < old => {
            out.push(format!("landlock ABI downgraded (v{old} -> v{new})"))
        }
        _ => {}
    }
    if prev.seccomp_filter && !cur.seccomp_filter {
        out.push("seccomp filter support lost".into());
    }
    for lsm in &prev.active_lsms {
        if !cur.active_lsms.contains(lsm) {
            out.push(format!("active LSM removed: {lsm}"));
        }
    }
    if prev.boot_security.secure_boot == Some(true)
        && cur.boot_security.secure_boot == Some(false)
    {
        out.push("Secure Boot turned off".into());
    }
    if prev.boot_security.setup_mode == Some(false) && cur.boot_security.setup_mode == Some(true) {
        out.push("UEFI SetupMode became active".into());
    }
    if !prev.boot_security.mok_validation_disabled && cur.boot_security.mok_validation_disabled {
        out.push("shim MokSBStateRT disabled Secure Boot validation".into());
    }

    // Sysctls where a lower numeric value weakens security.
    const HIGHER_IS_STRONGER: &[&str] = &[
        "kernel.yama.ptrace_scope",
        "kernel.kptr_restrict",
        "kernel.dmesg_restrict",
        "kernel.unprivileged_bpf_disabled",
        "kernel.randomize_va_space",
        "kernel.kexec_load_disabled",
        "fs.protected_symlinks",
        "fs.protected_hardlinks",
        "fs.protected_fifos",
        "fs.protected_regular",
    ];
    for &key in HIGHER_IS_STRONGER {
        if let (Some(ov), Some(nv)) = (prev.sysctls.get(key), cur.sysctls.get(key)) {
            if let (Ok(on), Ok(nn)) = (ov.parse::<i64>(), nv.parse::<i64>()) {
                if nn < on {
                    out.push(format!("sysctl weakened: {key} ({on} -> {nn})"));
                }
            }
        }
    }
    // fs.suid_dumpable: 0 is strictest; moving from 0 to >0 weakens posture.
    if let (Some(ov), Some(nv)) = (
        prev.sysctls.get("fs.suid_dumpable"),
        cur.sysctls.get("fs.suid_dumpable"),
    ) {
        if let (Ok(on), Ok(nn)) = (ov.parse::<i64>(), nv.parse::<i64>()) {
            if on == 0 && nn != 0 {
                out.push(format!("sysctl weakened: fs.suid_dumpable ({on} -> {nn})"));
            }
        }
    }
    out
}

/// Read the last recorded baseline entry from a JSONL file, if any.
pub fn read_last_baseline(path: &Path) -> Option<SecurityBaseline> {
    let body = fs::read_to_string(path).ok()?;
    body.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .and_then(|line| serde_json::from_str::<SecurityBaseline>(line).ok())
}

/// Append a baseline snapshot as a single JSON line.
pub fn append_baseline(path: &Path, snap: &SecurityBaseline) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let line = serde_json::to_string(snap)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")?;
    Ok(())
}

/// Run the CLI `--security-baseline` flow: reads prior JSONL entry, collects
/// current posture, and appends to JSONL unless read-only / mocked / suppressed.
pub fn run_baseline(no_write: bool) -> SecurityBaseline {
    let path = baseline_log_path();
    let prev = read_last_baseline(&path);
    let snap = collect(prev.as_ref());
    let suppress = no_write
        || sysroot::is_mocked()
        || safety::gate(false).is_some()
        || std::env::var("NFUA_SYSCHECK_NO_WRITE").as_deref() == Ok("1");
    if !suppress {
        let _ = append_baseline(&path, &snap);
    }
    snap
}

/// Human-readable summary lines when `--json` is not passed.
pub fn text_lines(b: &SecurityBaseline) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "NFUA Security Baseline (schema v{}, kernel {})",
        b.schema_version, b.kernel_release
    ));
    lines.push(format!(
        "  Landlock ABI: {} | Seccomp: {} | SO_PEERPIDFD: {}",
        b.landlock_abi
            .map(|v| format!("v{v}"))
            .unwrap_or_else(|| "disabled".into()),
        b.seccomp_filter,
        b.peerpidfd
    ));
    lines.push(format!("  Active LSMs: {}", b.active_lsms.join(", ")));
    lines.push(format!(
        "  Boot: SecureBoot={:?} SetupMode={:?} MokDisabled={} Lockdown={}",
        b.boot_security.secure_boot,
        b.boot_security.setup_mode,
        b.boot_security.mok_validation_disabled,
        b.boot_security.lockdown
    ));
    if b.regressions.is_empty() {
        lines.push("  Regressions: none".into());
    } else {
        for r in &b.regressions {
            lines.push(format!("  REGRESSION: {r}"));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_regressions_flags_downgrades_and_ignores_improvements() {
        let mut base = SecurityBaseline {
            schema_version: SCHEMA_VERSION,
            timestamp_unix: 100,
            kernel_release: "7.3.8-nfua3".into(),
            landlock_abi: Some(11),
            seccomp_filter: true,
            peerpidfd: true,
            active_lsms: vec!["lockdown".into(), "landlock".into(), "yama".into()],
            sysctls: BTreeMap::from([
                ("kernel.yama.ptrace_scope".into(), "1".into()),
                ("fs.suid_dumpable".into(), "0".into()),
                ("fs.protected_fifos".into(), "2".into()),
            ]),
            boot_security: BootSecuritySnapshot {
                secure_boot: Some(true),
                setup_mode: Some(false),
                mok_validation_disabled: false,
                lockdown: "integrity".into(),
            },
            regressions: vec![],
            privacy_scrubbed: true,
        };
        assert!(detect_regressions(&base, &base).is_empty());

        let mut weakened = base.clone();
        weakened.landlock_abi = Some(6);
        weakened.active_lsms.retain(|l| l != "yama");
        weakened.sysctls.insert("fs.suid_dumpable".into(), "2".into());
        weakened
            .sysctls
            .insert("kernel.yama.ptrace_scope".into(), "0".into());
        weakened.boot_security.setup_mode = Some(true);

        let regs = detect_regressions(&base, &weakened);
        assert!(regs.iter().any(|r| r.contains("landlock ABI downgraded")));
        assert!(regs.iter().any(|r| r.contains("active LSM removed: yama")));
        assert!(regs.iter().any(|r| r.contains("fs.suid_dumpable")));
        assert!(regs.iter().any(|r| r.contains("kernel.yama.ptrace_scope")));
        assert!(regs.iter().any(|r| r.contains("SetupMode")));

        // JSONL roundtrip in temp file
        let tmp = std::env::temp_dir().join(format!(
            "nfua-syscheck-baseline-{}.jsonl",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);
        base.regressions = regs;
        append_baseline(&tmp, &base).expect("append_baseline");
        let loaded = read_last_baseline(&tmp).expect("read_last_baseline");
        assert_eq!(loaded, base);
        let _ = fs::remove_file(&tmp);
    }
}
