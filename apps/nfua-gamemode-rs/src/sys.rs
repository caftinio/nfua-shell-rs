//! Low-level Linux/POSIX syscall wrappers (zero external crate dependencies).
//!
//! Covers process signals, `flock`, CPU affinity (`sched_getaffinity` /
//! `sched_setaffinity`), thread nice values (`getpriority` / `setpriority`,
//! `RLIMIT_NICE`), `PR_SET_PDEATHSIG`, `fsync` + directory fsync,
//! `execvp`, `poll`, and `mktime` / `lgamma`.

use std::collections::BTreeSet;
use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

pub const SIGHUP: c_int = 1;
pub const SIGINT: c_int = 2;
pub const SIGQUIT: c_int = 3;
pub const SIGTERM: c_int = 15;
pub const SIGCONT: c_int = 18;
pub const SIGSTOP: c_int = 19;

const LOCK_EX: c_int = 2;
const LOCK_NB: c_int = 4;
const LOCK_UN: c_int = 8;

const PR_SET_PDEATHSIG: c_int = 1;
const PRIO_PROCESS: c_int = 0;
const RLIMIT_NICE: c_int = 13;
const CAP_SYS_NICE: u32 = 23;
const SC_CLK_TCK: c_int = 2;
const CPU_SET_WORDS: usize = 16; // 1024 CPUs = 128 bytes
const CPU_SET_BYTES: usize = CPU_SET_WORDS * std::mem::size_of::<u64>();

pub const POLLIN: i16 = 0x0001;

#[repr(C)]
pub struct PollFd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}

#[repr(C)]
struct Tm {
    tm_sec: c_int,
    tm_min: c_int,
    tm_hour: c_int,
    tm_mday: c_int,
    tm_mon: c_int,
    tm_year: c_int,
    tm_wday: c_int,
    tm_yday: c_int,
    tm_isdst: c_int,
    tm_gmtoff: c_long,
    tm_zone: *const c_char,
}

#[repr(C)]
struct SigAction {
    sa_handler: usize,
    sa_flags: c_ulong,
    sa_restorer: usize,
    sa_mask: [u64; 16],
}

extern "C" {
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn getpriority(which: c_int, who: c_uint) -> c_int;
    fn setpriority(which: c_int, who: c_uint, prio: c_int) -> c_int;
    fn getrlimit(resource: c_int, rlim: *mut [u64; 2]) -> c_int;
    fn geteuid() -> u32;
    fn __errno_location() -> *mut c_int;
    fn flock(fd: c_int, op: c_int) -> c_int;
    fn sched_getaffinity(pid: c_int, cpusetsize: usize, mask: *mut u64) -> c_int;
    fn sched_setaffinity(pid: c_int, cpusetsize: usize, mask: *const u64) -> c_int;
    fn prctl(option: c_int, arg2: c_ulong, arg3: c_ulong, arg4: c_ulong, arg5: c_ulong) -> c_int;
    fn sysconf(name: c_int) -> c_long;
    fn getuid() -> u32;
    fn getppid() -> c_int;
    fn execvp(file: *const c_char, argv: *const *const c_char) -> c_int;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    fn sigaction(signum: c_int, act: *const SigAction, oldact: *mut SigAction) -> c_int;
    fn mktime(tm: *mut Tm) -> c_long;
    fn lgamma(x: f64) -> f64;
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
}

pub fn c_lgamma(x: f64) -> f64 {
    // SAFETY: `lgamma` is a pure C math function taking an f64.
    unsafe { lgamma(x) }
}

pub fn dl_open(name: &str) -> *mut c_void {
    let Ok(c) = CString::new(name) else {
        return std::ptr::null_mut();
    };
    const RTLD_LAZY: c_int = 1;
    // SAFETY: `c` is NUL-terminated.
    unsafe { dlopen(c.as_ptr(), RTLD_LAZY) }
}

pub fn dl_sym(handle: *mut c_void, sym: &str) -> *mut c_void {
    if handle.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(c) = CString::new(sym) else {
        return std::ptr::null_mut();
    };
    // SAFETY: `handle` is non-null from `dlopen` and `c` is NUL-terminated.
    unsafe { dlsym(handle, c.as_ptr()) }
}

pub fn dl_close(handle: *mut c_void) {
    if !handle.is_null() {
        // SAFETY: `handle` came from `dlopen`.
        unsafe {
            let _ = dlclose(handle);
        }
    }
}

pub fn real_uid() -> u32 {
    // SAFETY: `getuid` has no preconditions.
    unsafe { getuid() }
}

pub fn parent_pid() -> u32 {
    // SAFETY: `getppid` has no preconditions.
    let p = unsafe { getppid() };
    if p > 0 { p as u32 } else { 0 }
}

pub fn clk_tck() -> f64 {
    // SAFETY: `sysconf(_SC_CLK_TCK)` is safe.
    let v = unsafe { sysconf(SC_CLK_TCK) };
    if v > 0 { v as f64 } else { 100.0 }
}

pub fn num_cpus() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// Real home directory from `/etc/passwd` for the current real UID (mirrors `pwd.getpwuid(os.getuid()).pw_dir`).
pub fn passwd_home() -> PathBuf {
    let uid_str = real_uid().to_string();
    if let Ok(content) = fs::read_to_string("/etc/passwd") {
        for line in content.lines() {
            let mut parts = line.split(':');
            let _user = parts.next();
            let _pw = parts.next();
            let uid = parts.next();
            let _gid = parts.next();
            let _gecos = parts.next();
            let home = parts.next();
            if uid == Some(uid_str.as_str()) {
                if let Some(h) = home {
                    if !h.is_empty() {
                        return PathBuf::from(h);
                    }
                }
            }
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn send_signal(pid: u32, sig: c_int) -> io::Result<()> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"));
    }
    // SAFETY: `kill` is safe for a positive pid.
    let rc = unsafe { kill(pid as c_int, sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// True for a running process (a zombie or dead process counts as gone).
pub fn alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` probes existence without delivering a signal.
    if unsafe { kill(pid as c_int, 0) } != 0 {
        return false;
    }
    if let Ok(st) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        if let Some(rp) = st.rfind(')') {
            if let Some(state_ch) = st.as_bytes().get(rp + 2) {
                return *state_ch != b'Z' && *state_ch != b'X';
            }
        }
    }
    true
}

pub fn get_affinity(tid: u32) -> Option<BTreeSet<usize>> {
    if tid > i32::MAX as u32 {
        return None;
    }
    let mut words = [0u64; CPU_SET_WORDS];
    // SAFETY: `words` is valid 128-byte storage matching `CPU_SET_BYTES`.
    let rc = unsafe { sched_getaffinity(tid as c_int, CPU_SET_BYTES, words.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let mut out = BTreeSet::new();
    for (wi, &w) in words.iter().enumerate() {
        if w == 0 {
            continue;
        }
        for bit in 0..64 {
            if (w & (1u64 << bit)) != 0 {
                out.insert(wi * 64 + bit);
            }
        }
    }
    Some(out)
}

pub fn set_affinity(tid: u32, cpus: &BTreeSet<usize>) -> bool {
    if tid > i32::MAX as u32 || cpus.is_empty() {
        return false;
    }
    let mut words = [0u64; CPU_SET_WORDS];
    for &c in cpus {
        let wi = c / 64;
        let bit = c % 64;
        if wi < CPU_SET_WORDS {
            words[wi] |= 1u64 << bit;
        }
    }
    // SAFETY: `words` is valid 128-byte storage matching `CPU_SET_BYTES`.
    unsafe { sched_setaffinity(tid as c_int, CPU_SET_BYTES, words.as_ptr()) == 0 }
}

/// Nice value of one thread (`getpriority(PRIO_PROCESS, tid)`; on Linux a TID
/// addresses a single thread). `None` when the thread is gone or not readable.
pub fn get_nice(tid: u32) -> Option<i32> {
    if tid == 0 || tid > i32::MAX as u32 {
        return None;
    }
    // SAFETY: `__errno_location` returns this thread's errno slot; -1 is a valid
    // nice value, so errno must be cleared first to tell it from an error.
    unsafe {
        *__errno_location() = 0;
        let v = getpriority(PRIO_PROCESS, tid as c_uint);
        if v == -1 && *__errno_location() != 0 {
            return None;
        }
        Some(v)
    }
}

/// Set the nice value of one thread. Raising nice is always allowed for an own
/// thread; lowering it needs `CAP_SYS_NICE` or room under `RLIMIT_NICE`
/// (`EACCES` / `EPERM` otherwise, returned as the error).
pub fn set_nice(tid: u32, nice: i32) -> io::Result<()> {
    if tid == 0 || tid > i32::MAX as u32 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid tid"));
    }
    let n = nice.clamp(-20, 19);
    // SAFETY: plain syscall wrapper, no pointers.
    let rc = unsafe { setpriority(PRIO_PROCESS, tid as c_uint, n) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// True when the effective capability set holds `CAP_SYS_NICE` (or we run as root).
pub fn has_cap_sys_nice() -> bool {
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { geteuid() } == 0 {
        return true;
    }
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            let line = s.lines().find(|l| l.starts_with("CapEff:"))?;
            u64::from_str_radix(line["CapEff:".len()..].trim(), 16).ok()
        })
        .is_some_and(|caps| caps & (1u64 << CAP_SYS_NICE) != 0)
}

/// The lowest nice value this process may set on its own threads
/// (`20 - RLIMIT_NICE`, or -20 with `CAP_SYS_NICE`). 20 = it can never lower one.
pub fn nice_floor() -> i32 {
    if has_cap_sys_nice() {
        return -20;
    }
    let mut lim = [0u64; 2];
    // SAFETY: `lim` is a valid `struct rlimit` (two `rlim_t` = u64 on Linux).
    if unsafe { getrlimit(RLIMIT_NICE, &mut lim) } != 0 {
        return 20;
    }
    let cur = lim[0].min(40) as i32;
    (20 - cur).clamp(-20, 20)
}

pub fn set_parent_death_sigterm() {
    // SAFETY: `prctl(PR_SET_PDEATHSIG, SIGTERM)` is always safe on Linux.
    unsafe {
        let _ = prctl(PR_SET_PDEATHSIG, SIGTERM as c_ulong, 0, 0, 0);
    }
}

pub fn poll_fds(fds: &mut [PollFd], timeout_ms: i32) -> c_int {
    // SAFETY: `fds` slice pointer and length are valid.
    unsafe { poll(fds.as_mut_ptr(), fds.len() as c_ulong, timeout_ms) }
}

/// Exclusive `flock` guard released automatically on drop.
pub struct FileLock {
    file: File,
}

impl FileLock {
    pub fn lock_blocking(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        // SAFETY: `file` fd is valid and open.
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { file })
    }

    pub fn try_lock(path: &Path) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        // SAFETY: `file` fd is valid and open.
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
        if rc != 0 {
            return Ok(None);
        }
        Ok(Some(Self { file }))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // SAFETY: `file` fd is valid while `self` is alive.
        unsafe {
            let _ = flock(self.file.as_raw_fd(), LOCK_UN);
        }
    }
}

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Fsync the parent directory of `path` (or `"."` if `path` has no directory component).
pub fn sync_parent_dir(path: &Path) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dfd = File::open(dir)?;
    dfd.sync_all()
}

/// Write `bytes` atomically to `path` with file `sync_all` + parent directory `sync_all` (AUD-84).
pub fn write_atomic_fsync(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(p) = parent {
        fs::create_dir_all(p)?;
    }
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = PathBuf::from(format!("{}.tmp.{}.{}", path.display(), std::process::id(), seq));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    if let Err(e) = (|| -> io::Result<()> {
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })() {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    drop(f);
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    sync_parent_dir(path)?;
    Ok(())
}

/// Replace current process image via `execvp` (used for nested `--run` pass-through).
pub fn execvp_replace(argv: &[String]) -> io::Error {
    if argv.is_empty() {
        return io::Error::new(io::ErrorKind::InvalidInput, "empty argv");
    }
    let c_args: Vec<CString> = match argv.iter().map(|s| CString::new(s.as_str())).collect() {
        Ok(v) => v,
        Err(_) => return io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in argument"),
    };
    let mut ptrs: Vec<*const c_char> = c_args.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    // SAFETY: `ptrs` is NUL-terminated and all strings stay alive across `execvp`.
    unsafe {
        execvp(ptrs[0], ptrs.as_ptr());
    }
    io::Error::last_os_error()
}

/// Convert local calendar components to Unix timestamp (mirrors Python `time.mktime`).
pub fn mktime_local(
    year: i32,
    mon: i32,
    mday: i32,
    hour: i32,
    min: i32,
    sec: i32,
) -> Option<f64> {
    let mut tm = Tm {
        tm_sec: sec,
        tm_min: min,
        tm_hour: hour,
        tm_mday: mday,
        tm_mon: mon - 1,
        tm_year: year - 1900,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: -1,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null(),
    };
    // SAFETY: `tm` is properly initialized `struct tm`.
    let t = unsafe { mktime(&mut tm) };
    if t == -1 { None } else { Some(t as f64) }
}

// ------------------------------------------------------------------ Signals

static CAUGHT_SIG: AtomicI32 = AtomicI32::new(0);
static FORWARD_PID: AtomicI32 = AtomicI32::new(0);

extern "C" fn handle_stop_signal(sig: c_int) {
    CAUGHT_SIG.store(sig, Ordering::SeqCst);
    let child = FORWARD_PID.load(Ordering::SeqCst);
    if child > 0 {
        // SAFETY: `kill` is POSIX async-signal-safe.
        unsafe {
            let _ = kill(child, sig);
        }
    }
}

pub fn install_signal_handlers(sigs: &[c_int]) {
    CAUGHT_SIG.store(0, Ordering::SeqCst);
    let act = SigAction {
        sa_handler: handle_stop_signal as *const () as usize,
        sa_flags: 0, // no SA_RESTART so poll()/sleep() wake promptly
        sa_restorer: 0,
        sa_mask: [0u64; 16],
    };
    for &sig in sigs {
        // SAFETY: `act` is a valid `sigaction` with an async-signal-safe handler.
        unsafe {
            let _ = sigaction(sig, &act, std::ptr::null_mut());
        }
    }
}

pub fn ignore_signals(sigs: &[c_int]) {
    let act = SigAction {
        sa_handler: 1, // SIG_IGN
        sa_flags: 0,
        sa_restorer: 0,
        sa_mask: [0u64; 16],
    };
    for &sig in sigs {
        // SAFETY: `SIG_IGN` is always valid.
        unsafe {
            let _ = sigaction(sig, &act, std::ptr::null_mut());
        }
    }
}

pub fn set_forward_child_pid(pid: u32) {
    FORWARD_PID.store(pid as c_int, Ordering::SeqCst);
}

pub fn clear_forward_child_pid() {
    FORWARD_PID.store(0, Ordering::SeqCst);
}

pub fn caught_signal() -> c_int {
    CAUGHT_SIG.load(Ordering::SeqCst)
}
