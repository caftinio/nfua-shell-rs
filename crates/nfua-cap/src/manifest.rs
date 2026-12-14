//! Declarative `.nfuacap` JSON capability manifest parser and built-in Tier-1/2 profiles.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::caps::Cap;
use crate::landlock::{self, RulesetBuilder};
use crate::seccomp::SeccompFilterBuilder;
use crate::CapError;

/// Capability confinement tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CapTier {
    /// Tier 0: Unconfined esports/interactive apps (0.00 ns overhead).
    Unconfined,
    /// Tier 1: Self-confined core daemons and untrusted parsers.
    #[default]
    SelfConfined,
    /// Tier 2: Opt-in sandboxed third-party binaries (`nfua-cap exec`).
    OptIn,
}

/// Landlock section of a `.nfuacap` manifest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LandlockSpec {
    pub enabled: bool,
    pub read_only: Vec<String>,
    pub read_exec: Vec<String>,
    pub read_write: Vec<String>,
    /// Optional paths allowed for ABI v9+ pathname Unix sockets.
    pub allow_unix_resolve: Vec<String>,
    /// Handle ABI v9+ `RESOLVE_UNIX` (default false unless `allow_unix_resolve` is used or set).
    pub restrict_unix_paths: bool,
    pub tcp_bind: Vec<u16>,
    pub tcp_connect: Vec<u16>,
    /// When true (or when `tcp_bind`/`tcp_connect` is non-empty), handle TCP access in Landlock.
    pub tcp_deny_all: bool,
    /// Isolate abstract Unix sockets and signals (ABI v6+).
    pub scope_ipc: bool,
    /// Enable audit logging across execve (ABI v7+).
    pub audit_log: bool,
}

/// Seccomp section of a `.nfuacap` manifest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SeccompSpec {
    pub enabled: bool,
    pub block_dangerous: bool,
    pub block_userns: bool,
    pub extra_blocked_syscalls: Vec<String>,
}

/// Linux capabilities and process memory hardening section.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CapsSpec {
    /// When `Some(list)`, drop all capabilities except those named.
    pub retain_only: Option<Vec<String>>,
    /// Set `PR_SET_DUMPABLE=0` and `RLIMIT_CORE=0`.
    pub no_dumpable: bool,
}

/// Declarative `.nfuacap` manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(default = "default_version")]
    pub version: u32,
    pub name: String,
    #[serde(default)]
    pub tier: CapTier,
    #[serde(default)]
    pub landlock: LandlockSpec,
    #[serde(default)]
    pub seccomp: SeccompSpec,
    #[serde(default)]
    pub caps: CapsSpec,
}

fn default_version() -> u32 {
    1
}

impl Manifest {
    /// Parse and validate a `.nfuacap` JSON string.
    pub fn from_json_str(raw: &str) -> Result<Self, CapError> {
        let m: Self = serde_json::from_str(raw)
            .map_err(|e| CapError::InvalidManifest(format!("JSON parse error: {e}")))?;
        m.validate()?;
        Ok(m)
    }

    /// Load and validate a `.nfuacap` file from disk.
    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<Self, CapError> {
        let raw = fs::read_to_string(path.as_ref()).map_err(|e| {
            CapError::InvalidManifest(format!("cannot read {}: {e}", path.as_ref().display()))
        })?;
        Self::from_json_str(&raw)
    }

    /// Validate manifest fields (version, names, syscall names, capability names).
    pub fn validate(&self) -> Result<(), CapError> {
        if self.version != 1 {
            return Err(CapError::InvalidManifest(format!(
                "unsupported manifest version {} (expected 1)",
                self.version
            )));
        }
        if self.name.trim().is_empty() {
            return Err(CapError::InvalidManifest("manifest name is empty".into()));
        }
        for sc in &self.seccomp.extra_blocked_syscalls {
            if crate::seccomp::syscall_nr_by_name(sc).is_none() {
                return Err(CapError::InvalidManifest(format!(
                    "unknown syscall in extra_blocked_syscalls: {sc}"
                )));
            }
        }
        if let Some(ref caps) = self.caps.retain_only {
            for c in caps {
                if Cap::from_name(c).is_none() {
                    return Err(CapError::InvalidManifest(format!(
                        "unknown capability name: {c}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Build a `RulesetBuilder` from this manifest's Landlock section.
    pub fn build_landlock(&self) -> Option<RulesetBuilder> {
        if !self.landlock.enabled || self.tier == CapTier::Unconfined {
            return None;
        }
        let mut b = RulesetBuilder::new();
        if self.landlock.restrict_unix_paths || !self.landlock.allow_unix_resolve.is_empty() {
            b = b.handle_all_fs();
        } else {
            b = b.handle_standard_fs();
        }
        if self.landlock.tcp_deny_all
            || !self.landlock.tcp_bind.is_empty()
            || !self.landlock.tcp_connect.is_empty()
        {
            b = b.handle_net_tcp();
        }
        if self.landlock.scope_ipc {
            b = b.handle_scope_ipc();
        }
        if self.landlock.audit_log {
            b = b.restrict_flags(landlock::LANDLOCK_RESTRICT_SELF_LOG_NEW_EXEC_ON);
        }
        for p in &self.landlock.read_only {
            if let Some(expanded) = expand_vars(p) {
                b = b.allow_path_ro(expanded);
            }
        }
        for p in &self.landlock.read_exec {
            if let Some(expanded) = expand_vars(p) {
                b = b.allow_path_rx(expanded);
            }
        }
        for p in &self.landlock.read_write {
            if let Some(expanded) = expand_vars(p) {
                b = b.allow_path_rw(expanded);
            }
        }
        for p in &self.landlock.allow_unix_resolve {
            if let Some(expanded) = expand_vars(p) {
                b = b.allow_path(expanded, landlock::ACCESS_FS_RESOLVE_UNIX, true);
            }
        }
        for &port in &self.landlock.tcp_bind {
            b = b.allow_tcp_bind(port);
        }
        for &port in &self.landlock.tcp_connect {
            b = b.allow_tcp_connect(port);
        }
        Some(b)
    }

    /// Build a `SeccompFilterBuilder` from this manifest's seccomp section.
    pub fn build_seccomp(&self) -> Result<Option<SeccompFilterBuilder>, CapError> {
        if !self.seccomp.enabled || self.tier == CapTier::Unconfined {
            return Ok(None);
        }
        let mut b = if self.seccomp.block_dangerous {
            SeccompFilterBuilder::default_dangerous()
        } else {
            SeccompFilterBuilder::new()
        };
        b = b.block_userns_clone(self.seccomp.block_userns || self.seccomp.block_dangerous);
        for sc in &self.seccomp.extra_blocked_syscalls {
            b = b.block_name(sc)?;
        }
        Ok(Some(b))
    }

    /// Resolve capabilities to retain (if configured).
    pub fn resolve_caps(&self) -> Result<Option<Vec<Cap>>, CapError> {
        let Some(ref list) = self.caps.retain_only else {
            return Ok(None);
        };
        let mut out = Vec::with_capacity(list.len());
        for c in list {
            let cap = Cap::from_name(c)
                .ok_or_else(|| CapError::InvalidManifest(format!("unknown capability: {c}")))?;
            out.push(cap);
        }
        Ok(Some(out))
    }
}

/// Resolve a named profile from user config, system profiles, or built-in defaults.
pub fn load_profile(name: &str) -> Result<Manifest, CapError> {
    if name.contains('/') || name.contains("..") || name.trim().is_empty() {
        return Err(CapError::InvalidManifest(format!(
            "invalid profile name: {name}"
        )));
    }
    for dir in profile_search_dirs() {
        for ext in ["nfuacap", "json"] {
            let candidate = dir.join(format!("{name}.{ext}"));
            if candidate.is_file() {
                return Manifest::from_file(candidate);
            }
        }
    }
    builtin_profile(name).ok_or_else(|| {
        CapError::InvalidManifest(format!("unknown capability profile: {name}"))
    })
}

/// Return a built-in NFUA OS capability profile by name.
pub fn builtin_profile(name: &str) -> Option<Manifest> {
    let sys_rx = vec![
        "/usr".into(),
        "/lib".into(),
        "/lib64".into(),
        "/bin".into(),
        "/sbin".into(),
    ];
    let sys_ro = vec![
        "/etc/ld.so.cache".into(),
        "/etc/ld.so.conf".into(),
        "/etc/ld.so.conf.d".into(),
        "/etc/fonts".into(),
        "/etc/ssl".into(),
        "/etc/localtime".into(),
        "/usr/share".into(),
        "/proc/self".into(),
    ];

    match name {
        "unconfined" => Some(Manifest {
            version: 1,
            name: "unconfined".into(),
            tier: CapTier::Unconfined,
            landlock: LandlockSpec::default(),
            seccomp: SeccompSpec::default(),
            caps: CapsSpec::default(),
        }),
        "parser-strict" => Some(Manifest {
            version: 1,
            name: "parser-strict".into(),
            tier: CapTier::SelfConfined,
            landlock: LandlockSpec {
                enabled: true,
                read_only: sys_ro,
                read_exec: sys_rx,
                read_write: vec!["/dev/null".into()],
                allow_unix_resolve: Vec::new(),
                restrict_unix_paths: false,
                tcp_bind: Vec::new(),
                tcp_connect: Vec::new(),
                tcp_deny_all: true,
                scope_ipc: true,
                audit_log: false,
            },
            seccomp: SeccompSpec {
                enabled: true,
                block_dangerous: true,
                block_userns: true,
                extra_blocked_syscalls: Vec::new(),
            },
            caps: CapsSpec {
                retain_only: Some(Vec::new()),
                no_dumpable: true,
            },
        }),
        "network-agent" => Some(Manifest {
            version: 1,
            name: "network-agent".into(),
            tier: CapTier::SelfConfined,
            landlock: LandlockSpec {
                enabled: true,
                read_only: {
                    let mut v = sys_ro;
                    v.push("/etc".into());
                    v
                },
                read_exec: sys_rx,
                read_write: vec![
                    "$XDG_RUNTIME_DIR".into(),
                    "$XDG_CONFIG_HOME/nfua/network-agent".into(),
                    "/dev/null".into(),
                ],
                allow_unix_resolve: Vec::new(),
                restrict_unix_paths: false,
                tcp_bind: Vec::new(),
                tcp_connect: Vec::new(),
                tcp_deny_all: true,
                scope_ipc: false,
                audit_log: false,
            },
            seccomp: SeccompSpec {
                enabled: true,
                block_dangerous: true,
                block_userns: true,
                extra_blocked_syscalls: Vec::new(),
            },
            caps: CapsSpec {
                retain_only: Some(Vec::new()),
                no_dumpable: true,
            },
        }),
        "phonelink" => Some(Manifest {
            version: 1,
            name: "phonelink".into(),
            tier: CapTier::SelfConfined,
            landlock: LandlockSpec {
                enabled: true,
                read_only: {
                    let mut v = sys_ro;
                    v.push("/var/lib/nfua-firewall/state.json".into());
                    v
                },
                read_exec: sys_rx,
                read_write: vec![
                    "$XDG_CONFIG_HOME/nfua/phonelink".into(),
                    "$XDG_DATA_HOME/nfua/phonelink".into(),
                    "$HOME/Downloads".into(),
                    "$XDG_RUNTIME_DIR".into(),
                    "/dev/null".into(),
                ],
                allow_unix_resolve: Vec::new(),
                restrict_unix_paths: false,
                tcp_bind: (1716..=1764).collect(),
                tcp_connect: (1716..=1764).collect(),
                tcp_deny_all: true,
                scope_ipc: false,
                audit_log: false,
            },
            seccomp: SeccompSpec {
                enabled: true,
                block_dangerous: true,
                block_userns: true,
                extra_blocked_syscalls: Vec::new(),
            },
            caps: CapsSpec {
                retain_only: Some(Vec::new()),
                no_dumpable: true,
            },
        }),
        "optin-default" => Some(Manifest {
            version: 1,
            name: "optin-default".into(),
            tier: CapTier::OptIn,
            landlock: LandlockSpec {
                enabled: true,
                read_only: sys_ro,
                read_exec: sys_rx,
                read_write: vec!["/tmp".into(), "/dev/null".into()],
                allow_unix_resolve: Vec::new(),
                restrict_unix_paths: false,
                tcp_bind: Vec::new(),
                tcp_connect: Vec::new(),
                tcp_deny_all: true,
                scope_ipc: true,
                audit_log: false,
            },
            seccomp: SeccompSpec {
                enabled: true,
                block_dangerous: true,
                block_userns: true,
                extra_blocked_syscalls: Vec::new(),
            },
            caps: CapsSpec {
                retain_only: Some(Vec::new()),
                no_dumpable: true,
            },
        }),
        _ => None,
    }
}

fn profile_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(cfg) = expand_vars("$XDG_CONFIG_HOME/nfua/cap/profiles") {
        dirs.push(cfg);
    }
    dirs.push(PathBuf::from("/usr/share/nfua/cap/profiles"));
    dirs
}

/// Expand standard `$HOME` and `$XDG_*` prefixes in manifest paths.
pub fn expand_vars(raw: &str) -> Option<PathBuf> {
    let home = env::var("HOME").ok();
    let xdg_config = env::var("XDG_CONFIG_HOME")
        .ok()
        .or_else(|| home.as_ref().map(|h| format!("{h}/.config")));
    let xdg_data = env::var("XDG_DATA_HOME")
        .ok()
        .or_else(|| home.as_ref().map(|h| format!("{h}/.local/share")));
    let xdg_cache = env::var("XDG_CACHE_HOME")
        .ok()
        .or_else(|| home.as_ref().map(|h| format!("{h}/.cache")));
    let xdg_runtime = env::var("XDG_RUNTIME_DIR").ok();

    let mut out = raw.to_string();
    let pairs = [
        ("$XDG_CONFIG_HOME", xdg_config),
        ("$XDG_DATA_HOME", xdg_data),
        ("$XDG_CACHE_HOME", xdg_cache),
        ("$XDG_RUNTIME_DIR", xdg_runtime),
        ("$HOME", home),
    ];
    for (token, val) in pairs {
        if out.contains(token) {
            let v = val?;
            out = out.replace(token, &v);
        }
    }
    Some(PathBuf::from(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_valid_nfuacap_manifest() {
        let json = r#"{
            "version": 1,
            "name": "test-sandbox",
            "tier": "opt-in",
            "landlock": {
                "enabled": true,
                "read_only": ["/usr", "/etc/ssl"],
                "read_write": ["/tmp"],
                "tcp_deny_all": true,
                "scope_ipc": true
            },
            "seccomp": {
                "enabled": true,
                "block_dangerous": true,
                "block_userns": true,
                "extra_blocked_syscalls": ["ptrace"]
            },
            "caps": {
                "retain_only": ["CAP_NET_BIND_SERVICE"],
                "no_dumpable": true
            }
        }"#;
        let m = Manifest::from_json_str(json).expect("valid manifest");
        assert_eq!(m.name, "test-sandbox");
        assert_eq!(m.tier, CapTier::OptIn);
        assert!(m.build_landlock().is_some());
        assert!(m.build_seccomp().expect("seccomp").is_some());
        let caps = m.resolve_caps().expect("caps").expect("some");
        assert_eq!(caps, vec![Cap::NetBindService]);
    }

    #[test]
    fn rejects_invalid_version_or_syscall() {
        let bad_ver = r#"{"version": 99, "name": "x"}"#;
        assert!(Manifest::from_json_str(bad_ver).is_err());

        let bad_sc = r#"{"version": 1, "name": "x", "seccomp": {"enabled": true, "extra_blocked_syscalls": ["not_a_syscall"]}}"#;
        assert!(Manifest::from_json_str(bad_sc).is_err());

        let bad_cap = r#"{"version": 1, "name": "x", "caps": {"retain_only": ["CAP_DOES_NOT_EXIST"]}}"#;
        assert!(Manifest::from_json_str(bad_cap).is_err());
    }

    #[test]
    fn builtin_profiles_validate() {
        for name in [
            "unconfined",
            "parser-strict",
            "network-agent",
            "phonelink",
            "optin-default",
        ] {
            let m = builtin_profile(name).expect("builtin profile");
            m.validate().expect("valid builtin");
        }
    }
}
