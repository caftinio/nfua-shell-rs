//! `nfua-cap` — Pure-Rust Linux capability confinement layer for NFUA OS.
//!
//! Provides zero-latency-tax separation between Tier-0 unconfined apps (games,
//! WM, audio: 0.00 ns overhead), Tier-1 self-confined daemons/parsers, and
//! Tier-2 opt-in sandboxed binaries via:
//! - Landlock ABI v1–v11 (FS, TCP/UDP, IPC scopes, audit flags) with automatic
//!   graceful degradation on older kernels
//! - Compact static seccomp-bpf dangerous syscall blocklist
//! - Direct Linux capability drops (`capget`/`capset`/`PR_CAPBSET_DROP`) and
//!   `PR_SET_DUMPABLE=0` / `RLIMIT_CORE` memory hardening
//! - Race-free Unix socket peer identity via `SO_PEERPIDFD` + `SO_PEERCRED`
//! - Declarative `.nfuacap` JSON capability manifests

pub mod caps;
pub mod landlock;
pub mod manifest;
pub mod peer;
pub mod seccomp;

use std::fmt;

use serde::Serialize;

use crate::landlock::LandlockStatus;
use crate::manifest::{CapTier, Manifest};

/// Error type for all `nfua-cap` operations.
#[derive(Debug)]
pub enum CapError {
    Landlock(String),
    Seccomp(String),
    Caps(String),
    Peer(String),
    InvalidManifest(String),
    Exec(String),
}

impl fmt::Display for CapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Landlock(msg) => write!(f, "landlock error: {msg}"),
            Self::Seccomp(msg) => write!(f, "seccomp error: {msg}"),
            Self::Caps(msg) => write!(f, "capabilities error: {msg}"),
            Self::Peer(msg) => write!(f, "peer cred error: {msg}"),
            Self::InvalidManifest(msg) => write!(f, "invalid manifest: {msg}"),
            Self::Exec(msg) => write!(f, "exec error: {msg}"),
        }
    }
}

impl std::error::Error for CapError {}

/// Runtime probe summary of kernel confinement primitives.
#[derive(Debug, Clone, Serialize)]
pub struct HostProbe {
    pub landlock_abi: Option<u32>,
    pub seccomp_filter: bool,
    pub peerpidfd: bool,
    pub active_lsms: Vec<String>,
}

/// Probe kernel confinement capabilities on the running host.
pub fn probe_host() -> HostProbe {
    let active_lsms = std::fs::read_to_string("/sys/kernel/security/lsm")
        .ok()
        .map(|s| {
            s.trim()
                .split(',')
                .filter(|x| !x.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    HostProbe {
        landlock_abi: landlock::abi_version(),
        seccomp_filter: seccomp::is_supported(),
        peerpidfd: peer::peerpidfd_supported(),
        active_lsms,
    }
}

/// Report returned by [`apply_manifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedReport {
    pub profile: String,
    pub tier: CapTier,
    pub landlock: Option<LandlockStatus>,
    pub seccomp_applied: bool,
    pub caps_dropped: bool,
    pub no_dumpable: bool,
}

/// Apply a validated `.nfuacap` manifest to the current process/thread in safe
/// security order:
/// 1. `PR_SET_DUMPABLE=0` / `RLIMIT_CORE=0` (if configured)
/// 2. Drop Linux capabilities (`caps::retain_only`)
/// 3. Enforce Landlock ruleset (degrading cleanly to host ABI)
/// 4. Install seccomp-bpf syscall blocklist
pub fn apply_manifest(manifest: &Manifest) -> Result<AppliedReport, CapError> {
    manifest.validate()?;

    if manifest.tier == CapTier::Unconfined {
        return Ok(AppliedReport {
            profile: manifest.name.clone(),
            tier: manifest.tier,
            landlock: None,
            seccomp_applied: false,
            caps_dropped: false,
            no_dumpable: false,
        });
    }

    let mut no_dumpable = false;
    if manifest.caps.no_dumpable {
        caps::harden_process_memory()?;
        no_dumpable = true;
    }

    let mut caps_dropped = false;
    if let Some(keep) = manifest.resolve_caps()? {
        caps::retain_only(&keep)?;
        caps_dropped = true;
    }

    let landlock_status = if let Some(builder) = manifest.build_landlock() {
        Some(builder.restrict_self()?)
    } else {
        None
    };

    let mut seccomp_applied = false;
    if let Some(sc_builder) = manifest.build_seccomp()? {
        sc_builder.apply()?;
        seccomp_applied = true;
    }

    Ok(AppliedReport {
        profile: manifest.name.clone(),
        tier: manifest.tier,
        landlock: landlock_status,
        seccomp_applied,
        caps_dropped,
        no_dumpable,
    })
}

/// Load a named profile and apply it to the current process.
pub fn apply_profile(name: &str) -> Result<AppliedReport, CapError> {
    let manifest = manifest::load_profile(name)?;
    apply_manifest(&manifest)
}
