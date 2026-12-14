//! Raw Landlock LSM wrapper supporting ABI v1 through v11 with graceful
//! runtime degradation on older kernels.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::CapError;

// Linux Landlock syscall numbers (identical on x86_64 and aarch64 since 5.13).
const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

// landlock_create_ruleset flags
pub const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
pub const LANDLOCK_CREATE_RULESET_ERRATA: u32 = 1 << 1;

// landlock_add_rule flags (ABI v10+)
pub const LANDLOCK_ADD_RULE_QUIET: u32 = 1 << 0;

// landlock_restrict_self flags
pub const LANDLOCK_RESTRICT_SELF_LOG_SAME_EXEC_OFF: u32 = 1 << 0; // ABI v7+
pub const LANDLOCK_RESTRICT_SELF_LOG_NEW_EXEC_ON: u32 = 1 << 1; // ABI v7+
pub const LANDLOCK_RESTRICT_SELF_LOG_SUBDOMAINS_OFF: u32 = 1 << 2; // ABI v7+
pub const LANDLOCK_RESTRICT_SELF_TSYNC: u32 = 1 << 3; // ABI v8+
pub const LANDLOCK_RESTRICT_SELF_NO_NEW_PRIVS: u32 = 1 << 4; // ABI v11+

// Rule types
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
const LANDLOCK_RULE_NET_PORT: u32 = 2;

// Filesystem access rights
pub const ACCESS_FS_EXECUTE: u64 = 1 << 0;
pub const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
pub const ACCESS_FS_READ_FILE: u64 = 1 << 2;
pub const ACCESS_FS_READ_DIR: u64 = 1 << 3;
pub const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
pub const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
pub const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
pub const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
pub const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
pub const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
pub const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
pub const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
pub const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
pub const ACCESS_FS_REFER: u64 = 1 << 13; // ABI v2+
pub const ACCESS_FS_TRUNCATE: u64 = 1 << 14; // ABI v3+
pub const ACCESS_FS_IOCTL_DEV: u64 = 1 << 15; // ABI v5+
pub const ACCESS_FS_RESOLVE_UNIX: u64 = 1 << 16; // ABI v9+

/// Rights valid on a non-directory file inode.
pub const ACCESS_FS_FILE_ONLY_MASK: u64 = ACCESS_FS_EXECUTE
    | ACCESS_FS_WRITE_FILE
    | ACCESS_FS_READ_FILE
    | ACCESS_FS_TRUNCATE
    | ACCESS_FS_IOCTL_DEV
    | ACCESS_FS_RESOLVE_UNIX;

pub const ACCESS_FS_READ_ONLY: u64 = ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR;
pub const ACCESS_FS_READ_EXEC: u64 =
    ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR | ACCESS_FS_EXECUTE;
pub const ACCESS_FS_READ_WRITE: u64 = ACCESS_FS_READ_FILE
    | ACCESS_FS_READ_DIR
    | ACCESS_FS_WRITE_FILE
    | ACCESS_FS_REMOVE_DIR
    | ACCESS_FS_REMOVE_FILE
    | ACCESS_FS_MAKE_DIR
    | ACCESS_FS_MAKE_REG
    | ACCESS_FS_MAKE_SOCK
    | ACCESS_FS_MAKE_FIFO
    | ACCESS_FS_MAKE_SYM
    | ACCESS_FS_REFER
    | ACCESS_FS_TRUNCATE;

// Network access rights
pub const ACCESS_NET_BIND_TCP: u64 = 1 << 0; // ABI v4+
pub const ACCESS_NET_CONNECT_TCP: u64 = 1 << 1; // ABI v4+
pub const ACCESS_NET_BIND_UDP: u64 = 1 << 2; // ABI v10+
pub const ACCESS_NET_CONNECT_SEND_UDP: u64 = 1 << 3; // ABI v10+

// IPC scope flags (ABI v6+)
pub const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
pub const SCOPE_SIGNAL: u64 = 1 << 1;

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
    quiet_access_fs: u64,
    quiet_access_net: u64,
    quiet_scoped: u64,
}

#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct LandlockNetPortAttr {
    allowed_access: u64,
    port: u64,
}

/// Enforcement outcome after applying a Landlock ruleset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LandlockStatus {
    /// Ruleset enforced at the given runtime kernel ABI version.
    Enforced { abi: u32 },
    /// Kernel does not support or has disabled Landlock (degraded gracefully).
    Unsupported,
}

/// Probe the running kernel's highest supported Landlock ABI version.
/// Returns `None` if Landlock is disabled or unsupported (`ENOSYS` / `EOPNOTSUPP`).
pub fn abi_version() -> Option<u32> {
    let rc = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<LandlockRulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if rc > 0 {
        Some(rc as u32)
    } else {
        None
    }
}

/// Maximum filesystem access bitmask supported by a given Landlock ABI version.
pub const fn fs_mask_for_abi(abi: u32) -> u64 {
    if abi == 0 {
        return 0;
    }
    let mut mask = ACCESS_FS_EXECUTE
        | ACCESS_FS_WRITE_FILE
        | ACCESS_FS_READ_FILE
        | ACCESS_FS_READ_DIR
        | ACCESS_FS_REMOVE_DIR
        | ACCESS_FS_REMOVE_FILE
        | ACCESS_FS_MAKE_CHAR
        | ACCESS_FS_MAKE_DIR
        | ACCESS_FS_MAKE_REG
        | ACCESS_FS_MAKE_SOCK
        | ACCESS_FS_MAKE_FIFO
        | ACCESS_FS_MAKE_BLOCK
        | ACCESS_FS_MAKE_SYM;
    if abi >= 2 {
        mask |= ACCESS_FS_REFER;
    }
    if abi >= 3 {
        mask |= ACCESS_FS_TRUNCATE;
    }
    if abi >= 5 {
        mask |= ACCESS_FS_IOCTL_DEV;
    }
    if abi >= 9 {
        mask |= ACCESS_FS_RESOLVE_UNIX;
    }
    mask
}

/// Maximum network access bitmask supported by a given Landlock ABI version.
pub const fn net_mask_for_abi(abi: u32) -> u64 {
    let mut mask = 0u64;
    if abi >= 4 {
        mask |= ACCESS_NET_BIND_TCP | ACCESS_NET_CONNECT_TCP;
    }
    if abi >= 10 {
        mask |= ACCESS_NET_BIND_UDP | ACCESS_NET_CONNECT_SEND_UDP;
    }
    mask
}

/// Maximum IPC scope bitmask supported by a given Landlock ABI version.
pub const fn scope_mask_for_abi(abi: u32) -> u64 {
    if abi >= 6 {
        SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL
    } else {
        0
    }
}

/// Supported `landlock_restrict_self` flags for a given ABI version.
pub const fn restrict_flags_for_abi(abi: u32) -> u32 {
    let mut flags = 0u32;
    if abi >= 7 {
        flags |= LANDLOCK_RESTRICT_SELF_LOG_SAME_EXEC_OFF
            | LANDLOCK_RESTRICT_SELF_LOG_NEW_EXEC_ON
            | LANDLOCK_RESTRICT_SELF_LOG_SUBDOMAINS_OFF;
    }
    if abi >= 8 {
        flags |= LANDLOCK_RESTRICT_SELF_TSYNC;
    }
    if abi >= 11 {
        flags |= LANDLOCK_RESTRICT_SELF_NO_NEW_PRIVS;
    }
    flags
}

/// Exact `landlock_ruleset_attr` byte size accepted by a given ABI version.
pub const fn attr_size_for_abi(abi: u32) -> usize {
    if abi >= 10 {
        48
    } else if abi >= 6 {
        24
    } else if abi >= 4 {
        16
    } else {
        8
    }
}

/// Builder for a Landlock ruleset that degrades cleanly to the host kernel ABI.
#[derive(Debug, Default, Clone)]
pub struct RulesetBuilder {
    handled_fs: u64,
    handled_net: u64,
    scoped: u64,
    path_rules: Vec<(std::path::PathBuf, u64, bool)>, // (path, access, ignore_missing)
    net_rules: Vec<(u16, u64)>,
    restrict_flags: u32,
}

impl RulesetBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Handle the requested filesystem rights (masked down to runtime ABI).
    pub fn handle_fs(mut self, mask: u64) -> Self {
        self.handled_fs |= mask;
        self
    }

    /// Handle all standard filesystem rights (excluding `RESOLVE_UNIX` unless added
    /// explicitly, so pathname Unix sockets like D-Bus/X11 remain usable by default).
    pub fn handle_standard_fs(mut self) -> Self {
        self.handled_fs |= fs_mask_for_abi(8);
        self
    }

    /// Handle all filesystem rights including ABI v9 `RESOLVE_UNIX`.
    pub fn handle_all_fs(mut self) -> Self {
        self.handled_fs |= fs_mask_for_abi(11);
        self
    }

    /// Handle TCP bind and connect access (ABI v4+).
    pub fn handle_net_tcp(mut self) -> Self {
        self.handled_net |= ACCESS_NET_BIND_TCP | ACCESS_NET_CONNECT_TCP;
        self
    }

    /// Handle UDP bind and connect/send access (ABI v10+).
    pub fn handle_net_udp(mut self) -> Self {
        self.handled_net |= ACCESS_NET_BIND_UDP | ACCESS_NET_CONNECT_SEND_UDP;
        self
    }

    /// Enable IPC isolation scopes: abstract Unix sockets and signals (ABI v6+).
    pub fn handle_scope_ipc(mut self) -> Self {
        self.scoped |= SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL;
        self
    }

    /// Enable specific scope flags (ABI v6+).
    pub fn handle_scope(mut self, mask: u64) -> Self {
        self.scoped |= mask;
        self
    }

    /// Set optional `landlock_restrict_self` flags (masked down to runtime ABI).
    pub fn restrict_flags(mut self, flags: u32) -> Self {
        self.restrict_flags |= flags;
        self
    }

    /// Allow read-only access under `path` (skipped silently if path does not exist).
    pub fn allow_path_ro<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.path_rules
            .push((path.as_ref().to_path_buf(), ACCESS_FS_READ_ONLY, true));
        self
    }

    /// Allow read + execute access under `path` (skipped silently if path does not exist).
    pub fn allow_path_rx<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.path_rules
            .push((path.as_ref().to_path_buf(), ACCESS_FS_READ_EXEC, true));
        self
    }

    /// Allow read + write access under `path` (skipped silently if path does not exist).
    pub fn allow_path_rw<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.path_rules
            .push((path.as_ref().to_path_buf(), ACCESS_FS_READ_WRITE, true));
        self
    }

    /// Allow custom access rights under `path`.
    pub fn allow_path<P: AsRef<Path>>(mut self, path: P, access: u64, ignore_missing: bool) -> Self {
        self.path_rules
            .push((path.as_ref().to_path_buf(), access, ignore_missing));
        self
    }

    /// Allow binding a specific TCP port (ABI v4+).
    pub fn allow_tcp_bind(mut self, port: u16) -> Self {
        self.net_rules.push((port, ACCESS_NET_BIND_TCP));
        self
    }

    /// Allow connecting to a specific TCP port (ABI v4+).
    pub fn allow_tcp_connect(mut self, port: u16) -> Self {
        self.net_rules.push((port, ACCESS_NET_CONNECT_TCP));
        self
    }

    /// Allow a range of TCP ports (inclusive) for the given net access mask.
    pub fn allow_tcp_range(mut self, start: u16, end: u16, access: u64) -> Self {
        for port in start..=end {
            self.net_rules.push((port, access));
        }
        self
    }

    /// Enforce this ruleset on the current thread (setting `PR_SET_NO_NEW_PRIVS` first).
    /// Returns `Ok(LandlockStatus::Unsupported)` if the kernel has Landlock disabled.
    pub fn restrict_self(&self) -> Result<LandlockStatus, CapError> {
        let Some(abi) = abi_version() else {
            return Ok(LandlockStatus::Unsupported);
        };
        self.restrict_self_with_abi(abi)
    }

    /// Enforce this ruleset targeting a specific (already-probed or capped) ABI version.
    pub fn restrict_self_with_abi(&self, abi: u32) -> Result<LandlockStatus, CapError> {
        if abi == 0 {
            return Ok(LandlockStatus::Unsupported);
        }
        let handled_fs = self.handled_fs & fs_mask_for_abi(abi);
        let handled_net = self.handled_net & net_mask_for_abi(abi);
        let scoped = self.scoped & scope_mask_for_abi(abi);

        if handled_fs == 0 && handled_net == 0 && scoped == 0 {
            return Ok(LandlockStatus::Enforced { abi });
        }

        let attr = LandlockRulesetAttr {
            handled_access_fs: handled_fs,
            handled_access_net: handled_net,
            scoped,
            quiet_access_fs: 0,
            quiet_access_net: 0,
            quiet_scoped: 0,
        };
        let attr_size = attr_size_for_abi(abi);

        let ruleset_fd = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                &attr as *const LandlockRulesetAttr,
                attr_size,
                0u32,
            )
        };
        if ruleset_fd < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOSYS)
                || err.raw_os_error() == Some(libc::EOPNOTSUPP)
            {
                return Ok(LandlockStatus::Unsupported);
            }
            return Err(CapError::Landlock(format!(
                "landlock_create_ruleset(abi={abi}) failed: {err}"
            )));
        }
        let ruleset_fd = unsafe { OwnedFd::from_raw_fd(ruleset_fd as RawFd) };

        if handled_fs != 0 {
            for (path, raw_access, ignore_missing) in &self.path_rules {
                let Some(path_fd) = open_path_fd(path, *ignore_missing)? else {
                    continue;
                };
                let is_dir = fd_is_dir(path_fd.as_raw_fd())?;
                let mut allowed = *raw_access & handled_fs;
                if !is_dir {
                    allowed &= ACCESS_FS_FILE_ONLY_MASK;
                }
                if allowed == 0 {
                    continue;
                }
                let rule = LandlockPathBeneathAttr {
                    allowed_access: allowed,
                    parent_fd: path_fd.as_raw_fd(),
                };
                let rc = unsafe {
                    libc::syscall(
                        SYS_LANDLOCK_ADD_RULE,
                        ruleset_fd.as_raw_fd(),
                        LANDLOCK_RULE_PATH_BENEATH,
                        &rule as *const LandlockPathBeneathAttr,
                        0u32,
                    )
                };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    return Err(CapError::Landlock(format!(
                        "landlock_add_rule(path={}) failed: {err}",
                        path.display()
                    )));
                }
            }
        }

        if handled_net != 0 {
            for &(port, raw_access) in &self.net_rules {
                let allowed = raw_access & handled_net;
                if allowed == 0 {
                    continue;
                }
                let rule = LandlockNetPortAttr {
                    allowed_access: allowed,
                    port: u64::from(port),
                };
                let rc = unsafe {
                    libc::syscall(
                        SYS_LANDLOCK_ADD_RULE,
                        ruleset_fd.as_raw_fd(),
                        LANDLOCK_RULE_NET_PORT,
                        &rule as *const LandlockNetPortAttr,
                        0u32,
                    )
                };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    return Err(CapError::Landlock(format!(
                        "landlock_add_rule(port={port}) failed: {err}"
                    )));
                }
            }
        }

        // PR_SET_NO_NEW_PRIVS is required on ABI v1..v10 and harmless on v11.
        let nnp = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if nnp != 0 {
            let err = io::Error::last_os_error();
            return Err(CapError::Landlock(format!(
                "prctl(PR_SET_NO_NEW_PRIVS) failed: {err}"
            )));
        }

        let rflags = self.restrict_flags & restrict_flags_for_abi(abi);
        let rc = unsafe {
            libc::syscall(
                SYS_LANDLOCK_RESTRICT_SELF,
                ruleset_fd.as_raw_fd(),
                rflags,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            return Err(CapError::Landlock(format!(
                "landlock_restrict_self(flags={rflags:#x}) failed: {err}"
            )));
        }

        Ok(LandlockStatus::Enforced { abi })
    }
}

fn open_path_fd(path: &Path, ignore_missing: bool) -> Result<Option<OwnedFd>, CapError> {
    let cpath = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        CapError::Landlock(format!("interior NUL in path: {}", path.display()))
    })?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if ignore_missing
            && matches!(
                err.raw_os_error(),
                Some(libc::ENOENT) | Some(libc::ENOTDIR)
            )
        {
            return Ok(None);
        }
        return Err(CapError::Landlock(format!(
            "open(O_PATH, {}) failed: {err}",
            path.display()
        )));
    }
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

fn fd_is_dir(fd: RawFd) -> Result<bool, CapError> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    if rc < 0 {
        return Err(CapError::Landlock(format!(
            "fstat(O_PATH fd) failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok((st.st_mode & libc::S_IFMT) == libc::S_IFDIR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_masks_degrade_monotonically() {
        for abi in 1..=11 {
            assert!(fs_mask_for_abi(abi) >= fs_mask_for_abi(abi - 1));
            assert!(net_mask_for_abi(abi) >= net_mask_for_abi(abi - 1));
            assert!(scope_mask_for_abi(abi) >= scope_mask_for_abi(abi - 1));
        }
        assert_eq!(net_mask_for_abi(3), 0);
        assert_ne!(net_mask_for_abi(4), 0);
        assert_eq!(scope_mask_for_abi(5), 0);
        assert_ne!(scope_mask_for_abi(6), 0);
        assert_eq!(attr_size_for_abi(1), 8);
        assert_eq!(attr_size_for_abi(4), 16);
        assert_eq!(attr_size_for_abi(6), 24);
        assert_eq!(attr_size_for_abi(10), 48);
        assert_eq!(attr_size_for_abi(11), 48);
    }

    #[test]
    fn host_probe_returns_valid_abi_or_none() {
        if let Some(abi) = abi_version() {
            assert!(abi >= 1);
        }
    }
}
