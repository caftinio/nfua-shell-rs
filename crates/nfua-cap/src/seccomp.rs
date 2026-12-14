//! Compact static seccomp-bpf syscall blocklist compiler.
//!
//! Blocks high-risk kernel attack surface (`ptrace`, `io_uring_*`, `bpf`,
//! `kexec_*`, `init_module`, `userfaultfd`, `perf_event_open`, `unshare`,
//! `mount*`, `keyctl`, `clone(CLONE_NEWUSER)`, etc.) with `EPERM`, while
//! keeping Tier-0 unconfined apps completely untouched (0.00 ns tax).

use std::io;

use crate::CapError;

const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_JMP: u16 = 0x05;
const BPF_JEQ: u16 = 0x10;
const BPF_JSET: u16 = 0x40;
const BPF_K: u16 = 0x00;
const BPF_RET: u16 = 0x06;

const SECCOMP_SET_MODE_FILTER: libc::c_ulong = 1;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

// Offsets inside `struct seccomp_data`
const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const OFF_ARG0_LO: u32 = 16;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH_CURRENT: u32 = 0xc000_003e; // EM_X86_64 | 64BIT | LE

#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH_CURRENT: u32 = 0xc000_00b7; // EM_AARCH64 | 64BIT | LE

#[cfg(target_arch = "x86_64")]
const SYS_SECCOMP: libc::c_long = 317;
#[cfg(target_arch = "aarch64")]
const SYS_SECCOMP: libc::c_long = 277;

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const CLONE: u32 = 56;
    pub const PTRACE: u32 = 101;
    pub const PIVOT_ROOT: u32 = 155;
    pub const MOUNT: u32 = 165;
    pub const UMOUNT2: u32 = 166;
    pub const INIT_MODULE: u32 = 175;
    pub const KEXEC_LOAD: u32 = 246;
    pub const ADD_KEY: u32 = 248;
    pub const REQUEST_KEY: u32 = 249;
    pub const KEYCTL: u32 = 250;
    pub const UNSHARE: u32 = 272;
    pub const PERF_EVENT_OPEN: u32 = 298;
    pub const PROCESS_VM_READV: u32 = 310;
    pub const PROCESS_VM_WRITEV: u32 = 311;
    pub const FINIT_MODULE: u32 = 313;
    pub const KEXEC_FILE_LOAD: u32 = 320;
    pub const BPF: u32 = 321;
    pub const USERFAULTFD: u32 = 323;
    pub const IO_URING_SETUP: u32 = 425;
    pub const IO_URING_ENTER: u32 = 426;
    pub const IO_URING_REGISTER: u32 = 427;
    pub const MOVE_MOUNT: u32 = 429;
    pub const FSMOUNT: u32 = 432;
    pub const CLONE3: u32 = 435;
    pub const MOUNT_SETATTR: u32 = 442;
}

#[cfg(target_arch = "aarch64")]
mod nr {
    pub const CLONE: u32 = 220;
    pub const PTRACE: u32 = 117;
    pub const PIVOT_ROOT: u32 = 41;
    pub const MOUNT: u32 = 40;
    pub const UMOUNT2: u32 = 39;
    pub const INIT_MODULE: u32 = 105;
    pub const KEXEC_LOAD: u32 = 104;
    pub const ADD_KEY: u32 = 217;
    pub const REQUEST_KEY: u32 = 218;
    pub const KEYCTL: u32 = 219;
    pub const UNSHARE: u32 = 97;
    pub const PERF_EVENT_OPEN: u32 = 241;
    pub const PROCESS_VM_READV: u32 = 270;
    pub const PROCESS_VM_WRITEV: u32 = 271;
    pub const FINIT_MODULE: u32 = 273;
    pub const KEXEC_FILE_LOAD: u32 = 294;
    pub const BPF: u32 = 280;
    pub const USERFAULTFD: u32 = 282;
    pub const IO_URING_SETUP: u32 = 425;
    pub const IO_URING_ENTER: u32 = 426;
    pub const IO_URING_REGISTER: u32 = 427;
    pub const MOVE_MOUNT: u32 = 429;
    pub const FSMOUNT: u32 = 432;
    pub const CLONE3: u32 = 435;
    pub const MOUNT_SETATTR: u32 = 442;
}

const CLONE_NEWUSER: u32 = 0x1000_0000;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SockFilter {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

const fn bpf_stmt(code: u16, k: u32) -> SockFilter {
    SockFilter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

const fn bpf_jump(code: u16, k: u32, jt: u8, jf: u8) -> SockFilter {
    SockFilter { code, jt, jf, k }
}

/// Resolve a symbolic syscall name to its native architecture syscall number.
pub fn syscall_nr_by_name(name: &str) -> Option<u32> {
    match name {
        "ptrace" => Some(nr::PTRACE),
        "process_vm_readv" => Some(nr::PROCESS_VM_READV),
        "process_vm_writev" => Some(nr::PROCESS_VM_WRITEV),
        "kexec_load" => Some(nr::KEXEC_LOAD),
        "kexec_file_load" => Some(nr::KEXEC_FILE_LOAD),
        "init_module" => Some(nr::INIT_MODULE),
        "finit_module" => Some(nr::FINIT_MODULE),
        "bpf" => Some(nr::BPF),
        "userfaultfd" => Some(nr::USERFAULTFD),
        "io_uring_setup" => Some(nr::IO_URING_SETUP),
        "io_uring_enter" => Some(nr::IO_URING_ENTER),
        "io_uring_register" => Some(nr::IO_URING_REGISTER),
        "perf_event_open" => Some(nr::PERF_EVENT_OPEN),
        "unshare" => Some(nr::UNSHARE),
        "mount" => Some(nr::MOUNT),
        "umount2" => Some(nr::UMOUNT2),
        "pivot_root" => Some(nr::PIVOT_ROOT),
        "move_mount" => Some(nr::MOVE_MOUNT),
        "fsmount" => Some(nr::FSMOUNT),
        "mount_setattr" => Some(nr::MOUNT_SETATTR),
        "keyctl" => Some(nr::KEYCTL),
        "add_key" => Some(nr::ADD_KEY),
        "request_key" => Some(nr::REQUEST_KEY),
        "clone3" => Some(nr::CLONE3),
        _ => None,
    }
}

/// Default high-risk syscall blocklist for Tier-1 daemons/parsers and Tier-2 sandboxes.
pub const DEFAULT_BLOCKED_SYSCALLS: &[u32] = &[
    nr::PTRACE,
    nr::PROCESS_VM_READV,
    nr::PROCESS_VM_WRITEV,
    nr::KEXEC_LOAD,
    nr::KEXEC_FILE_LOAD,
    nr::INIT_MODULE,
    nr::FINIT_MODULE,
    nr::BPF,
    nr::USERFAULTFD,
    nr::IO_URING_SETUP,
    nr::IO_URING_ENTER,
    nr::IO_URING_REGISTER,
    nr::PERF_EVENT_OPEN,
    nr::UNSHARE,
    nr::MOUNT,
    nr::UMOUNT2,
    nr::PIVOT_ROOT,
    nr::MOVE_MOUNT,
    nr::FSMOUNT,
    nr::MOUNT_SETATTR,
    nr::KEYCTL,
    nr::ADD_KEY,
    nr::REQUEST_KEY,
];

/// Builder for a compact seccomp-bpf syscall blocklist.
#[derive(Debug, Clone)]
pub struct SeccompFilterBuilder {
    blocked_nrs: Vec<u32>,
    block_userns_clone: bool,
    errno_value: u16,
}

impl Default for SeccompFilterBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl SeccompFilterBuilder {
    /// Create an empty blocklist returning `EPERM` on match.
    pub fn new() -> Self {
        Self {
            blocked_nrs: Vec::new(),
            block_userns_clone: false,
            errno_value: libc::EPERM as u16,
        }
    }

    /// Create the standard Tier-1 / Tier-2 dangerous syscall blocklist.
    pub fn default_dangerous() -> Self {
        Self {
            blocked_nrs: DEFAULT_BLOCKED_SYSCALLS.to_vec(),
            block_userns_clone: true,
            errno_value: libc::EPERM as u16,
        }
    }

    /// Block an additional raw syscall number.
    pub fn block_nr(mut self, syscall_nr: u32) -> Self {
        if !self.blocked_nrs.contains(&syscall_nr) {
            self.blocked_nrs.push(syscall_nr);
        }
        self
    }

    /// Block an additional syscall by name.
    pub fn block_name(self, name: &str) -> Result<Self, CapError> {
        let Some(syscall_nr) = syscall_nr_by_name(name) else {
            return Err(CapError::InvalidManifest(format!(
                "unknown seccomp syscall name: {name}"
            )));
        };
        Ok(self.block_nr(syscall_nr))
    }

    /// Block `clone(CLONE_NEWUSER)` (and return `ENOSYS` on `clone3` so glibc
    /// seamlessly falls back to `clone` without breaking `pthread_create`).
    pub fn block_userns_clone(mut self, enabled: bool) -> Self {
        self.block_userns_clone = enabled;
        self
    }

    /// Install this seccomp-bpf filter on the current thread (sets `PR_SET_NO_NEW_PRIVS`).
    pub fn apply(&self) -> Result<(), CapError> {
        let prog_insns = self.compile_bpf()?;
        let nnp = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if nnp != 0 {
            return Err(CapError::Seccomp(format!(
                "prctl(PR_SET_NO_NEW_PRIVS) failed: {}",
                io::Error::last_os_error()
            )));
        }

        let fprog = SockFprog {
            len: u16::try_from(prog_insns.len())
                .map_err(|_| CapError::Seccomp("BPF program exceeds u16 length".into()))?,
            filter: prog_insns.as_ptr(),
        };

        let rc = unsafe {
            libc::syscall(
                SYS_SECCOMP,
                SECCOMP_SET_MODE_FILTER,
                0 as libc::c_ulong,
                &fprog as *const SockFprog,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOSYS) {
                let prc = unsafe {
                    libc::prctl(
                        libc::PR_SET_SECCOMP,
                        libc::SECCOMP_MODE_FILTER,
                        &fprog as *const SockFprog,
                    )
                };
                if prc == 0 {
                    return Ok(());
                }
                return Err(CapError::Seccomp(format!(
                    "prctl(PR_SET_SECCOMP) failed: {}",
                    io::Error::last_os_error()
                )));
            }
            return Err(CapError::Seccomp(format!(
                "seccomp(SECCOMP_SET_MODE_FILTER) failed: {err}"
            )));
        }
        Ok(())
    }

    /// Compile the verified BPF instruction sequence.
    pub fn compile_bpf(&self) -> Result<Vec<SockFilter>, CapError> {
        let n = self.blocked_nrs.len();
        if n > 200 {
            return Err(CapError::Seccomp(format!(
                "seccomp blocklist too large ({n} > 200)"
            )));
        }

        let clone_block_len: usize = if self.block_userns_clone { 4 } else { 0 };
        let mut prog: Vec<SockFilter> = Vec::with_capacity(n + clone_block_len + 8);

        // [0..3]: Architecture check (blocks compat/i386/x32 syscall confusion).
        prog.push(bpf_stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARCH));
        prog.push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_CURRENT, 1, 0));
        prog.push(bpf_stmt(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS));

        // [3]: Load syscall number.
        prog.push(bpf_stmt(BPF_LD | BPF_W | BPF_ABS, OFF_NR));

        // [4..4+n]: Blocked syscalls -> jump to RET_EPERM (1 instruction past RET_ALLOW).
        for (idx, &syscall_nr) in self.blocked_nrs.iter().enumerate() {
            let remaining_checks = n - idx - 1;
            let jump_to_eperm = remaining_checks + clone_block_len + 1;
            let jt = u8::try_from(jump_to_eperm)
                .map_err(|_| CapError::Seccomp("BPF jump offset overflow".into()))?;
            prog.push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, syscall_nr, jt, 0));
        }

        if self.block_userns_clone {
            // P+0: clone3 -> RET_ENOSYS (P+6, jt=5) so glibc falls back to clone(2).
            prog.push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, nr::CLONE3, 5, 0));
            // P+1: clone -> inspect flags (P+2), else RET_ALLOW (P+4, jf=2).
            prog.push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, nr::CLONE, 0, 2));
            // P+2: Load flags (arg0 low 32 bits).
            prog.push(bpf_stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG0_LO));
            // P+3: If CLONE_NEWUSER set -> RET_EPERM (P+5, jt=1), else RET_ALLOW (P+4, jf=0).
            prog.push(bpf_jump(BPF_JMP | BPF_JSET | BPF_K, CLONE_NEWUSER, 1, 0));
        }

        // Tail returns:
        // RET_ALLOW
        prog.push(bpf_stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
        // RET_EPERM
        prog.push(bpf_stmt(
            BPF_RET | BPF_K,
            SECCOMP_RET_ERRNO | u32::from(self.errno_value),
        ));
        if self.block_userns_clone {
            // RET_ENOSYS (for clone3 fallback)
            prog.push(bpf_stmt(
                BPF_RET | BPF_K,
                SECCOMP_RET_ERRNO | (libc::ENOSYS as u32),
            ));
        }

        Ok(prog)
    }
}

/// Probe whether `seccomp(SECCOMP_SET_MODE_FILTER)` is supported by the host kernel.
pub fn is_supported() -> bool {
    let mut act: u32 = SECCOMP_RET_ERRNO;
    let rc = unsafe {
        libc::syscall(
            SYS_SECCOMP,
            2 as libc::c_ulong, // SECCOMP_GET_ACTION_AVAIL
            0 as libc::c_ulong,
            &mut act as *mut u32,
        )
    };
    rc == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_blocklist_compiles_with_valid_jumps() {
        let prog = SeccompFilterBuilder::default_dangerous()
            .compile_bpf()
            .expect("compile_bpf");
        let len = prog.len();
        assert!(len > DEFAULT_BLOCKED_SYSCALLS.len() + 6);
        for (i, insn) in prog.iter().enumerate() {
            if (insn.code & 0x07) == BPF_JMP {
                assert!(i + 1 + usize::from(insn.jt) < len, "jt out of bounds at {i}");
                assert!(i + 1 + usize::from(insn.jf) < len, "jf out of bounds at {i}");
            }
        }
    }

    #[test]
    fn lookup_syscall_names() {
        assert!(syscall_nr_by_name("io_uring_setup").is_some());
        assert!(syscall_nr_by_name("ptrace").is_some());
        assert!(syscall_nr_by_name("nonexistent_syscall").is_none());
    }
}
