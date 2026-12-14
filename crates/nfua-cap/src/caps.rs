//! Pure-Rust Linux capabilities (`capget`/`capset`/`PR_CAPBSET_DROP`) and
//! process memory hardening (`PR_SET_DUMPABLE=0`, `RLIMIT_CORE`).

use std::io;

use crate::CapError;

const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
const PR_CAPBSET_READ: libc::c_int = 23;
const PR_CAPBSET_DROP: libc::c_int = 24;
const PR_CAP_AMBIENT: libc::c_int = 47;
const PR_CAP_AMBIENT_CLEAR_ALL: libc::c_ulong = 4;

#[cfg(target_arch = "x86_64")]
const SYS_CAPGET: libc::c_long = 125;
#[cfg(target_arch = "x86_64")]
const SYS_CAPSET: libc::c_long = 126;

#[cfg(target_arch = "aarch64")]
const SYS_CAPGET: libc::c_long = 90;
#[cfg(target_arch = "aarch64")]
const SYS_CAPSET: libc::c_long = 91;

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct UserCapHeader {
    version: u32,
    pid: libc::c_int,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct UserCapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// Linux POSIX capability identifiers.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cap {
    Chown = 0,
    DacOverride = 1,
    DacReadSearch = 2,
    Fowner = 3,
    Fsetid = 4,
    Kill = 5,
    Setgid = 6,
    Setuid = 7,
    Setpcap = 8,
    LinuxImmutable = 9,
    NetBindService = 10,
    NetBroadcast = 11,
    NetAdmin = 12,
    NetRaw = 13,
    IpcLock = 14,
    IpcOwner = 15,
    SysModule = 16,
    SysRawio = 17,
    SysChroot = 18,
    SysPtrace = 19,
    SysPacct = 20,
    SysAdmin = 21,
    SysBoot = 22,
    SysNice = 23,
    SysResource = 24,
    SysTime = 25,
    SysTtyConfig = 26,
    Mknod = 27,
    Lease = 28,
    AuditWrite = 29,
    AuditControl = 30,
    Setfcap = 31,
    MacOverride = 32,
    MacAdmin = 33,
    Syslog = 34,
    WakeAlarm = 35,
    BlockSuspend = 36,
    AuditRead = 37,
    Perfmon = 38,
    Bpf = 39,
    CheckpointRestore = 40,
}

impl Cap {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_uppercase().as_str() {
            "CAP_CHOWN" | "CHOWN" => Some(Self::Chown),
            "CAP_DAC_OVERRIDE" | "DAC_OVERRIDE" => Some(Self::DacOverride),
            "CAP_DAC_READ_SEARCH" | "DAC_READ_SEARCH" => Some(Self::DacReadSearch),
            "CAP_FOWNER" | "FOWNER" => Some(Self::Fowner),
            "CAP_FSETID" | "FSETID" => Some(Self::Fsetid),
            "CAP_KILL" | "KILL" => Some(Self::Kill),
            "CAP_SETGID" | "SETGID" => Some(Self::Setgid),
            "CAP_SETUID" | "SETUID" => Some(Self::Setuid),
            "CAP_SETPCAP" | "SETPCAP" => Some(Self::Setpcap),
            "CAP_LINUX_IMMUTABLE" | "LINUX_IMMUTABLE" => Some(Self::LinuxImmutable),
            "CAP_NET_BIND_SERVICE" | "NET_BIND_SERVICE" => Some(Self::NetBindService),
            "CAP_NET_BROADCAST" | "NET_BROADCAST" => Some(Self::NetBroadcast),
            "CAP_NET_ADMIN" | "NET_ADMIN" => Some(Self::NetAdmin),
            "CAP_NET_RAW" | "NET_RAW" => Some(Self::NetRaw),
            "CAP_IPC_LOCK" | "IPC_LOCK" => Some(Self::IpcLock),
            "CAP_IPC_OWNER" | "IPC_OWNER" => Some(Self::IpcOwner),
            "CAP_SYS_MODULE" | "SYS_MODULE" => Some(Self::SysModule),
            "CAP_SYS_RAWIO" | "SYS_RAWIO" => Some(Self::SysRawio),
            "CAP_SYS_CHROOT" | "SYS_CHROOT" => Some(Self::SysChroot),
            "CAP_SYS_PTRACE" | "SYS_PTRACE" => Some(Self::SysPtrace),
            "CAP_SYS_PACCT" | "SYS_PACCT" => Some(Self::SysPacct),
            "CAP_SYS_ADMIN" | "SYS_ADMIN" => Some(Self::SysAdmin),
            "CAP_SYS_BOOT" | "SYS_BOOT" => Some(Self::SysBoot),
            "CAP_SYS_NICE" | "SYS_NICE" => Some(Self::SysNice),
            "CAP_SYS_RESOURCE" | "SYS_RESOURCE" => Some(Self::SysResource),
            "CAP_SYS_TIME" | "SYS_TIME" => Some(Self::SysTime),
            "CAP_SYS_TTY_CONFIG" | "SYS_TTY_CONFIG" => Some(Self::SysTtyConfig),
            "CAP_MKNOD" | "MKNOD" => Some(Self::Mknod),
            "CAP_LEASE" | "LEASE" => Some(Self::Lease),
            "CAP_AUDIT_WRITE" | "AUDIT_WRITE" => Some(Self::AuditWrite),
            "CAP_AUDIT_CONTROL" | "AUDIT_CONTROL" => Some(Self::AuditControl),
            "CAP_SETFCAP" | "SETFCAP" => Some(Self::Setfcap),
            "CAP_MAC_OVERRIDE" | "MAC_OVERRIDE" => Some(Self::MacOverride),
            "CAP_MAC_ADMIN" | "MAC_ADMIN" => Some(Self::MacAdmin),
            "CAP_SYSLOG" | "SYSLOG" => Some(Self::Syslog),
            "CAP_WAKE_ALARM" | "WAKE_ALARM" => Some(Self::WakeAlarm),
            "CAP_BLOCK_SUSPEND" | "BLOCK_SUSPEND" => Some(Self::BlockSuspend),
            "CAP_AUDIT_READ" | "AUDIT_READ" => Some(Self::AuditRead),
            "CAP_PERFMON" | "PERFMON" => Some(Self::Perfmon),
            "CAP_BPF" | "BPF" => Some(Self::Bpf),
            "CAP_CHECKPOINT_RESTORE" | "CHECKPOINT_RESTORE" => Some(Self::CheckpointRestore),
            _ => None,
        }
    }

    pub const fn bit(self) -> u64 {
        1u64 << (self as u32)
    }
}

/// Snapshot of the current thread's capability sets as 64-bit masks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapSets {
    pub effective: u64,
    pub permitted: u64,
    pub inheritable: u64,
}

/// Query the current thread's capability sets via `capget(2)` v3.
pub fn current_caps() -> Result<CapSets, CapError> {
    let mut hdr = UserCapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut data = [UserCapData::default(); 2];
    let rc = unsafe { libc::syscall(SYS_CAPGET, &mut hdr as *mut UserCapHeader, data.as_mut_ptr()) };
    if rc != 0 {
        return Err(CapError::Caps(format!(
            "capget failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(CapSets {
        effective: u64::from(data[0].effective) | (u64::from(data[1].effective) << 32),
        permitted: u64::from(data[0].permitted) | (u64::from(data[1].permitted) << 32),
        inheritable: u64::from(data[0].inheritable) | (u64::from(data[1].inheritable) << 32),
    })
}

/// Drop all capabilities except those listed in `keep` (intersected with the
/// thread's currently permitted set). Also clears ambient and inheritable sets
/// and drops disallowed capabilities from the bounding set when `CAP_SETPCAP`
/// is held.
pub fn retain_only(keep: &[Cap]) -> Result<(), CapError> {
    let keep_mask: u64 = keep.iter().fold(0u64, |acc, c| acc | c.bit());

    // Best-effort clear ambient capabilities.
    unsafe {
        libc::prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0);
    }

    let cur = current_caps()?;

    // Drop disallowed caps from the bounding set if we currently hold CAP_SETPCAP.
    if (cur.effective & Cap::Setpcap.bit()) != 0 {
        let last_cap = read_last_cap().unwrap_or(Cap::CheckpointRestore as u32);
        for cap_num in 0..=last_cap {
            if cap_num < 64 && (keep_mask & (1u64 << cap_num)) != 0 {
                continue;
            }
            let in_bset = unsafe { libc::prctl(PR_CAPBSET_READ, cap_num as libc::c_ulong, 0, 0, 0) };
            if in_bset == 1 {
                let rc = unsafe { libc::prctl(PR_CAPBSET_DROP, cap_num as libc::c_ulong, 0, 0, 0) };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::EINVAL) {
                        return Err(CapError::Caps(format!(
                            "prctl(PR_CAPBSET_DROP, {cap_num}) failed: {err}"
                        )));
                    }
                }
            }
        }
    }

    let next_permitted = cur.permitted & keep_mask;
    let next_effective = cur.effective & next_permitted;

    let mut hdr = UserCapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let data = [
        UserCapData {
            effective: (next_effective & 0xffff_ffff) as u32,
            permitted: (next_permitted & 0xffff_ffff) as u32,
            inheritable: 0,
        },
        UserCapData {
            effective: (next_effective >> 32) as u32,
            permitted: (next_permitted >> 32) as u32,
            inheritable: 0,
        },
    ];
    let rc = unsafe { libc::syscall(SYS_CAPSET, &mut hdr as *mut UserCapHeader, data.as_ptr()) };
    if rc != 0 {
        return Err(CapError::Caps(format!(
            "capset failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

/// Drop all capabilities from the current thread.
pub fn drop_all() -> Result<(), CapError> {
    retain_only(&[])
}

/// Set `PR_SET_DUMPABLE=0` and `RLIMIT_CORE=0` so secrets in process memory
/// cannot be read via `ptrace`/core dumps.
pub fn harden_process_memory() -> Result<(), CapError> {
    let rc = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    if rc != 0 {
        return Err(CapError::Caps(format!(
            "prctl(PR_SET_DUMPABLE, 0) failed: {}",
            io::Error::last_os_error()
        )));
    }
    set_rlimit_core(0)
}

/// Set `RLIMIT_CORE` soft and hard limits to `bytes` (use `1` in crash/seccomp
/// tests to suppress core dump creation and journal pollution).
pub fn set_rlimit_core(bytes: u64) -> Result<(), CapError> {
    let rl = libc::rlimit {
        rlim_cur: bytes,
        rlim_max: bytes,
    };
    let rc = unsafe { libc::setrlimit(libc::RLIMIT_CORE, &rl) };
    if rc != 0 {
        return Err(CapError::Caps(format!(
            "setrlimit(RLIMIT_CORE, {bytes}) failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

fn read_last_cap() -> Option<u32> {
    std::fs::read_to_string("/proc/sys/kernel/cap_last_cap")
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cap_names() {
        assert_eq!(Cap::from_name("CAP_NET_ADMIN"), Some(Cap::NetAdmin));
        assert_eq!(Cap::from_name("bpf"), Some(Cap::Bpf));
        assert_eq!(Cap::from_name("CAP_PERFMON"), Some(Cap::Perfmon));
        assert_eq!(Cap::from_name("UNKNOWN"), None);
    }

    #[test]
    fn current_caps_and_drop_all_work_unprivileged() {
        let caps = current_caps().expect("capget");
        // Unprivileged test process usually has 0 caps, and dropping to [] must succeed.
        assert_eq!(caps.effective & !caps.permitted, 0);
        drop_all().expect("drop_all");
    }
}
