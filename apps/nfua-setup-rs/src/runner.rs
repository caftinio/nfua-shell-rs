//! The streaming install engine.
//!
//! [`run_install`] validates the plan, then runs the steps of [`STAGES`] in order, sending a
//! [`ProgressEvent`] for every change (the wizard draws them, the CLI prints them). Every
//! program call goes through an [`Exec`]: [`RealExec`] runs it, [`DryExec`] only records it, so a
//! dry run walks the very same code path without writing anything.
//!
//! Safety:
//! - the plan must pass [`validate_plan`];
//! - real runs need root and refuse to start in an automation environment (agent-session
//!   variables or neutral markers, see `agent_gate`, or `NFUA_TEST` set);
//! - every mount goes through a [`MountGuard`] that unmounts in reverse order on success, error
//!   and panic (a panic hook also covers `panic = "abort"` builds).

use crate::plan::{validate_plan, BootMode, InstallPlan, RootFs, TargetMode};
use crate::postinstall::{self as pi, ConfigInputs, FstabSpec, GpuDriverDecision};
use crate::probe::{partition_number, partition_path, SystemProbe, ESP_PARTTYPE, LINUX_PARTTYPE};
use serde::{Deserialize, Serialize};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One progress update.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressEvent {
    /// Index into [`STAGES`].
    pub step_idx: usize,
    pub step_count: usize,
    /// Stage title (one of [`STAGES`]).
    pub stage: String,
    /// What happens right now.
    pub detail: String,
    /// Whole install, 0..=100.
    pub percent: f32,
    /// Copy speed while the system is copied.
    pub speed_mbs: Option<f32>,
    /// Seconds left of the copy.
    pub eta_secs: Option<u32>,
    /// Last event of the run (success or failure).
    pub done: bool,
    pub error: Option<String>,
}

/// Stage titles and their share of the whole bar (sums to 100).
pub const STAGES: &[(&str, f32)] = &[
    ("Preparing", 1.0),
    ("Partitioning", 2.0),
    ("Formatting", 2.0),
    ("Mounting", 1.0),
    ("Checking EFI partition", 1.0),
    ("Copying system files", 60.0),
    ("Configuring system", 5.0),
    ("Creating user account", 2.0),
    ("Removing live session", 8.0),
    ("Applying hardware defaults", 3.0),
    ("Installing boot loader", 13.0),
    ("Finishing", 2.0),
];

/// Prefix of the target's mount point under `/tmp` (always with a `0o700` private parent dir:
/// `/tmp/nfua-setup-root-<hex>/target`, matching `install-step`'s `/tmp/nfua-setup-root-*` check).
pub const TARGET_PREFIX: &str = "/tmp/nfua-setup-root-";
/// Dedicated root-only `0o700` parent directory under `/run`.
pub const RUN_TARGET_PARENT: &str = "/run/nfua-setup";
/// Alternative private target prefix directly under `/run/nfua-setup/` (`0o700` parent).
pub const RUN_TARGET_PREFIX: &str = "/run/nfua-setup/root-";

fn csprng_u64() -> u64 {
    let mut bytes = [0u8; 8];
    // SAFETY: valid buffer passed to kernel getrandom(2).
    let got = unsafe { libc::getrandom(bytes.as_mut_ptr() as *mut libc::c_void, bytes.len(), 0) };
    if got == bytes.len() as isize {
        return u64::from_le_bytes(bytes);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    nanos ^ ((std::process::id() as u64) << 32) ^ 0x9e37_79b9_7f4a_7c15
}

/// Where the target is mounted: `/tmp/nfua-setup-root-<random-hex>/target` (child mountpoint inside
/// a dedicated `0o700` parent directory so mounting an `0o755` root filesystem never exposes it to
/// non-root traversal inside `1777` `/tmp`).
pub fn default_target_dir() -> PathBuf {
    PathBuf::from(format!("{TARGET_PREFIX}{:016x}/target", csprng_u64()))
}

/// True when `dir` is an allowed target mountpoint placed as a child inside a private `0o700`
/// parent directory:
/// - `/tmp/nfua-setup-root-<session>/<child>` (never directly `/tmp/nfua-setup-root-<session>` in `/tmp`), OR
/// - `/run/nfua-setup/root-<session>`.
pub fn is_valid_target_dir(dir: &Path) -> bool {
    let comps: Vec<std::path::Component<'_>> = dir.components().collect();
    if comps.len() != 4 || comps[0] != std::path::Component::RootDir {
        return false;
    }
    let Some(c1) = comps[1].as_os_str().to_str() else { return false };
    let Some(c2) = comps[2].as_os_str().to_str() else { return false };
    let Some(c3) = comps[3].as_os_str().to_str() else { return false };
    if c1 == "tmp" {
        c2.starts_with("nfua-setup-root-")
            && c2.len() > "nfua-setup-root-".len()
            && !c3.is_empty()
            && !c3.contains('/')
    } else if c1 == "run" {
        c2 == "nfua-setup" && c3.starts_with("root-") && c3.len() > "root-".len()
    } else {
        false
    }
}

/// Atomically create a private `0700` temporary directory via `mkdtemp(3)`.
pub fn create_private_temp_dir(prefix: &str) -> Result<PathBuf, String> {
    use std::os::unix::ffi::OsStringExt;
    let mut tmpl = prefix.as_bytes().to_vec();
    tmpl.extend_from_slice(b"XXXXXX\0");
    // SAFETY: `tmpl` is a valid NUL-terminated mutable buffer ending in six `'X'` bytes.
    let res = unsafe { libc::mkdtemp(tmpl.as_mut_ptr() as *mut libc::c_char) };
    if res.is_null() {
        return Err(format!("mkdtemp({prefix}): {}", std::io::Error::last_os_error()));
    }
    tmpl.pop(); // strip trailing NUL
    Ok(PathBuf::from(std::ffi::OsString::from_vec(tmpl)))
}

/// Open/create a `0o700` private parent directory with `O_NOFOLLOW | O_DIRECTORY`, verifying owner
/// (`geteuid()`) and strictly zero group/other permission bits (`mode & 0o077 == 0`).
/// Returns `(owned_fd, created_by_us)`.
fn open_or_create_private_parent(parent: &Path) -> Result<(std::os::fd::OwnedFd, bool), String> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::DirBuilderExt as _;

    if parent == Path::new("/") || parent == Path::new("/tmp") {
        return Err(format!("Refusing shared parent directory {} for installer mount", parent.display()));
    }
    // SAFETY: geteuid has no preconditions.
    let my_uid = unsafe { libc::geteuid() };
    let created = match std::fs::DirBuilder::new().mode(0o700).create(parent) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(format!("mkdir 0700 {}: {e}", parent.display())),
    };
    let c_parent = CString::new(parent.as_os_str().as_bytes())
        .map_err(|_| format!("invalid parent path {}", parent.display()))?;
    let raw = unsafe {
        libc::open(
            c_parent.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(format!(
            "Unsafe mount parent directory {} (symlink or non-directory): {}",
            parent.display(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: valid fd returned by open(2).
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(format!("fstat {}: {}", parent.display(), std::io::Error::last_os_error()));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || st.st_uid != my_uid {
        return Err(format!(
            "Unsafe owner or type on mount parent {} (uid {}, expected {my_uid})",
            parent.display(),
            st.st_uid
        ));
    }
    if created {
        if unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) } != 0 {
            return Err(format!("fchmod 0700 {}: {}", parent.display(), std::io::Error::last_os_error()));
        }
    } else if (st.st_mode & 0o077) != 0 {
        return Err(format!(
            "Unsafe permissions {:04o} on pre-existing mount parent {} (must be 0700)",
            st.st_mode & 0o777,
            parent.display()
        ));
    }
    Ok((fd, created))
}

/// Create a fresh `0o700` child mountpoint directory inside an already-verified `0o700` parent
/// directory (using `O_NOFOLLOW | O_DIRECTORY` + `mkdirat`).
fn create_private_mount_child_in(parent: &Path, name_prefix: &str) -> Result<PathBuf, String> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd as _;

    let (parent_fd, _) = open_or_create_private_parent(parent)?;
    for _ in 0..8 {
        let name = format!("{name_prefix}{:016x}", csprng_u64());
        let c_name = CString::new(name.as_str()).map_err(|_| "invalid child mount name".to_string())?;
        if unsafe { libc::mkdirat(parent_fd.as_raw_fd(), c_name.as_ptr(), 0o700) } == 0 {
            return Ok(parent.join(name));
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(format!("mkdirat {}/{name}: {err}", parent.display()));
        }
    }
    Err(format!("could not allocate unique child directory inside {}", parent.display()))
}

/// Ensure `dir` exists as an empty, un-symlinked `0o700` mountpoint inside a verified `0o700`
/// root-owned parent directory (`O_NOFOLLOW`), returning `(created_parent, created_mount)`.
fn ensure_private_parent_and_mount_dir(dir: &Path) -> Result<(bool, bool), String> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;

    let parent = dir.parent().ok_or_else(|| format!("Target {} has no parent directory", dir.display()))?;
    let leaf = dir.file_name().ok_or_else(|| format!("Target {} has no leaf name", dir.display()))?;
    let (parent_fd, created_parent) = open_or_create_private_parent(parent)?;
    // SAFETY: geteuid has no preconditions.
    let my_uid = unsafe { libc::geteuid() };
    let c_leaf = CString::new(leaf.as_bytes()).map_err(|_| format!("invalid mount leaf in {}", dir.display()))?;
    let created_leaf = if unsafe { libc::mkdirat(parent_fd.as_raw_fd(), c_leaf.as_ptr(), 0o700) } == 0 {
        true
    } else {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(format!("mkdir 0700 {}: {err}", dir.display()));
        }
        false
    };
    let leaf_raw = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_leaf.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if leaf_raw < 0 {
        return Err(format!(
            "Unsafe target mount path {} (must be a private directory): {}",
            dir.display(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: valid fd returned by openat(2).
    let leaf_fd = unsafe { OwnedFd::from_raw_fd(leaf_raw) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(leaf_fd.as_raw_fd(), &mut st) } != 0 {
        return Err(format!("fstat {}: {}", dir.display(), std::io::Error::last_os_error()));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || st.st_uid != my_uid {
        return Err(format!("Unsafe owner on target mount path {}", dir.display()));
    }
    if unsafe { libc::fchmod(leaf_fd.as_raw_fd(), 0o700) } != 0 {
        return Err(format!("fchmod 0700 {}: {}", dir.display(), std::io::Error::last_os_error()));
    }
    if std::fs::read_dir(dir).map(|mut r| r.next().is_some()).unwrap_or(false) {
        return Err(format!("{} is not empty (left mounted by an earlier run?)", dir.display()));
    }
    Ok((created_parent, created_leaf))
}

/// The live system's installer steps (README 6).
pub const STEP_COMMAND: &str = "/usr/libexec/nfua-live/install-step";
/// The installer profile of the live system.
pub const SETUP_PROFILE: &str = "/usr/share/nfua-live/setup-profile.json";
/// Steps `install-step` runs, in order, with their default time limits (seconds).
pub const STEP_TIMEOUTS: &[(&str, u64)] = &[
    ("espcheck", 86400),
    ("clock", 600),
    ("bootpkg", 1800),
    ("removelive", 1800),
    ("gpudriver", 1800),
    ("defaults", 1800),
    ("finish", 1800),
];

/// The live system's `install-step` when it is there and executable.
pub fn detect_step_command() -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let p = Path::new(STEP_COMMAND);
    let meta = std::fs::metadata(p).ok()?;
    (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then(|| p.to_path_buf())
}

/// The `step_timeouts` of the profile (defaults for what it does not name).
pub fn step_timeouts(profile: Option<&str>) -> Vec<(String, u64)> {
    let v: Option<serde_json::Value> = profile.and_then(|t| serde_json::from_str(t).ok());
    STEP_TIMEOUTS
        .iter()
        .map(|(n, d)| {
            let t = v.as_ref().and_then(|v| v.get("step_timeouts")?.get(*n)?.as_u64()).filter(|t| *t > 0).unwrap_or(*d);
            (n.to_string(), t)
        })
        .collect()
}

/// Options beyond the plan.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub dry_run: bool,
    /// Dry run only: pause per simulated step (for watching the wizard animate).
    pub dry_step_delay: Duration,
    /// Mount point of the target (`/tmp/nfua-setup-root-<hex>/target` or `/run/nfua-setup/root-<hex>`).
    pub target_dir: PathBuf,
    /// The live system's `install-step` (real runs use it when set; the built-in steps
    /// otherwise).
    pub step_command: Option<PathBuf>,
    /// Also go through `step_command` in a dry run (recorded, never run): for tests.
    pub steps_in_dry_run: bool,
    /// Time limit of each `install-step` step.
    pub step_timeouts: Vec<(String, u64)>,
    /// Route plain-text step diagnostic lines to stderr so stdout remains strictly JSON (`--events-json`).
    pub quiet_stdout: bool,
    /// Optional cooperative cancellation flag (checked alongside process `SIGTERM`/`SIGINT` flag).
    pub cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Mount table searched for mounts an earlier, killed run left behind (`None`:
    /// `/proc/self/mountinfo` in a real run, nothing in a dry run). See [`crate::stale_mounts`].
    pub mountinfo: Option<String>,
}

impl Default for RunOptions {
    fn default() -> Self {
        let delay = std::env::var("NFUA_SETUP_DRY_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        RunOptions {
            dry_run: false,
            dry_step_delay: Duration::from_millis(delay),
            target_dir: default_target_dir(),
            step_command: detect_step_command(),
            steps_in_dry_run: false,
            step_timeouts: step_timeouts(std::fs::read_to_string(SETUP_PROFILE).ok().as_deref()),
            quiet_stdout: false,
            cancel: None,
            mountinfo: None,
        }
    }
}

static SIGNAL_CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn handle_cancel_signal(_sig: libc::c_int) {
    SIGNAL_CANCEL.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Install async-signal-safe `SIGTERM` and `SIGINT` handlers that request a graceful install cancel
/// so mounts and LUKS volumes are cleanly released instead of leaving leaked mounts behind.
pub fn install_signal_handlers() {
    SIGNAL_CANCEL.store(false, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: `handle_cancel_signal` performs only a single atomic store (async-signal-safe).
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_cancel_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        let _ = libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

/// Clear the process-wide signal cancellation flag.
pub fn clear_cancel() {
    SIGNAL_CANCEL.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// True when `SIGTERM`/`SIGINT` (or `extra`) has requested installation cancellation.
pub fn is_cancelled(extra: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>) -> bool {
    SIGNAL_CANCEL.load(std::sync::atomic::Ordering::SeqCst)
        || extra.is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst))
}

/// The line printed before each `install-step` step (the ISO's install test reads it).
pub fn step_line(cmd: &Path, step: &str, target: &Path) -> String {
    format!("nfua-setup: run {} {step} {}", cmd.display(), target.display())
}

/// What a run did (for tests and the CLI's `--dry-run` listing).
#[derive(Debug, Clone, Default, Serialize)]
pub struct RunReport {
    /// Every program call, as a shell-like line.
    pub commands: Vec<String>,
    /// Every file written into the target (dry run: would be written).
    pub files: Vec<String>,
    /// Notes and warnings (also in the target's install log).
    pub log: Vec<String>,
}

/// An automation environment (refuses real disk writes).
pub fn automation_env() -> bool {
    nfua_common_rs::agent_gate::current_env_is_agent()
        || std::env::var_os("NFUA_TEST").is_some_and(|x| !x.is_empty())
}

// ---------------------------------------------------------------------------------------------
// program execution

/// Runs programs (or pretends to).
pub trait Exec {
    /// Run to completion, return stdout. `stdin` is fed when given.
    fn run(&mut self, prog: &str, args: &[&str], stdin: Option<&str>) -> Result<String, String>;
    /// Run to completion accepting any exit status listed in `ok_codes`, returning `(code, stdout)`.
    fn run_allow_codes(
        &mut self,
        prog: &str,
        args: &[&str],
        stdin: Option<&str>,
        ok_codes: &[i32],
    ) -> Result<(i32, String), String> {
        let _ = ok_codes;
        self.run(prog, args, stdin).map(|s| (0, s))
    }
    /// Run, handing every stdout line / `\r` segment to `line` as it arrives.
    fn run_lines(&mut self, prog: &str, args: &[&str], line: &mut dyn FnMut(&str)) -> Result<(), String>;
    fn is_dry(&self) -> bool;
    fn record(&self) -> &[String];
    /// [`Exec::run_lines`] with a time limit (the process is ended when it runs longer).
    fn run_lines_timeout(&mut self, prog: &str, args: &[&str], _limit: Duration, line: &mut dyn FnMut(&str)) -> Result<(), String> {
        self.run_lines(prog, args, line)
    }
    /// [`Exec::run_lines_timeout`] with additional environment variables for the child process.
    fn run_lines_timeout_env(
        &mut self,
        prog: &str,
        args: &[&str],
        _env: &[(&str, &str)],
        limit: Duration,
        line: &mut dyn FnMut(&str),
    ) -> Result<(), String> {
        self.run_lines_timeout(prog, args, limit, line)
    }
    /// Run multiple commands, concurrently in [`RealExec`] when `parallel && cmds.len() > 1`.
    /// Results are returned in the exact input order of `cmds`.
    fn run_batch(&mut self, cmds: &[(String, Vec<String>)], parallel: bool) -> Vec<Result<String, String>> {
        let _ = parallel;
        cmds.iter()
            .map(|(prog, args)| {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                self.run(prog, &refs, None)
            })
            .collect()
    }
}

fn cmdline(prog: &str, args: &[&str]) -> String {
    let mut s = prog.to_string();
    for a in args {
        if a.is_empty() || a.contains([' ', '\t', '"', '\'', '\\', '$']) {
            s += &format!(" '{}'", a.replace('\'', "'\\''"));
        } else {
            s.push(' ');
            s += a;
        }
    }
    s
}

/// Runs programs for real.
#[derive(Default)]
pub struct RealExec {
    pub commands: Vec<String>,
    pub cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

fn run_command_once(
    prog: &str,
    args: &[&str],
    stdin: Option<&str>,
    ok_codes: &[i32],
    cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> Result<(i32, String), String> {
    if is_cancelled(cancel) {
        return Err("Installation cancelled by signal".into());
    }
    let mut c = Command::new(prog);
    c.args(args)
        .env("LC_ALL", "C.UTF-8")
        .env_remove("LANGUAGE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = c.spawn().map_err(|e| format!("{prog}: {e}"))?;
    // Write stdin on a helper thread ignoring BrokenPipe so an early-exiting child never leaks
    // a zombie or hides its real stderr, and large stdin never deadlocks against stdout/stderr.
    let stdin_writer = stdin.and_then(|data| {
        child.stdin.take().map(|mut si| {
            let bytes = data.as_bytes().to_vec();
            std::thread::spawn(move || -> Result<(), std::io::Error> {
                match si.write_all(&bytes) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                    Err(e) => Err(e),
                }
            })
        })
    });
    let out = child.wait_with_output().map_err(|e| format!("{prog}: {e}"));
    let stdin_res = stdin_writer.map(|h| h.join().unwrap_or(Ok(())));
    let out = out?;
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() || (out.status.code().is_some() && ok_codes.contains(&code)) {
        if let Some(Err(e)) = stdin_res {
            return Err(format!("{prog}: stdin: {e}"));
        }
        Ok((code, stdout))
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let src = if err.trim().is_empty() { stdout.as_str() } else { err.as_ref() };
        let tail: Vec<&str> = src.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect();
        Err(format!("{} failed ({}): {}", cmdline(prog, args), out.status, tail.join(" | ")))
    }
}

impl Exec for RealExec {
    fn run(&mut self, prog: &str, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
        self.run_allow_codes(prog, args, stdin, &[0]).map(|(_, s)| s)
    }

    fn run_allow_codes(
        &mut self,
        prog: &str,
        args: &[&str],
        stdin: Option<&str>,
        ok_codes: &[i32],
    ) -> Result<(i32, String), String> {
        if is_cancelled(self.cancel.as_ref()) {
            return Err("Installation cancelled by signal".into());
        }
        // never log a password fed on stdin
        self.commands.push(cmdline(prog, args));
        run_command_once(prog, args, stdin, ok_codes, self.cancel.as_ref())
    }

    fn run_batch(&mut self, cmds: &[(String, Vec<String>)], parallel: bool) -> Vec<Result<String, String>> {
        if !parallel || cmds.len() <= 1 {
            return cmds
                .iter()
                .map(|(prog, args)| {
                    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                    self.run(prog, &refs, None)
                })
                .collect();
        }
        if is_cancelled(self.cancel.as_ref()) {
            return cmds.iter().map(|_| Err("Installation cancelled by signal".into())).collect();
        }
        for (prog, args) in cmds {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            self.commands.push(cmdline(prog, &refs));
        }
        let cancel = self.cancel.clone();
        std::thread::scope(|s| {
            let handles: Vec<_> = cmds
                .iter()
                .map(|(prog, args)| {
                    let cancel_ref = cancel.as_ref();
                    s.spawn(move || {
                        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                        run_command_once(prog, &refs, None, &[0], cancel_ref).map(|(_, out)| out)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err("parallel command worker panicked".into())))
                .collect()
        })
    }

    fn run_lines(&mut self, prog: &str, args: &[&str], line: &mut dyn FnMut(&str)) -> Result<(), String> {
        self.run_lines_limited(prog, args, &[], None, line)
    }

    fn run_lines_timeout(&mut self, prog: &str, args: &[&str], limit: Duration, line: &mut dyn FnMut(&str)) -> Result<(), String> {
        self.run_lines_limited(prog, args, &[], Some(limit), line)
    }

    fn run_lines_timeout_env(
        &mut self,
        prog: &str,
        args: &[&str],
        env: &[(&str, &str)],
        limit: Duration,
        line: &mut dyn FnMut(&str),
    ) -> Result<(), String> {
        self.run_lines_limited(prog, args, env, Some(limit), line)
    }

    fn is_dry(&self) -> bool {
        false
    }

    fn record(&self) -> &[String] {
        &self.commands
    }
}

impl RealExec {
    fn run_lines_limited(
        &mut self,
        prog: &str,
        args: &[&str],
        extra_env: &[(&str, &str)],
        limit: Option<Duration>,
        line: &mut dyn FnMut(&str),
    ) -> Result<(), String> {
        if is_cancelled(self.cancel.as_ref()) {
            return Err("Installation cancelled by signal".into());
        }
        self.commands.push(cmdline(prog, args));
        let mut cmd = Command::new(prog);
        cmd.args(args)
            .env("LC_ALL", "C.UTF-8")
            .env_remove("LANGUAGE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        {
            // Always place child in its own process group so timeout or signal cancellation
            // terminates the child and all of its descendants cleanly.
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().map_err(|e| format!("{prog}: {e}"))?;
        // Watchdog stays active until BOTH stdout/stderr pipe readers finish AND the child is reaped;
        // `child.wait()` is called only after pipe readers complete, keeping PGID `pid` pinned.
        // stop_reason: 0 = normal, 1 = timed out, 2 = cancelled.
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let stop_reason = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        let pid = child.id() as libc::pid_t;
        let reason_flag = stop_reason.clone();
        let cancel_flag = self.cancel.clone();
        let watchdog = std::thread::spawn(move || {
            let deadline = limit.map(|l| Instant::now() + l);
            loop {
                let wait = match deadline {
                    Some(dl) => dl.saturating_duration_since(Instant::now()).min(Duration::from_millis(100)),
                    None => Duration::from_millis(100),
                };
                match stop_rx.recv_timeout(wait) {
                    Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                }
                let triggered = if is_cancelled(cancel_flag.as_ref()) {
                    Some(2u8)
                } else if deadline.is_some_and(|dl| Instant::now() >= dl) {
                    Some(1u8)
                } else {
                    None
                };
                if let Some(code) = triggered {
                    reason_flag.store(code, std::sync::atomic::Ordering::SeqCst);
                    // SAFETY: child is not reaped until stop_tx is sent, so PGID `pid` is valid and unrecycled.
                    unsafe { libc::kill(-pid, libc::SIGTERM) };
                    let kill_grace = if code == 2 { Duration::from_secs(2) } else { Duration::from_secs(10) };
                    if stop_rx.recv_timeout(kill_grace).is_err() {
                        unsafe { libc::kill(-pid, libc::SIGKILL) };
                    }
                    return;
                }
            }
        });
        let mut stderr = child.stderr.take();
        let err_thread = std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(e) = stderr.as_mut() {
                let _ = e.read_to_string(&mut s);
            }
            s
        });
        let mut read_err: Option<String> = None;
        if let Some(out) = child.stdout.take() {
            let mut r = BufReader::new(out);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                // split on \n and \r (progress bars redraw with \r)
                let mut byte = [0u8; 1];
                let mut got = false;
                loop {
                    match r.read(&mut byte) {
                        Ok(1) => {
                            got = true;
                            if byte[0] == b'\n' || byte[0] == b'\r' {
                                break;
                            }
                            buf.push(byte[0]);
                        }
                        Ok(_) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                            if is_cancelled(self.cancel.as_ref()) {
                                break;
                            }
                            continue;
                        }
                        Err(e) => {
                            read_err = Some(format!("{prog}: {e}"));
                            break;
                        }
                    }
                }
                if !buf.is_empty() {
                    line(&String::from_utf8_lossy(&buf));
                }
                if !got || read_err.is_some() {
                    break;
                }
            }
        }
        // Join stderr reader BEFORE reaping `child` and BEFORE stopping the watchdog so a grandchild
        // holding stderr open is still killed by the watchdog and `pid` cannot be recycled.
        let err = err_thread.join().unwrap_or_default();
        let status = child.wait().map_err(|e| format!("{prog}: {e}"));
        let _ = stop_tx.send(());
        let _ = watchdog.join();
        let reason = stop_reason.load(std::sync::atomic::Ordering::SeqCst);
        if reason == 2 {
            return Err("Installation cancelled by signal".into());
        }
        if reason == 1 {
            return Err(format!(
                "{} did not finish within {} s and was stopped",
                cmdline(prog, args),
                limit.unwrap_or_default().as_secs()
            ));
        }
        if let Some(re) = read_err {
            return Err(re);
        }
        let status = status?;
        if status.success() {
            Ok(())
        } else {
            let tail: Vec<&str> = err.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect();
            Err(format!("{} failed ({status}): {}", cmdline(prog, args), tail.join(" | ")))
        }
    }
}

/// Records program calls and answers with plausible output; writes nothing.
#[derive(Default)]
pub struct DryExec {
    pub commands: Vec<String>,
    pub delay: Duration,
}

impl Exec for DryExec {
    fn run(&mut self, prog: &str, args: &[&str], _stdin: Option<&str>) -> Result<String, String> {
        self.commands.push(cmdline(prog, args));
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay / 4);
        }
        let out = match prog {
            "blkid" if args.contains(&"PARTUUID") => "00000000-0000-4000-8000-0000000d7e57\n",
            "blkid" if args.contains(&"TYPE") => "ext4\n",
            "blkid" if args.contains(&"UUID") => {
                if args.last().is_some_and(|d| d.ends_with("cryptroot")) {
                    "11111111-2222-4000-8000-00000000c207\n"
                } else if args.last().is_some_and(|d| d.ends_with('1')) {
                    "D7E5-0001\n"
                } else {
                    "00000000-0000-4000-8000-00000000d7e5\n"
                }
            }
            _ => "",
        };
        Ok(out.to_string())
    }

    fn run_lines(&mut self, prog: &str, args: &[&str], line: &mut dyn FnMut(&str)) -> Result<(), String> {
        self.commands.push(cmdline(prog, args));
        if prog == "unsquashfs" {
            for p in (0..=100).step_by(5) {
                if !self.delay.is_zero() {
                    std::thread::sleep(self.delay / 5);
                }
                line(&p.to_string());
            }
        }
        Ok(())
    }

    fn is_dry(&self) -> bool {
        true
    }

    fn record(&self) -> &[String] {
        &self.commands
    }
}

/// Percent from an unsquashfs progress line: `-percentage` prints bare numbers, the default bar
/// ends with `NN%`.
pub fn parse_unsquashfs_progress(line: &str) -> Option<f32> {
    let t = line.trim();
    if let Ok(n) = t.parse::<f32>() {
        return (0.0..=100.0).contains(&n).then_some(n);
    }
    let before = t.strip_suffix('%')?;
    let num: String = before.chars().rev().take_while(|c| c.is_ascii_digit()).collect::<Vec<_>>().into_iter().rev().collect();
    num.parse::<f32>().ok().filter(|n| (0.0..=100.0).contains(n))
}

/// (speed MB/s, ETA seconds) of a copy that is `pct` done after `elapsed`.
pub fn copy_rate(total_bytes: u64, pct: f32, elapsed: Duration) -> (Option<f32>, Option<u32>) {
    let secs = elapsed.as_secs_f32();
    if total_bytes == 0 || pct <= 0.0 || secs < 0.5 {
        return (None, None);
    }
    let done = total_bytes as f32 * pct / 100.0;
    let speed = done / secs / 1_000_000.0;
    let eta = if pct >= 100.0 { 0.0 } else { secs * (100.0 - pct) / pct };
    (Some(speed), Some(eta.round() as u32))
}

// ---------------------------------------------------------------------------------------------
// mounts

static ACTIVE_MOUNTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static ACTIVE_LUKS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static HOOK: std::sync::Once = std::sync::Once::new();

/// Find PIDs whose `/proc/<pid>/root` resolves inside `target` (never PID 1 or self).
fn pids_rooted_in(target: &Path) -> Vec<libc::pid_t> {
    let my_pid = std::process::id() as libc::pid_t;
    let mut pids = Vec::new();
    let Ok(rd) = std::fs::read_dir("/proc") else { return pids };
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
        let Ok(pid) = name.parse::<libc::pid_t>() else { continue };
        if pid <= 1 || pid == my_pid {
            continue;
        }
        let Ok(root_link) = std::fs::read_link(e.path().join("root")) else { continue };
        if root_link == target || root_link.starts_with(target) {
            pids.push(pid);
        }
    }
    pids
}

/// Terminate any lingering background processes rooted inside `target` (SIGTERM, 300 ms grace,
/// then SIGKILL) so mounts and LUKS volumes unmount cleanly.
pub(crate) fn terminate_chroot_processes(target: &Path) {
    let pids = pids_rooted_in(target);
    if pids.is_empty() {
        return;
    }
    for &pid in &pids {
        // SAFETY: sending SIGTERM to a chroot process whose /proc/<pid>/root is inside target.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    std::thread::sleep(Duration::from_millis(300));
    let survivors = pids_rooted_in(target);
    if !survivors.is_empty() {
        for &pid in &survivors {
            // SAFETY: sending SIGKILL to a chroot process still rooted inside target after grace period.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Result of attempting to unmount one path: distinguishes clean unmount, lazy detach
/// (detached from mount namespace), and still-attached failure (must be retained for retry).
#[derive(Debug, Clone, PartialEq, Eq)]
enum UmountOutcome {
    Clean,
    LazyDetached(String),
    StillAttached(String),
}

fn umount_path_outcome(p: &Path) -> UmountOutcome {
    use std::os::unix::ffi::OsStrExt;
    let c = match std::ffi::CString::new(p.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(e) => return UmountOutcome::StillAttached(e.to_string()),
    };
    // SAFETY: c is a valid NUL-terminated path for the duration of the calls.
    unsafe {
        if libc::umount2(c.as_ptr(), 0) == 0 {
            return UmountOutcome::Clean;
        }
        libc::sync();
        std::thread::sleep(Duration::from_millis(300));
        if libc::umount2(c.as_ptr(), 0) == 0 {
            return UmountOutcome::Clean;
        }
        let busy_err = std::io::Error::last_os_error();
        if libc::umount2(c.as_ptr(), libc::MNT_DETACH) == 0 {
            return UmountOutcome::LazyDetached(format!(
                "umount {} was busy ({busy_err}); fell back to lazy detach (MNT_DETACH)",
                p.display()
            ));
        }
        UmountOutcome::StillAttached(format!(
            "umount {} failed ({busy_err}); MNT_DETACH also failed ({})",
            p.display(),
            std::io::Error::last_os_error()
        ))
    }
}

/// Unmount everything still registered (reverse order) and close open LUKS mappings. Used by the panic hook.
pub fn emergency_unmount_all() {
    let list: Vec<PathBuf> = match ACTIVE_MOUNTS.lock() {
        Ok(mut l) => std::mem::take(&mut *l),
        Err(p) => std::mem::take(&mut *p.into_inner()),
    };
    for p in list.iter().rev() {
        let _ = umount_path_outcome(p);
    }
    let luks: Vec<String> = match ACTIVE_LUKS.lock() {
        Ok(mut l) => std::mem::take(&mut *l),
        Err(p) => std::mem::take(&mut *p.into_inner()),
    };
    for name in luks.iter().rev() {
        let _ = Command::new("cryptsetup").args(["close", name]).status();
    }
}

fn install_panic_hook() {
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            emergency_unmount_all();
            prev(info);
        }));
    });
}

const LUKS_CLOSE_ATTEMPTS: usize = 8;
const LUKS_CLOSE_RETRY_DELAY: Duration = Duration::from_millis(350);

/// Normalize percentage to `[0.0, 100.0]` without `-0.0`.
fn clamp_percent(pct: f32) -> f32 {
    let p = pct.clamp(0.0, 100.0);
    if p == 0.0 { 0.0 } else { p }
}

/// Close a LUKS mapper with up to `attempts` retries (settling udev + sleeping between tries),
/// falling back to `cryptsetup close --deferred <name>` only when every mountpoint already
/// unmounted cleanly (`mounts_clean`) and immediate close still fails (e.g. brief udev/btrfs hold).
/// Returns `Ok(true)` if `--deferred` was used, `Ok(false)` if immediate close succeeded.
fn close_luks_with_retries(
    name: &str,
    mounts_clean: bool,
    attempts: usize,
    mut close_once: impl FnMut(&[&str]) -> Result<(), String>,
    mut settle_and_wait: impl FnMut(),
) -> Result<bool, String> {
    let mut last_err = String::new();
    let max_tries = attempts.max(1);
    for attempt in 0..max_tries {
        match close_once(&["close", name]) {
            Ok(()) => return Ok(false),
            Err(e) => {
                last_err = e;
                if attempt + 1 < max_tries {
                    settle_and_wait();
                }
            }
        }
    }
    if mounts_clean {
        match close_once(&["close", "--deferred", name]) {
            Ok(()) => return Ok(true),
            Err(def_err) => {
                return Err(format!("{last_err}; deferred close also failed: {def_err}"));
            }
        }
    }
    Err(last_err)
}

/// Tracks mounts and opened LUKS containers; releases them in reverse order when dropped (or on [`MountGuard::release`]).
/// Retains any still-attached mounts or unclosed LUKS mappings so subsequent retries / `Drop` try them again.
pub struct MountGuard {
    mounts: Vec<PathBuf>,
    luks: Vec<String>,
    target_root: Option<PathBuf>,
    dry: bool,
}

impl MountGuard {
    pub fn new(dry: bool) -> Self {
        if !dry {
            install_panic_hook();
        }
        MountGuard { mounts: Vec::new(), luks: Vec::new(), target_root: None, dry }
    }

    /// Record the target root mountpoint so `release()` terminates chroot processes and flushes btrfs there.
    pub fn set_target_root(&mut self, root: &Path) {
        self.target_root = Some(root.to_path_buf());
    }

    /// Track an opened LUKS mapper device (closed after all mounts are unmounted).
    pub fn track_luks(&mut self, name: &str) {
        self.luks.push(name.to_string());
        if !self.dry {
            if let Ok(mut l) = ACTIVE_LUKS.lock() {
                l.push(name.to_string());
            }
        }
    }

    /// Mount with `mount [args...] <src> <dst>`, creating `dst`; tracked from then on.
    /// Automatically applies `mount --make-rslave <dst>` after every `--bind` mount so mount/unmount
    /// events inside the target never propagate back to the host's `MS_SHARED` mount tree.
    pub fn mount(&mut self, ex: &mut dyn Exec, args: &[&str], src: &str, dst: &Path) -> Result<(), String> {
        if !self.dry {
            std::fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
        }
        let d = dst.to_string_lossy().to_string();
        let mut all: Vec<&str> = args.to_vec();
        all.push(src);
        all.push(&d);
        ex.run("mount", &all, None)?;
        self.track(dst);
        if args.contains(&"--bind") {
            self.make_rslave(ex, dst)?;
        }
        Ok(())
    }

    /// Mark `dst` recursively slave (`mount --make-rslave <dst>`) so submounts/unmounts beneath it
    /// never propagate out to the host.
    pub fn make_rslave(&self, ex: &mut dyn Exec, dst: &Path) -> Result<(), String> {
        let d = dst.to_string_lossy().to_string();
        ex.run("mount", &["--make-rslave", &d], None)?;
        Ok(())
    }

    fn track(&mut self, dst: &Path) {
        self.mounts.push(dst.to_path_buf());
        if !self.dry {
            if let Ok(mut l) = ACTIVE_MOUNTS.lock() {
                l.push(dst.to_path_buf());
            }
        }
    }

    fn remove_active_mount(p: &Path) {
        if let Ok(mut l) = ACTIVE_MOUNTS.lock() {
            if let Some(i) = l.iter().rposition(|m| m == p) {
                l.remove(i);
            }
        }
    }

    fn unmount_one_outcome<'a>(&self, p: &Path, ex: Option<&mut (dyn Exec + 'a)>) -> UmountOutcome {
        if self.dry {
            match ex {
                Some(e) => match e.run("umount", &[&p.to_string_lossy()], None) {
                    Ok(_) => UmountOutcome::Clean,
                    Err(err) => UmountOutcome::StillAttached(err),
                },
                None => UmountOutcome::Clean,
            }
        } else {
            let outcome = umount_path_outcome(p);
            if matches!(outcome, UmountOutcome::Clean | UmountOutcome::LazyDetached(_)) {
                Self::remove_active_mount(p);
            }
            outcome
        }
    }

    /// Unmount one tracked path now (and everything mounted after it). Only removes entries that
    /// actually detached (`Clean` or `LazyDetached`); still-attached entries remain tracked so
    /// subsequent `release()` / `Drop` calls retry them.
    pub fn unmount_from(&mut self, dst: &Path, ex: &mut dyn Exec) -> Result<(), String> {
        let Some(pos) = self.mounts.iter().position(|m| m == dst) else { return Ok(()) };
        let tail: Vec<PathBuf> = self.mounts.split_off(pos);
        let mut still_attached_rev: Vec<PathBuf> = Vec::new();
        let mut first_err = None;
        for p in tail.into_iter().rev() {
            match self.unmount_one_outcome(&p, Some(ex)) {
                UmountOutcome::Clean => {}
                UmountOutcome::LazyDetached(msg) => {
                    first_err.get_or_insert(msg);
                }
                UmountOutcome::StillAttached(msg) => {
                    first_err.get_or_insert(msg);
                    still_attached_rev.push(p);
                }
            }
        }
        still_attached_rev.reverse();
        self.mounts.extend(still_attached_rev);
        first_err.map_or(Ok(()), Err)
    }

    /// Unmount everything (reverse order); errors are collected, never stop the loop. Still-attached
    /// mounts and unclosed LUKS mappings are retained in `self` and in `ACTIVE_MOUNTS` / `ACTIVE_LUKS`
    /// so `Drop` / `emergency_unmount_all` can retry them cleanly.
    pub fn release(&mut self, mut ex: Option<&mut dyn Exec>) -> Vec<String> {
        let mut errs = Vec::new();
        if !self.dry {
            let mut roots: Vec<PathBuf> = self
                .mounts
                .iter()
                .filter(|p| {
                    self.target_root.as_deref() == Some(p.as_path()) || is_valid_target_dir(p)
                })
                .cloned()
                .collect();
            roots.sort();
            roots.dedup();
            for r in &roots {
                terminate_chroot_processes(r);
                // Flush any queued btrfs transactions before unmounting so dm-crypt releases promptly.
                let _ = Command::new("btrfs")
                    .args(["filesystem", "sync"])
                    .arg(r)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            // Flush mounted target filesystems (root, /boot, /boot/efi, /home, btrfs subvols)
            // via syncfs(2) instead of global sync(2) so unrelated host/USB buffers are not stalled.
            let mut synced_any = false;
            for m in &self.mounts {
                if let Some(rel) = self.target_root.as_deref().and_then(|tr| m.strip_prefix(tr).ok()) {
                    let first = rel.components().next().and_then(|c| c.as_os_str().to_str()).unwrap_or("");
                    if matches!(first, "proc" | "sys" | "dev" | "run") {
                        continue;
                    }
                }
                if let Ok(f) = std::fs::File::open(m) {
                    use std::os::fd::AsRawFd as _;
                    // SAFETY: `f` is a valid open directory fd for the lifetime of this call.
                    if unsafe { libc::syncfs(f.as_raw_fd()) } == 0 {
                        synced_any = true;
                    }
                }
            }
            if !synced_any {
                // SAFETY: sync has no preconditions.
                unsafe { libc::sync() };
            }
        }
        let pending = std::mem::take(&mut self.mounts);
        let mut still_attached_rev: Vec<PathBuf> = Vec::new();
        for p in pending.into_iter().rev() {
            match self.unmount_one_outcome(&p, ex.as_deref_mut()) {
                UmountOutcome::Clean => {}
                UmountOutcome::LazyDetached(msg) => {
                    errs.push(msg);
                }
                UmountOutcome::StillAttached(msg) => {
                    errs.push(msg);
                    still_attached_rev.push(p);
                }
            }
        }
        still_attached_rev.reverse();
        self.mounts = still_attached_rev;
        let mounts_clean = errs.is_empty() && self.mounts.is_empty();
        if !self.luks.is_empty() && !self.dry {
            // SAFETY: sync has no preconditions.
            unsafe { libc::sync() };
            let _ = Command::new("udevadm").args(["settle", "--timeout=10"]).status();
        }
        fn close_luks_once<'a>(ex_opt: &mut Option<&mut (dyn Exec + 'a)>, dry: bool, args: &[&str]) -> Result<(), String> {
            match ex_opt.as_deref_mut() {
                Some(e) => e.run("cryptsetup", args, None).map(|_| ()),
                None if dry => Ok(()),
                None => Command::new("cryptsetup")
                    .args(args)
                    .status()
                    .map_err(|e| format!("cryptsetup {}: {e}", args.join(" ")))
                    .and_then(|s| {
                        if s.success() {
                            Ok(())
                        } else {
                            Err(format!("cryptsetup {} failed ({s})", args.join(" ")))
                        }
                    }),
            }
        }
        let dry = self.dry;
        let pending_luks = std::mem::take(&mut self.luks);
        let mut remaining_luks_rev: Vec<String> = Vec::new();
        for name in pending_luks.into_iter().rev() {
            let tries = if dry { 1 } else { LUKS_CLOSE_ATTEMPTS };
            let r = close_luks_with_retries(
                &name,
                mounts_clean,
                tries,
                |args| close_luks_once(&mut ex, dry, args),
                || {
                    if !dry {
                        // SAFETY: sync has no preconditions.
                        unsafe { libc::sync() };
                        let _ = Command::new("udevadm")
                            .args(["settle", "--timeout=3"])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                        std::thread::sleep(LUKS_CLOSE_RETRY_DELAY);
                    }
                },
            );
            if r.is_ok() {
                if !dry {
                    if let Ok(mut l) = ACTIVE_LUKS.lock() {
                        if let Some(i) = l.iter().rposition(|m| m == &name) {
                            l.remove(i);
                        }
                    }
                }
            } else if let Err(e) = r {
                errs.push(e);
                remaining_luks_rev.push(name);
            }
        }
        remaining_luks_rev.reverse();
        self.luks = remaining_luks_rev;
        errs
    }

    pub fn mounted(&self) -> &[PathBuf] {
        &self.mounts
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        if !self.mounts.is_empty() || !self.luks.is_empty() {
            let _ = self.release(None);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// the run

/// Shared-ESP ownership state carried from pre-format `pre_flight_esp_check` to post-format
/// `esp_check` so formatting the root partition (which changes its UUID) never falsely classifies
/// our own pre-existing stub as foreign.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum PreflightEspState {
    #[default]
    NotChecked,
    OwnedOrEmpty {
        stub_ids: Vec<String>,
    },
    ForeignApproved {
        owner: String,
        stub_ids: Vec<String>,
    },
}

struct Ctx<'a> {
    plan: &'a InstallPlan,
    probe: &'a SystemProbe,
    ex: &'a mut dyn Exec,
    tx: Sender<ProgressEvent>,
    target: PathBuf,
    step: usize,
    report: RunReport,
    delay: Duration,
    /// The live system's `install-step` and its time limits (None: built-in steps).
    steps: Option<(PathBuf, Vec<(String, u64)>)>,
    /// Shared-ESP preflight result carried across formatting.
    esp_preflight: PreflightEspState,
    /// Route plain-text `install-step` banner lines to stderr (`--events-json` mode).
    quiet_stdout: bool,
    /// Cooperative cancellation flag (checked alongside process signal flag).
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Set when host `os-prober` in `configure()` confirmed zero other OSes on non-steps runs.
    os_prober_confirmed_empty: bool,
}

/// Devices the plan works with, after partitioning.
#[derive(Debug, Clone, Default)]
struct Devices {
    root: String,
    /// Raw encrypted partition path when LUKS2 is active (`root` is `/dev/mapper/cryptroot`).
    luks_part: Option<String>,
    format_root: bool,
    /// Separate unencrypted `/boot` partition (`ext4`), used when `encrypt_luks2` is enabled.
    boot: Option<String>,
    format_boot: bool,
    efi: Option<String>,
    format_efi: bool,
    home: Option<String>,
    format_home: bool,
    /// Disk of the system partition (BIOS boot loader goes here).
    disk: String,
}

impl<'a> Ctx<'a> {
    fn dry(&self) -> bool {
        self.ex.is_dry()
    }

    fn base_percent(&self) -> f32 {
        clamp_percent(STAGES[..self.step].iter().map(|s| s.1).fold(0.0_f32, |a, b| a + b))
    }

    fn emit(&mut self, detail: &str, within: f32, speed: Option<f32>, eta: Option<u32>) {
        let pct = clamp_percent(self.base_percent() + STAGES[self.step].1 * within.clamp(0.0, 1.0));
        let _ = self.tx.send(ProgressEvent {
            step_idx: self.step,
            step_count: STAGES.len(),
            stage: STAGES[self.step].0.to_string(),
            detail: detail.to_string(),
            percent: pct,
            speed_mbs: speed,
            eta_secs: eta,
            done: false,
            error: None,
        });
        if self.dry() && !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
    }

    fn check_cancelled(&self) -> Result<(), String> {
        if is_cancelled(self.cancel.as_ref()) {
            return Err("Installation cancelled by signal".into());
        }
        Ok(())
    }

    fn stage(&mut self, idx: usize, detail: &str) {
        self.step = idx;
        self.emit(detail, 0.0, None, None);
    }

    fn note(&mut self, msg: &str) {
        self.report.log.push(msg.to_string());
        self.emit(msg, 0.5, None, None);
    }

    fn run(&mut self, prog: &str, args: &[&str]) -> Result<String, String> {
        self.check_cancelled()?;
        self.ex.run(prog, args, None)
    }

    fn t(&self, rel: &str) -> PathBuf {
        self.target.join(rel.trim_start_matches('/'))
    }

    fn chroot_cmd(&self, args: &[&str]) -> (String, Vec<String>) {
        let mut all = vec![
            self.target.to_string_lossy().into_owned(),
            "env".into(),
            "-u".into(),
            "LANGUAGE".into(),
            "DEBIAN_FRONTEND=noninteractive".into(),
            "LC_ALL=C.UTF-8".into(),
            "LANG=C.UTF-8".into(),
        ];
        all.extend(args.iter().map(|s| (*s).to_string()));
        ("chroot".into(), all)
    }

    /// Run inside the target (`chroot <target> env -u LANGUAGE DEBIAN_FRONTEND=noninteractive LC_ALL=C.UTF-8 LANG=C.UTF-8 ...`).
    fn chroot(&mut self, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
        self.check_cancelled()?;
        let (prog, all) = self.chroot_cmd(args);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        self.ex.run(&prog, &refs, stdin)
    }

    fn write_file(&mut self, rel: &str, data: &[u8], mode: u32) -> Result<(), String> {
        self.report.files.push(format!("/{}", rel.trim_start_matches('/')));
        if self.dry() {
            return Ok(());
        }
        // Fresh-install batch write: atomic temp-file + renameat; MountGuard::release() syncs target.
        pi::write_atomic_secure_under_sync(&self.target, rel.trim_start_matches('/'), data, mode, false)
    }

    fn read_target(&self, rel: &str) -> Option<String> {
        if self.dry() {
            return None;
        }
        std::fs::read_to_string(self.t(rel)).ok()
    }

    fn uses_steps(&self) -> bool {
        self.steps.is_some()
    }

    /// `install-step <step> <target>` on the live side; its output goes to the log and the
    /// progress line. The contract line is printed first.
    fn install_step(&mut self, step: &str, within: f32) -> Result<(), String> {
        self.install_step_env(step, within, &[])
    }

    fn install_step_env(&mut self, step: &str, within: f32, extra_env: &[(&str, &str)]) -> Result<(), String> {
        self.check_cancelled()?;
        let Some((cmd, limits)) = self.steps.clone() else { return Ok(()) };
        let limit = limits.iter().find(|l| l.0 == step).map_or(1800, |l| l.1);
        let line = step_line(&cmd, step, &self.target);
        if self.quiet_stdout {
            eprintln!("{line}");
        } else {
            println!("{line}");
            let _ = std::io::stdout().flush();
        }
        self.report.log.push(line);
        self.emit(&format!("Running the {step} step"), within, None, None);
        let t = self.target.to_string_lossy().to_string();
        let prog = cmd.to_string_lossy().to_string();
        let mut out: Vec<String> = Vec::new();
        let tx = self.tx.clone();
        let (idx, pct) = (
            self.step,
            clamp_percent(self.base_percent() + STAGES[self.step].1 * within.clamp(0.0, 1.0)),
        );
        let r = self.ex.run_lines_timeout_env(&prog, &[step, &t], extra_env, Duration::from_secs(limit), &mut |l: &str| {
            out.push(l.to_string());
            let _ = tx.send(ProgressEvent {
                step_idx: idx,
                step_count: STAGES.len(),
                stage: STAGES[idx].0.into(),
                detail: l.chars().take(200).collect(),
                percent: pct,
                speed_mbs: None,
                eta_secs: None,
                done: false,
                error: None,
            });
        });
        self.report.log.extend(out.into_iter().map(|l| format!("install-step {step}: {l}")));
        r.map_err(|e| format!("install-step {step}: {e}"))
    }

    fn blkid(&mut self, tag: &str, dev: &str) -> Result<String, String> {
        let v = self.run("blkid", &["-s", tag, "-o", "value", dev])?.trim().to_string();
        if v.is_empty() {
            return Err(format!("{dev} has no {tag}"));
        }
        Ok(v)
    }
}

/// Validate, then install (or simulate with `dry_run`). Progress goes to `tx`; the last event
/// has `done == true` (with `error` on failure).
pub fn run_install(plan: &InstallPlan, probe: &SystemProbe, dry_run: bool, tx: Sender<ProgressEvent>) -> Result<(), String> {
    let opts = RunOptions { dry_run, ..RunOptions::default() };
    run_install_with(plan, probe, &opts, tx).map(|_| ())
}

/// [`run_install`] with options; returns what was done.
pub fn run_install_with(plan: &InstallPlan, probe: &SystemProbe, opts: &RunOptions, tx: Sender<ProgressEvent>) -> Result<RunReport, String> {
    let fail = |tx: &Sender<ProgressEvent>, step: usize, e: String| {
        let _ = tx.send(ProgressEvent {
            step_idx: step,
            step_count: STAGES.len(),
            stage: STAGES[step].0.into(),
            detail: e.clone(),
            percent: clamp_percent(STAGES[..step].iter().map(|s| s.1).fold(0.0_f32, |a, b| a + b)),
            speed_mbs: None,
            eta_secs: None,
            done: true,
            error: Some(e.clone()),
        });
        e
    };
    if !opts.dry_run {
        if automation_env() {
            return Err(fail(&tx, 0, "Refusing to write to disks in an automation environment (use --dry-run)".into()));
        }
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            return Err(fail(&tx, 0, "The installer must run as root to write to disks".into()));
        }
    }
    let mut real = RealExec { commands: Vec::new(), cancel: opts.cancel.clone() };
    let mut dry = DryExec { commands: Vec::new(), delay: opts.dry_step_delay };
    let ex: &mut dyn Exec = if opts.dry_run { &mut dry } else { &mut real };
    // Mounts a killed earlier run left behind would make the target look "in use": take them off
    // first (only our own session folders, and only when no other installer is alive).
    let mountinfo = match (&opts.mountinfo, opts.dry_run) {
        (Some(m), _) => Some(m.clone()),
        (None, false) if !crate::stale_mounts::other_installer_running() => std::fs::read_to_string("/proc/self/mountinfo").ok(),
        _ => None,
    };
    let stale = mountinfo
        .as_deref()
        .map(|mi| crate::stale_mounts::stale_installer_mounts(mi, crate::stale_mounts::own_session(&opts.target_dir).as_deref()))
        .unwrap_or_default();
    let stale_sessions = crate::stale_mounts::sessions_of(&stale);
    let scrubbed;
    let probe = if stale.is_empty() {
        probe
    } else {
        if !opts.dry_run {
            for s in &stale_sessions {
                terminate_chroot_processes(s);
            }
        }
        let errs = crate::stale_mounts::unmount_all(ex, &stale);
        if !errs.is_empty() {
            return Err(fail(&tx, 0, format!("Mounts left by an earlier installer run could not be removed: {}", errs.join("; "))));
        }
        if !opts.dry_run {
            for s in &stale_sessions {
                crate::stale_mounts::remove_empty_session(s);
            }
        }
        scrubbed = crate::stale_mounts::probe_without_sessions(probe, &stale_sessions);
        &scrubbed
    };
    if let Err(errs) = validate_plan(plan, probe) {
        return Err(fail(&tx, 0, format!("The plan was refused: {}", errs.join("; "))));
    }
    if !opts.dry_run {
        if let Err(e) = crate::squashfs::check_image(&plan.squashfs_path) {
            return Err(fail(&tx, 0, e));
        }
    }
    if !is_valid_target_dir(&opts.target_dir) {
        return Err(fail(
            &tx,
            0,
            format!(
                "The target {} must be a child mountpoint below {TARGET_PREFIX}*/<child> or {RUN_TARGET_PREFIX}*",
                opts.target_dir.display()
            ),
        ));
    }
    let (mut created_parent_dir, mut created_target_dir) = (false, false);
    if !opts.dry_run {
        (created_parent_dir, created_target_dir) =
            ensure_private_parent_and_mount_dir(&opts.target_dir).map_err(|e| fail(&tx, 0, e))?;
    }
    let mut guard = MountGuard::new(opts.dry_run);
    guard.set_target_root(&opts.target_dir);
    let mut ctx = Ctx {
        plan,
        probe,
        ex,
        tx: tx.clone(),
        target: opts.target_dir.clone(),
        step: 0,
        report: RunReport::default(),
        delay: opts.dry_step_delay,
        steps: if opts.dry_run && !opts.steps_in_dry_run {
            None
        } else {
            opts.step_command.clone().map(|c| (c, opts.step_timeouts.clone()))
        },
        esp_preflight: PreflightEspState::NotChecked,
        quiet_stdout: opts.quiet_stdout,
        cancel: opts.cancel.clone(),
        os_prober_confirmed_empty: false,
    };
    let result = install(&mut ctx, &mut guard);
    // always: flush the log into the target, sync target filesystems inside MountGuard::release, unmount (reverse order)
    if !ctx.dry() && guard.mounted().iter().any(|m| m == &ctx.target) {
        use std::os::unix::fs::OpenOptionsExt as _;
        let log = ctx.report.log.join("\n") + "\n";
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(ctx.t(pi::INSTALL_LOG))
        {
            let _ = f.write_all(log.as_bytes());
        }
    }
    let errs = guard.release(Some(&mut *ctx.ex));
    if !opts.dry_run {
        if created_target_dir && errs.is_empty() {
            let _ = std::fs::remove_dir(&ctx.target);
        }
        if created_parent_dir && errs.is_empty() {
            if let Some(parent) = ctx.target.parent() {
                if parent != Path::new(RUN_TARGET_PARENT) {
                    let _ = std::fs::remove_dir(parent);
                }
            }
        }
    }
    let mut report = std::mem::take(&mut ctx.report);
    report.commands = ctx.ex.record().to_vec();
    match result {
        Err(e) => {
            let msg = if errs.is_empty() {
                e
            } else {
                format!("{e} (Cleanup errors: {})", errs.join("; "))
            };
            Err(fail(&tx, ctx.step, msg))
        }
        Ok(()) if !errs.is_empty() => Err(fail(&tx, ctx.step, format!("Installed, but unmounting failed: {}", errs.join("; ")))),
        Ok(()) => {
            let _ = tx.send(ProgressEvent {
                step_idx: STAGES.len() - 1,
                step_count: STAGES.len(),
                stage: STAGES[STAGES.len() - 1].0.into(),
                detail: if opts.dry_run { "Dry run complete: nothing was written".into() } else { "NFUA OS is installed".into() },
                percent: 100.0,
                speed_mbs: None,
                eta_secs: Some(0),
                done: true,
                error: None,
            });
            Ok(report)
        }
    }
}

/// Read `search.fs_uuid` IDs from `EFI/ubuntu/grub.cfg` below `esp_dir` (empty when absent).
fn read_esp_stub_ids(esp_dir: &Path) -> Vec<String> {
    let Some(ub) = ci_child(esp_dir, "EFI").and_then(|e| ci_child(&e, pi::EFI_BOOTLOADER_ID)) else {
        return Vec::new();
    };
    let text = ci_child(&ub, "grub.cfg")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    pi::grub_stub_fs_ids(&text)
}

/// Inspect `EFI/ubuntu` on `esp_dir`, returning `(foreign_owner_opt, stub_ids)`.
fn inspect_shared_esp(c: &mut Ctx, esp_dir: &Path, own_root_dev: Option<&str>) -> (Option<String>, Vec<String>) {
    let Some(ub) = ci_child(esp_dir, "EFI").and_then(|e| ci_child(&e, pi::EFI_BOOTLOADER_ID)) else {
        return (None, Vec::new());
    };
    let cfg = ci_child(&ub, "grub.cfg");
    let has_boot = cfg.is_some() || ci_child(&ub, "shimx64.efi").is_some() || ci_child(&ub, "grubx64.efi").is_some();
    if !has_boot {
        return (None, Vec::new());
    }
    let text = cfg.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let mine = own_root_dev
        .and_then(|r| c.blkid("UUID", r).ok())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let ids = pi::grub_stub_fs_ids(&text);
    let owner = if text.is_empty() || text.to_ascii_lowercase().contains("cryptomount") || ids.is_empty() {
        Some("its partition could not be found out".to_string())
    } else if !mine.is_empty() && ids.contains(&mine) {
        None
    } else {
        ids.iter()
            .find_map(|u| c.ex.run("blkid", &["-U", u], None).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
            .or_else(|| Some(format!("UUID {}", ids[0])))
    };
    (owner, ids)
}

fn shared_esp_warning_prompt(efi: &str, owner: &str) -> (&'static str, String) {
    let where_str = if owner == "unknown" || owner == "its partition could not be found out" {
        "its partition could not be found out".to_string()
    } else {
        format!("on {owner}")
    };
    let title = "This EFI partition is shared with another system";
    let text = format!(
        "NFUA OS is about to use the EFI partition {efi}. It already holds the boot folder EFI/ubuntu of another system on this computer ({where_str}).\n\n\
         Several systems use this same folder name, so NFUA OS's boot files will replace that system's:\n\
         - That system will then start through NFUA OS's boot menu (it is listed there).\n\
         - When that system next updates its boot loader (GRUB), it takes the folder back, and NFUA OS then starts through that system's boot menu.\n\
         Nothing on that system's own partition is changed. A copy of its boot folder is kept in /var/backups/nfua-install on NFUA OS.\n\n\
         To keep the two systems apart, stop here and install again with \"Manual partitioning\", giving NFUA OS an EFI partition of its own (or a disk of its own with \"Erase disk\"). No disk changes have been made yet."
    );
    (title, text)
}

/// Pre-flight shared-EFI check BEFORE mutating partitions/filesystems so both
/// `continue_on_shared_esp == false` and an interactive "Stop installing" answer in `install-warning`
/// abort with zero disk changes, AND so ownership of our own pre-format stub is carried forward
/// across root formatting.
fn pre_flight_esp_check(c: &mut Ctx, g: &mut MountGuard) -> Result<(), String> {
    if !c.plan.uefi || c.dry() {
        return Ok(());
    }
    let (efi_part, own_root) = match &c.plan.mode {
        TargetMode::ShrinkAndInstallAlong { efi_part, .. } => (efi_part.as_deref(), None),
        TargetMode::ReplacePartition { root_part, efi_part } => (efi_part.as_deref(), Some(root_part.as_str())),
        TargetMode::Manual { efi_part, format_efi: false, root_part, .. } => {
            (efi_part.as_deref(), Some(root_part.as_str()))
        }
        _ => (None, None),
    };
    let Some(efi) = efi_part.map(str::to_string) else { return Ok(()) };
    let own_root = own_root.map(str::to_string);
    // Mount inside a dedicated 0700 parent directory so mounting vfat never exposes a child under /tmp.
    let esp_parent = create_private_temp_dir("/tmp/nfua-setup-espcheck-")?;
    let tmp = create_private_mount_child_in(&esp_parent, "mnt-")?;
    let mut preflight_state = PreflightEspState::NotChecked;
    let res = (|| -> Result<(), String> {
        g.mount(c.ex, &["-t", "vfat", "-o", "ro,umask=0077"], &efi, &tmp)?;
        let (owner_opt, stub_ids) = inspect_shared_esp(c, &tmp, own_root.as_deref());
        if let Some(owner) = owner_opt {
            if !c.plan.continue_on_shared_esp {
                return Err(format!(
                    "Installation stopped before any disk changes: the EFI partition {efi} is shared with another system's EFI/ubuntu boot folder (on {owner}). \
                     Install again with continue_on_shared_esp or choose a dedicated EFI partition."
                ));
            }
            if c.uses_steps() {
                let dialog = std::env::var("NFUA_INSTALL_DIALOG")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "/usr/libexec/nfua-live/install-warning".to_string());
                let (title, text) = shared_esp_warning_prompt(&efi, &owner);
                c.report.log.push(format!(
                    "pre-flight espcheck: the EFI partition {efi} holds another system's EFI/ubuntu ({owner}): warning shown"
                ));
                match c.ex.run_allow_codes(&dialog, &[title, &text], None, &[0, 3]) {
                    Ok((0, _)) => {}
                    Ok((3, _)) => {
                        return Err(format!(
                            "Installation stopped at the user's choice before any disk changes: the EFI partition {efi} is shared with another system ({owner}). \
                             Nothing was written to any disk. Install again with Manual partitioning and an EFI partition of its own."
                        ));
                    }
                    Ok((rc, _)) => {
                        if std::env::var("NFUA_CONTINUE_ON_SHARED_ESP").as_deref() == Ok("1") {
                            c.note(&format!("warning: shared-ESP dialog returned exit {rc}: NFUA_CONTINUE_ON_SHARED_ESP=1 set, continuing"));
                        } else {
                            return Err(format!(
                                "Installation stopped before any disk changes: the shared-ESP warning could not be shown (exit {rc}) and NFUA_CONTINUE_ON_SHARED_ESP is not 1"
                            ));
                        }
                    }
                    Err(e) => {
                        if std::env::var("NFUA_CONTINUE_ON_SHARED_ESP").as_deref() == Ok("1") {
                            c.note(&format!("warning: shared-ESP dialog could not be shown ({e}): NFUA_CONTINUE_ON_SHARED_ESP=1 set, continuing"));
                        } else {
                            return Err(format!(
                                "Installation stopped before any disk changes: the shared-ESP warning could not be shown ({e}) and NFUA_CONTINUE_ON_SHARED_ESP is not 1"
                            ));
                        }
                    }
                }
            }
            preflight_state = PreflightEspState::ForeignApproved { owner, stub_ids };
        } else {
            preflight_state = PreflightEspState::OwnedOrEmpty { stub_ids };
        }
        Ok(())
    })();
    let uerr = g.unmount_from(&tmp, c.ex);
    if uerr.is_ok() {
        let _ = std::fs::remove_dir(&tmp);
        let _ = std::fs::remove_dir(&esp_parent);
    }
    res?;
    uerr?;
    c.esp_preflight = preflight_state;
    Ok(())
}

fn install(c: &mut Ctx, g: &mut MountGuard) -> Result<(), String> {
    c.stage(0, "Checking the plan");
    pre_flight_esp_check(c, g)?;
    if !c.dry() {
        if c.plan.encrypt_luks2 {
            let mapper = format!("/dev/mapper/{}", pi::CRYPT_MAPPER_NAME);
            if Path::new(&mapper).exists() {
                return Err(format!(
                    "Stale encrypted mapping {mapper} already exists: close it (`cryptsetup close {}`) before installing with LUKS2",
                    pi::CRYPT_MAPPER_NAME
                ));
            }
        }
        let live = crate::probe::probe_system_fast()?;
        crate::probe::verify_target_disk_unchanged(c.probe, &live, &c.plan.mode)?;
        // Once more right before the first destructive command: the medium may have gone away or
        // the file may have been swapped since the plan was checked.
        crate::squashfs::check_image(&c.plan.squashfs_path)?;
    }
    let mut dev = partition(c)?;
    format(c, g, &mut dev)?;
    mount_target(c, g, &dev)?;
    esp_check(c, &dev)?;
    copy_system(c)?;
    mount_chroot_fs(c, g)?;
    configure(c, &dev)?;
    create_user(c, g, &dev)?;
    remove_live(c)?;
    install_language_extras(c)?;
    hardware_defaults(c)?;
    boot_loader(c, &dev)?;
    c.stage(11, "Writing everything to disk");
    Ok(())
}

/// Verify a kernel-visible partition node below `sys` (`/sys`) and `dev_dir` (`/dev`) matches
/// the exact parent disk, partition number, start sector, and sector count from `sfdisk -J`.
pub(crate) fn verify_kernel_partition_matches(
    sys: &Path,
    dev_dir: &Path,
    disk: &str,
    expected: &crate::shrink::SfdiskPart,
    sectorsize: u64,
) -> Result<(), String> {
    let part_name = Path::new(&expected.node)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("Invalid partition path {}", expected.node))?;
    let disk_name = Path::new(disk)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("Invalid disk path {disk}"))?;
    let want_num = partition_number(&expected.node)
        .ok_or_else(|| format!("Cannot parse partition number of {}", expected.node))?;
    if !dev_dir.join(part_name).exists() {
        return Err(format!("Partition device node {} does not exist", expected.node));
    }
    let sys_part = sys.join("class/block").join(part_name);
    let real_sys = std::fs::canonicalize(&sys_part)
        .map_err(|e| format!("Kernel sysfs entry {} missing ({e})", sys_part.display()))?;
    let parent_name = real_sys
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if parent_name != disk_name {
        return Err(format!(
            "Kernel partition {} has parent disk {:?}, expected {:?}",
            expected.node, parent_name, disk_name
        ));
    }
    let kern_num: u32 = std::fs::read_to_string(real_sys.join("partition"))
        .map_err(|e| format!("Read kernel partition number for {}: {e}", expected.node))?
        .trim()
        .parse()
        .map_err(|_| format!("Invalid kernel partition number for {}", expected.node))?;
    if kern_num != want_num {
        return Err(format!(
            "Kernel partition number mismatch on {}: got {kern_num}, expected {want_num}",
            expected.node
        ));
    }
    let scale = (sectorsize.max(512)) / 512;
    let want_start_512 = expected.start.saturating_mul(scale);
    let want_size_512 = expected.size.saturating_mul(scale);
    let kern_start: u64 = std::fs::read_to_string(real_sys.join("start"))
        .map_err(|e| format!("Read kernel start sector for {}: {e}", expected.node))?
        .trim()
        .parse()
        .map_err(|_| format!("Invalid kernel start sector for {}", expected.node))?;
    let kern_size: u64 = std::fs::read_to_string(real_sys.join("size"))
        .map_err(|e| format!("Read kernel size for {}: {e}", expected.node))?
        .trim()
        .parse()
        .map_err(|_| format!("Invalid kernel size for {}", expected.node))?;
    if kern_start != want_start_512 || kern_size != want_size_512 {
        return Err(format!(
            "Stale kernel partition geometry for {} (kernel start={kern_start} size={kern_size}, on-disk start={want_start_512} size={want_size_512})",
            expected.node
        ));
    }
    Ok(())
}

fn verify_kernel_partitions(
    c: &Ctx,
    disk: &str,
    table: &crate::shrink::SfdiskTable,
    expected_nodes: &[&str],
) -> Result<(), String> {
    if c.dry() {
        return Ok(());
    }
    for &node in expected_nodes {
        let part = table
            .partitions
            .iter()
            .find(|p| p.node == node)
            .ok_or_else(|| format!("Expected partition {node} missing from on-disk sfdisk table for {disk}"))?;
        let mut last_err = String::new();
        let mut matched = false;
        for attempt in 0..10 {
            match verify_kernel_partition_matches(Path::new("/sys"), Path::new("/dev"), disk, part, table.sectorsize) {
                Ok(()) => {
                    matched = true;
                    break;
                }
                Err(e) => {
                    last_err = e;
                    if attempt + 1 < 10 {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            }
        }
        if !matched {
            return Err(format!("Refusing to format/write stale partition node {node}: {last_err}"));
        }
    }
    Ok(())
}

fn reread_partition_table(c: &mut Ctx, disk: &str, expected_parts: &[&str]) -> Result<(), String> {
    if let Err(e1) = c.run("partprobe", &[disk]) {
        c.report.log.push(format!("partprobe {disk} failed ({e1}); trying partx -u {disk}"));
        if let Err(e2) = c.run("partx", &["-u", disk]) {
            return Err(format!(
                "Failed to inform kernel of updated partition table on {disk}: partprobe ({e1}); partx -u ({e2})"
            ));
        }
    }
    c.run("udevadm", &["settle", "--timeout=30"])?;
    if !c.dry() {
        for part in expected_parts {
            if !Path::new(part).exists() {
                let mut found = false;
                for _ in 0..10 {
                    std::thread::sleep(Duration::from_millis(200));
                    if Path::new(part).exists() {
                        found = true;
                        break;
                    }
                }
                if !found {
                    return Err(format!(
                        "Partition node {part} did not appear after updating partition table on {disk}"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Immediately before whole-disk mutation (`wipefs`), double-check that the whole disk itself is
/// neither mounted nor held by any active device-mapper / RAID holder.
fn check_whole_disk_not_busy(c: &Ctx, disk: &str) -> Result<(), String> {
    if let Some(d) = c.probe.disk(disk) {
        if let Some(m) = d.mountpoint.as_deref().filter(|m| !crate::probe::is_transient_probe_mount(m)) {
            return Err(format!("Refusing to erase {disk}: whole disk is mounted at {m}"));
        }
        if !d.active_holders.is_empty() {
            return Err(format!(
                "Refusing to erase {disk}: whole disk has active device mapping(s) ({})",
                d.active_holders.join(", ")
            ));
        }
    }
    if !c.dry() {
        if let Some(name) = Path::new(disk).file_name().and_then(|n| n.to_str()) {
            let holders_dir = Path::new("/sys/block").join(name).join("holders");
            if let Ok(mut rd) = std::fs::read_dir(&holders_dir) {
                if let Some(Ok(first)) = rd.next() {
                    return Err(format!(
                        "Refusing to erase {disk}: active kernel holder {} present in {}",
                        first.file_name().to_string_lossy(),
                        holders_dir.display()
                    ));
                }
            }
        }
        if let Ok(mi) = std::fs::read_to_string("/proc/self/mountinfo") {
            for line in mi.lines() {
                if let Some((_, rhs)) = line.split_once(" - ") {
                    let mut fields = rhs.split_whitespace();
                    let _fstype = fields.next();
                    let source = fields.next().unwrap_or("");
                    if source == disk {
                        return Err(format!("Refusing to erase {disk}: whole disk is mounted in /proc/self/mountinfo"));
                    }
                }
            }
        }
    }
    Ok(())
}

fn partition(c: &mut Ctx) -> Result<Devices, String> {
    c.stage(1, "Preparing partitions");
    match c.plan.mode.clone() {
        TargetMode::EraseDisk { disk } => {
            check_whole_disk_not_busy(c, &disk)?;
            c.emit(&format!("Erasing {disk}"), 0.1, None, None);
            c.run("wipefs", &["--all", "--force", &disk])?;
            let disk_bytes = c.probe.disk(&disk).map_or(0, |d| d.size_bytes);
            let bios_gpt = crate::plan::bios_erase_uses_gpt(c.plan.uefi, disk_bytes);
            let script = match (c.plan.uefi, bios_gpt, c.plan.encrypt_luks2) {
                (true, _, true) => format!(
                    "label: gpt\nsize={}MiB, type={}, name=\"EFI\"\nsize={}MiB, type={}, name=\"NFUA BOOT\"\ntype={}, name=\"NFUA OS\"\n",
                    crate::plan::ESP_SIZE_MIB,
                    ESP_PARTTYPE.to_ascii_uppercase(),
                    crate::plan::BOOT_SIZE_MIB,
                    LINUX_PARTTYPE.to_ascii_uppercase(),
                    LINUX_PARTTYPE.to_ascii_uppercase()
                ),
                (true, _, false) => format!(
                    "label: gpt\nsize={}MiB, type={}, name=\"EFI\"\ntype={}, name=\"NFUA OS\"\n",
                    crate::plan::ESP_SIZE_MIB,
                    ESP_PARTTYPE.to_ascii_uppercase(),
                    LINUX_PARTTYPE.to_ascii_uppercase()
                ),
                (false, true, true) => format!(
                    "label: gpt\nsize=1MiB, type={}, name=\"BIOS boot\"\nsize={}MiB, type={}, name=\"NFUA BOOT\"\ntype={}, name=\"NFUA OS\"\n",
                    crate::probe::BIOS_GRUB_PARTTYPE.to_ascii_uppercase(),
                    crate::plan::BOOT_SIZE_MIB,
                    LINUX_PARTTYPE.to_ascii_uppercase(),
                    LINUX_PARTTYPE.to_ascii_uppercase()
                ),
                (false, true, false) => format!(
                    "label: gpt\nsize=1MiB, type={}, name=\"BIOS boot\"\ntype={}, name=\"NFUA OS\"\n",
                    crate::probe::BIOS_GRUB_PARTTYPE.to_ascii_uppercase(),
                    LINUX_PARTTYPE.to_ascii_uppercase()
                ),
                (false, false, true) => format!(
                    "label: dos\nsize={}MiB, type=83, bootable\ntype=83\n",
                    crate::plan::BOOT_SIZE_MIB
                ),
                (false, false, false) => "label: dos\ntype=83, bootable\n".to_string(),
            };
            c.emit(&format!("Writing a new partition table on {disk}"), 0.4, None, None);
            c.ex.run("sfdisk", &["--wipe", "always", "--wipe-partitions", "always", &disk], Some(&script))?;
            c.report.log.push(format!("partition table of {disk}:\n{script}"));
            let (efi, boot, root) = match (c.plan.uefi, bios_gpt, c.plan.encrypt_luks2) {
                (true, _, true) => (Some(partition_path(&disk, 1)), Some(partition_path(&disk, 2)), partition_path(&disk, 3)),
                (true, _, false) => (Some(partition_path(&disk, 1)), None, partition_path(&disk, 2)),
                (false, true, true) => (None, Some(partition_path(&disk, 2)), partition_path(&disk, 3)),
                (false, true, false) => (None, None, partition_path(&disk, 2)),
                (false, false, true) => (None, Some(partition_path(&disk, 1)), partition_path(&disk, 2)),
                (false, false, false) => (None, None, partition_path(&disk, 1)),
            };
            let mut expected: Vec<&str> = Vec::new();
            if let Some(e) = &efi {
                expected.push(e.as_str());
            }
            if let Some(b) = &boot {
                expected.push(b.as_str());
            }
            expected.push(root.as_str());
            reread_partition_table(c, &disk, &expected)?;
            if !c.dry() {
                let after_json = c.run("sfdisk", &["-J", &disk])?;
                let after_tbl = crate::shrink::parse_sfdisk_json(&after_json)?;
                verify_kernel_partitions(c, &disk, &after_tbl, &expected)?;
            }
            Ok(Devices {
                root,
                luks_part: None,
                format_root: true,
                boot,
                format_boot: c.plan.encrypt_luks2,
                format_efi: efi.is_some(),
                efi,
                home: None,
                format_home: false,
                disk,
            })
        }
        TargetMode::ShrinkAndInstallAlong { source_part, efi_part, new_existing_bytes, nfua_alloc_bytes } => {
            let (disk_info, part_info) = c
                .probe
                .partition(&source_part)
                .ok_or_else(|| format!("Partition {source_part} was not found"))?;
            crate::shrink::check_mbr_shrink_eligibility(disk_info, part_info, nfua_alloc_bytes)?;
            let sp = crate::shrink::shrink_plan_exact(part_info, new_existing_bytes, nfua_alloc_bytes)?;
            let disk = disk_info.path.clone();
            let _src_num = partition_number(&source_part)
                .ok_or_else(|| format!("Cannot determine partition number of {source_part}"))?;
            let new_mib = sp.new_existing_bytes / crate::shrink::MIB;
            let nfua_mib = sp.nfua_alloc_bytes / crate::shrink::MIB;
            let is_gpt = disk_info.pttype == "gpt" || (disk_info.pttype.is_empty() && c.plan.uefi);

            // 1. Validate partition table geometry, save original dump backup, and run `sfdisk --no-act`
            //    BEFORE resizing anything.
            let (before_table, geom, table_script, backup_path) = if c.dry() {
                c.emit(&format!("Validating partition layout on {disk}"), 0.08, None, None);
                c.run("sfdisk", &["-J", &disk])?;
                c.run("sfdisk", &["-d", &disk])?;
                c.run("sfdisk", &["--no-act", "--no-reread", &disk])?;
                let secs = crate::shrink::MIB / 512;
                let g = crate::shrink::ShrinkSfdiskGeom {
                    sectorsize: 512,
                    new_existing_sectors: new_mib * secs,
                    new_start_sector: 2048 + new_mib * secs,
                    create_sectors: nfua_mib * secs,
                    create_mib: nfua_mib,
                    is_gpt,
                };
                let preview_script = if g.is_gpt {
                    format!(
                        "{source_part} : size={}\nstart={}, size={}, type={}, name=\"NFUA OS\"\n",
                        g.new_existing_sectors,
                        g.new_start_sector,
                        g.create_sectors,
                        LINUX_PARTTYPE.to_ascii_uppercase()
                    )
                } else {
                    format!(
                        "{source_part} : size={}\nstart={}, size={}, type=83\n",
                        g.new_existing_sectors, g.new_start_sector, g.create_sectors
                    )
                };
                (None, g, preview_script, None)
            } else {
                c.emit(&format!("Validating partition layout on {disk}"), 0.08, None, None);
                let before_json = c.run("sfdisk", &["-J", &disk])?;
                let before_table = crate::shrink::parse_sfdisk_json(&before_json)?;
                let dump = c.run("sfdisk", &["-d", &disk])?;
                let geom = crate::shrink::compute_shrink_sfdisk_geom(
                    &before_table,
                    &source_part,
                    sp.new_existing_bytes,
                    sp.nfua_alloc_bytes,
                )?;
                let table_script = crate::shrink::build_sfdisk_noact_script(&dump, &source_part, &geom)?;
                let noact_out = c.ex.run("sfdisk", &["--no-act", "--no-reread", &disk], Some(&table_script))?;
                crate::shrink::verify_sfdisk_noact_output(&noact_out, before_table.partitions.len())?;
                // Save original partition table dump inside the installer's 0700 parent directory before any mutation.
                let backup_file = c.target.parent().and_then(|parent| {
                    let disk_tag = Path::new(&disk).file_name()?.to_str()?;
                    let rel = format!("sfdisk-backup-{disk_tag}.dump");
                    pi::write_atomic_secure_under(parent, &rel, dump.as_bytes(), 0o600).ok()?;
                    Some(parent.join(rel))
                });
                if let Some(bp) = &backup_file {
                    c.report.log.push(format!("saved pre-shrink partition table dump of {disk} to {}", bp.display()));
                }
                (Some(before_table), geom, table_script, backup_file)
            };

            // 2. Filesystem readiness checks (NTFS hibernation/Fast Startup/dirty OR ext4 fsck) + shrink.
            match sp.fs_type {
                crate::shrink::ShrinkFs::Ntfs => {
                    let size_arg = format!("{new_mib}Mi");
                    c.emit(&format!("Checking {source_part} before shrinking"), 0.15, None, None);
                    if let Err(e) = c.run("ntfsinfo", &["-m", &source_part]) {
                        return Err(format!(
                            "NTFS volume {source_part} is dirty or hibernated (Windows Fast Startup): boot Windows, disable Fast Startup ('powercfg /h off'), run 'chkdsk /f', and shut down completely before shrinking (partition table on {disk} was not modified) ({e})"
                        ));
                    }
                    if let Err(e) = c.run("ntfsresize", &["--no-action", "--no-progress-bar", "--size", &size_arg, &source_part]) {
                        return Err(format!(
                            "NTFS volume {source_part} failed shrink pre-check (partition table on {disk} was not modified; if Windows Fast Startup/hibernation or unclean journal is reported, run 'chkdsk /f' and disable Fast Startup first): {e}"
                        ));
                    }
                    c.emit(&format!("Shrinking NTFS filesystem on {source_part}"), 0.35, None, None);
                    c.run("ntfsresize", &["--force", "--size", &size_arg, &source_part]).map_err(|e| {
                        format!(
                            "NTFS filesystem shrink on {source_part} failed (partition table on {disk} was not modified): {e}"
                        )
                    })?;
                }
                crate::shrink::ShrinkFs::Ext4 => {
                    let size_arg = format!("{new_mib}M");
                    c.emit(&format!("Checking ext4 filesystem on {source_part}"), 0.15, None, None);
                    // e2fsck exits 0 (clean) or 1 (filesystem errors corrected); >= 2 is non-recoverable without intervention.
                    let (code, _) = c
                        .ex
                        .run_allow_codes("e2fsck", &["-f", "-p", &source_part], None, &[0, 1])
                        .map_err(|e| format!("ext4 check on {source_part} failed (partition table on {disk} was not modified): {e}"))?;
                    if code == 1 {
                        c.report.log.push(format!("e2fsck -f -p corrected filesystem errors on {source_part} (exit 1)"));
                    }
                    c.emit(&format!("Shrinking ext4 filesystem on {source_part}"), 0.35, None, None);
                    c.run("resize2fs", &[&source_part, &size_arg]).map_err(|e| {
                        format!("ext4 filesystem shrink on {source_part} failed (partition table on {disk} was not modified): {e}")
                    })?;
                }
            }

            // 3. Apply shrunk boundary + appended NFUA OS partition atomically in one `sfdisk` write.
            c.emit(&format!("Updating partition table on {disk}"), 0.7, None, None);
            if let Err(e) = c.ex.run("sfdisk", &["--no-reread", &disk], Some(&table_script)) {
                let recovery = match &backup_path {
                    Some(bp) => format!(
                        "Original partition table dump was saved to {}; inspect with `sfdisk -d {disk}` and restore if needed via `sfdisk {disk} < {}` (note: {} filesystem was already shrunk to {new_mib} MiB).",
                        bp.display(),
                        bp.display(),
                        sp.fs_type.display_label()
                    ),
                    None => format!(
                        "Inspect `sfdisk -d {disk}` before retrying (note: {} filesystem on {source_part} was already shrunk to {new_mib} MiB).",
                        sp.fs_type.display_label()
                    ),
                };
                return Err(format!("Atomic partition table write on {disk} failed: {e}. {recovery}"));
            }
            c.report.log.push(format!("shrink & create on {disk}:\n{table_script}"));
            reread_partition_table(c, &disk, &[source_part.as_str()])?;

            let root = if c.dry() {
                partition_path(&disk, crate::shrink::next_unused_part_num(disk_info))
            } else {
                let before_tbl = before_table.as_ref().ok_or_else(|| "Missing pre-shrink sfdisk table".to_string())?;
                let after_json = c.run("sfdisk", &["-J", &disk])?;
                let after_tbl = crate::shrink::parse_sfdisk_json(&after_json)?;
                let used_nums: Vec<u32> = before_tbl.partitions.iter().filter_map(|p| partition_number(&p.node)).collect();
                let want_part_num = (1u32..).find(|n| !used_nums.contains(n));
                let found = crate::shrink::find_new_sfdisk_partition(
                    before_tbl,
                    &after_tbl,
                    geom.new_start_sector,
                    geom.create_sectors,
                    want_part_num,
                )
                .ok_or_else(|| {
                    format!(
                        "Could not verify newly created NFUA OS partition (start={}, size={}) in sfdisk -J output for {disk}",
                        geom.new_start_sector, geom.create_sectors
                    )
                })?;
                verify_kernel_partitions(c, &disk, &after_tbl, &[source_part.as_str(), found.as_str()])?;
                found
            };
            Ok(Devices {
                root,
                luks_part: None,
                format_root: true,
                boot: None,
                format_boot: false,
                efi: efi_part.filter(|_| c.plan.uefi),
                format_efi: false,
                home: None,
                format_home: false,
                disk,
            })
        }
        TargetMode::ReplacePartition { root_part, efi_part } => {
            c.emit("Keeping the partition table as it is", 1.0, None, None);
            let disk = crate::probe::disk_of_partition(&root_part).unwrap_or_default();
            Ok(Devices { root: root_part, luks_part: None, format_root: true, boot: None, format_boot: false, efi: efi_part.filter(|_| c.plan.uefi), format_efi: false, home: None, format_home: false, disk })
        }
        TargetMode::Manual { root_part, format_root, efi_part, format_efi, home_part, format_home } => {
            c.emit("Keeping the partition table as it is", 1.0, None, None);
            let disk = crate::probe::disk_of_partition(&root_part).unwrap_or_default();
            Ok(Devices { root: root_part, luks_part: None, format_root, boot: None, format_boot: false, efi: efi_part.filter(|_| c.plan.uefi), format_efi, home: home_part, format_home, disk })
        }
    }
}

fn mkfs(c: &mut Ctx, fs: RootFs, dev: &str, label: &str) -> Result<(), String> {
    match fs {
        RootFs::Btrfs => c.run("mkfs.btrfs", &["-f", "-L", label, dev]).map(|_| ()),
        RootFs::Ext4 => c.run("mkfs.ext4", &["-F", "-q", "-L", label, dev]).map(|_| ()),
    }
}

fn format(c: &mut Ctx, g: &mut MountGuard, d: &mut Devices) -> Result<(), String> {
    c.stage(2, "Formatting");
    let fs = c.plan.root_fs;
    if let (Some(e), true) = (&d.efi, d.format_efi) {
        c.emit(&format!("Formatting {e} as FAT32 (EFI)"), 0.1, None, None);
        c.run("wipefs", &["--all", "--force", e])?;
        c.run("mkfs.vfat", &["-F", "32", "-n", "EFI", e])?;
    }
    if let (Some(b), true) = (&d.boot, d.format_boot) {
        c.emit(&format!("Formatting {b} as ext4 (/boot)"), 0.2, None, None);
        c.run("wipefs", &["--all", "--force", b])?;
        c.run("mkfs.ext4", &["-F", "-q", "-L", "NFUA BOOT", b])?;
    }
    if d.format_root {
        if c.plan.encrypt_luks2 {
            let raw = d.root.clone();
            c.emit(&format!("Encrypting {raw} with LUKS2"), 0.25, None, None);
            c.run("wipefs", &["--all", "--force", &raw])?;
            c.ex.run(
                "cryptsetup",
                &[
                    "luksFormat",
                    "--type",
                    "luks2",
                    "--cipher",
                    "aes-xts-plain64",
                    "--key-size",
                    "512",
                    "--hash",
                    "sha512",
                    "--pbkdf",
                    "argon2id",
                    "--batch-mode",
                    "--key-file",
                    "-",
                    &raw,
                ],
                Some(&c.plan.luks_passphrase),
            )?;
            c.emit("Opening encrypted volume", 0.35, None, None);
            c.ex.run(
                "cryptsetup",
                &["open", "--key-file", "-", &raw, pi::CRYPT_MAPPER_NAME],
                Some(&c.plan.luks_passphrase),
            )?;
            g.track_luks(pi::CRYPT_MAPPER_NAME);
            d.luks_part = Some(raw);
            d.root = format!("/dev/mapper/{}", pi::CRYPT_MAPPER_NAME);
        } else {
            c.run("wipefs", &["--all", "--force", &d.root])?;
        }
        c.emit(&format!("Formatting {} as {}", d.root, fs.as_str()), 0.5, None, None);
        mkfs(c, fs, &d.root, "NFUA OS")?;
    }
    if let (Some(h), true) = (&d.home, d.format_home) {
        c.emit(&format!("Formatting {h} as {}", fs.as_str()), 0.8, None, None);
        c.run("wipefs", &["--all", "--force", h])?;
        mkfs(c, fs, h, "NFUA HOME")?;
    }
    c.run("udevadm", &["settle", "--timeout=30"])?;
    Ok(())
}

/// Root is btrfs laid out with our subvolumes (formatted now as btrfs).
fn uses_subvols(c: &Ctx, d: &Devices) -> bool {
    d.format_root && c.plan.root_fs == RootFs::Btrfs
}

fn root_fstype(c: &mut Ctx, d: &Devices) -> Result<String, String> {
    if d.format_root {
        return Ok(c.plan.root_fs.as_str().into());
    }
    match c.probe.partition(&d.root) {
        Some((_, p)) if !p.fstype.is_empty() => Ok(p.fstype.clone()),
        _ => c.blkid("TYPE", &d.root),
    }
}

/// Verify a freshly mounted root filesystem is empty (except optional `lost+found`).
pub fn check_root_mount_empty(dir: &Path) -> Result<(), String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("read root mount {}: {e}", dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("read root mount entry in {}: {e}", dir.display()))?;
        let name = entry.file_name();
        if name != "lost+found" {
            return Err(format!(
                "Refusing install onto non-empty root filesystem at {} (found {})",
                dir.display(),
                name.to_string_lossy()
            ));
        }
    }
    Ok(())
}

fn mount_target(c: &mut Ctx, g: &mut MountGuard, d: &Devices) -> Result<(), String> {
    c.stage(3, "Mounting the new system");
    let target = c.target.clone();
    if !c.dry() && target.exists() && std::fs::read_dir(&target).map(|mut r| r.next().is_some()).unwrap_or(false) {
        return Err(format!("{} is not empty (left mounted by an earlier run?)", target.display()));
    }
    if uses_subvols(c, d) {
        let parent = target.parent().ok_or_else(|| format!("Target {} has no parent directory", target.display()))?;
        let top = if c.dry() {
            parent.join("top")
        } else {
            create_private_mount_child_in(parent, "top-")?
        };
        let subvol_res = (|| -> Result<(), String> {
            g.mount(c.ex, &["-t", "btrfs", "-o", "subvolid=5"], &d.root, &top)?;
            if !c.dry() {
                check_root_mount_empty(&top)?;
            }
            for (sv, _) in pi::BTRFS_SUBVOLS {
                if *sv == "@home" && d.home.is_some() {
                    continue;
                }
                let p = top.join(sv).to_string_lossy().to_string();
                c.run("btrfs", &["subvolume", "create", &p])?;
            }
            // The snapshot store is root's alone, with the engine state that survives a rollback.
            let snaps = top.join("@snapshots").to_string_lossy().to_string();
            c.run("chmod", &["0700", &snaps])?;
            let state = format!("{snaps}/.nfua");
            c.run("mkdir", &["-m", "0700", &state])?;
            Ok(())
        })();
        let umount_res = g.unmount_from(&top, c.ex);
        if !c.dry() && umount_res.is_ok() {
            let _ = std::fs::remove_dir(&top);
        }
        subvol_res?;
        umount_res?;
        for (sv, mp) in pi::BTRFS_SUBVOLS {
            if *sv == "@home" && d.home.is_some() {
                continue;
            }
            let opts = format!("{},subvol={sv}", pi::BTRFS_OPTS);
            let dst = c.t(mp);
            g.mount(c.ex, &["-t", "btrfs", "-o", &opts], &d.root, &dst)?;
            if *mp == "/" {
                g.make_rslave(c.ex, &target)?;
            }
        }
    } else {
        let fstype = root_fstype(c, d)?;
        g.mount(c.ex, &["-t", &fstype, "-o", "noatime"], &d.root, &target)?;
        g.make_rslave(c.ex, &target)?;
        if !c.dry() {
            check_root_mount_empty(&target)?;
        }
    }
    if let Some(h) = &d.home {
        if d.format_home {
            let dst = c.t("/home");
            g.mount(c.ex, &["-o", "noatime"], h, &dst)?;
        } else {
            // Preserved /home partition: keep unmounted during `unsquashfs -f` and `userdel --remove`
            // so extraction and live-user removal can never overwrite or delete preserved user files.
            c.report.log.push(format!(
                "keep /home: deferring mount of {h} until after system extraction and live-account removal"
            ));
        }
    }
    if let Some(b) = &d.boot {
        let dst = c.t("/boot");
        g.mount(c.ex, &["-t", "ext4", "-o", "defaults"], b, &dst)?;
    }
    if let Some(e) = &d.efi {
        let dst = c.t("/boot/efi");
        g.mount(c.ex, &["-t", "vfat", "-o", "umask=0077"], e, &dst)?;
    }
    c.emit("Mounted", 1.0, None, None);
    Ok(())
}

/// Case-insensitive child lookup (FAT keeps the case it was given: `EFI/Boot`).
fn ci_child(dir: &Path, name: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| {
        p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case(name))
    })
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)?.flatten() {
        let p = e.path();
        let to = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&p, &to)?;
        } else {
            std::fs::copy(&p, &to)?;
        }
    }
    Ok(())
}

/// Another system's `EFI/ubuntu` on the chosen ESP: warn (or stop when the plan says so) and keep
/// a copy of the folder on the new system. Carries forward the preflight ownership decision and
/// stub identity from `pre_flight_esp_check` so formatting root (which changes its UUID) never
/// falsely classifies our own pre-existing stub as foreign post-format.
fn esp_check(c: &mut Ctx, d: &Devices) -> Result<(), String> {
    c.stage(4, "Looking at the EFI partition");
    if c.uses_steps() {
        let env: &[(&str, &str)] = if c.esp_preflight != PreflightEspState::NotChecked {
            &[("NFUA_ESP_PRECHECKED", "1")]
        } else {
            &[]
        };
        return c
            .install_step_env("espcheck", 0.1, env)
            .map_err(|e| format!("Installation stopped at the EFI partition check: {e}"));
    }
    if !c.plan.uefi || c.dry() || d.format_efi {
        c.emit("Nothing to check", 1.0, None, None);
        return Ok(());
    }
    let esp = c.t("/boot/efi");
    let Some(ub) = ci_child(&esp, "EFI").and_then(|e| ci_child(&e, pi::EFI_BOOTLOADER_ID)) else {
        c.emit("The EFI partition holds no other system's boot folder", 1.0, None, None);
        return Ok(());
    };
    let cur_ids = read_esp_stub_ids(&esp);
    let owner = match c.esp_preflight.clone() {
        PreflightEspState::OwnedOrEmpty { stub_ids } if stub_ids == cur_ids => {
            c.emit("The EFI boot folder belongs to no other installed system: NFUA OS uses it", 1.0, None, None);
            return Ok(());
        }
        PreflightEspState::ForeignApproved { owner, stub_ids } if stub_ids == cur_ids => owner,
        _ => {
            let (owner_opt, _) = inspect_shared_esp(c, &esp, Some(&d.root));
            let Some(owner) = owner_opt else {
                c.emit("The EFI boot folder belongs to no other installed system: NFUA OS uses it", 1.0, None, None);
                return Ok(());
            };
            owner
        }
    };
    if !c.plan.continue_on_shared_esp {
        return Err(format!(
            "Installation stopped: the EFI partition is shared with another system's EFI/ubuntu boot folder (on {owner}). \
             Nothing was written to it. Install again with an EFI partition of its own."
        ));
    }
    c.note(&format!(
        "warning: the EFI partition holds another system's EFI/ubuntu boot folder (on {owner}); that system will start \
         through NFUA OS's boot menu. A copy is kept in /var/backups/nfua-install/EFI-ubuntu-before-install"
    ));
    let bak = c.t(&format!("/var/backups/nfua-install/EFI-{}-before-install", pi::EFI_BOOTLOADER_ID));
    if let Err(e) = copy_dir(&ub, &bak) {
        c.note(&format!("warning: could not copy the other system's EFI/ubuntu: {e}"));
    }
    Ok(())
}

fn copy_system(c: &mut Ctx) -> Result<(), String> {
    c.stage(5, "Copying the system");
    let sq = c.plan.squashfs_path.to_string_lossy().to_string();
    let target = c.target.to_string_lossy().to_string();
    let total = if c.probe.squashfs_unpacked_bytes > 0 { c.probe.squashfs_unpacked_bytes } else { c.probe.squashfs_bytes * 3 };
    let start = Instant::now();
    let mut last = -1.0f32;
    let tx = c.tx.clone();
    let base = c.base_percent();
    let share = STAGES[5].1;
    let simulated = c.dry();
    let mut on_line = |l: &str| {
        let Some(p) = parse_unsquashfs_progress(l) else { return };
        if p <= last {
            return;
        }
        last = p;
        let (speed, eta) = if simulated {
            // a dry run shows what the bar looks like at a typical USB 3 speed
            const SIM_MBS: f32 = 180.0;
            (Some(SIM_MBS), Some((total as f32 * (100.0 - p) / 100.0 / (SIM_MBS * 1_000_000.0)).round() as u32))
        } else {
            copy_rate(total, p, start.elapsed())
        };
        let _ = tx.send(ProgressEvent {
            step_idx: 5,
            step_count: STAGES.len(),
            stage: STAGES[5].0.into(),
            detail: format!("Copying system files: {p:.0}%"),
            percent: base + share * p / 100.0,
            speed_mbs: speed,
            eta_secs: eta,
            done: false,
            error: None,
        });
    };
    c.ex.run_lines("unsquashfs", &["-f", "-percentage", "-d", &target, &sq], &mut on_line)?;
    c.report.log.push(format!("system copied from {sq} in {:.0} s", start.elapsed().as_secs_f32()));
    Ok(())
}

fn mount_chroot_fs(c: &mut Ctx, g: &mut MountGuard) -> Result<(), String> {
    // `--bind` mounts automatically get `mount --make-rslave <dst>` inside `MountGuard::mount`,
    // so `/dev/pts` (mounted as a fresh `devpts` AFTER `--make-rslave` on `/dev`) and `/run/udev`
    // never propagate mount/unmount events back to the live host.
    let binds: &[(&[&str], &str, &str)] = &[
        (&["-t", "proc"], "proc", "/proc"),
        (&["-t", "sysfs"], "sys", "/sys"),
        (&["--bind"], "/dev", "/dev"),
        (&["-t", "devpts", "-o", "gid=5,mode=620,ptmxmode=0666"], "devpts", "/dev/pts"),
        (&["-t", "tmpfs"], "tmpfs", "/run"),
        (&["--bind"], "/run/udev", "/run/udev"),
    ];
    for (args, src, dst) in binds {
        let to = c.t(dst);
        g.mount(c.ex, args, src, &to)?;
    }
    if c.plan.uefi {
        let to = c.t("/sys/firmware/efi/efivars");
        g.mount(c.ex, &["-t", "efivarfs"], "efivarfs", &to)?;
    }
    Ok(())
}

fn probe_has_other_os(c: &Ctx) -> bool {
    crate::plan::other_os_present(c.plan, c.probe)
}

/// True when `EraseDisk` wiped the only disk holding any OS-capable or ESP partition
/// (no other OS partitions exist outside the wiped target disk).
fn no_other_os_possible(plan: &InstallPlan, probe: &SystemProbe) -> bool {
    if crate::plan::other_os_present(plan, probe) {
        return false;
    }
    match &plan.mode {
        TargetMode::EraseDisk { disk } => !probe.target_disks().into_iter().any(|d| {
            d.path != *disk
                && d.partitions.iter().any(|p| {
                    p.is_esp
                        || !matches!(
                            p.os_hint.as_deref(),
                            Some(
                                "Linux swap"
                                    | "exFAT data"
                                    | "FAT data"
                                    | "BIOS boot"
                                    | "Reserved (other system)"
                            )
                        )
                })
        }),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LocaleGenAction {
    SkipPrebuilt,
    KeepExisting(String),
    FullRegen,
}

/// Skip `locale-gen` when the chosen locale is already pre-compiled into
/// `/usr/lib/locale/locale-archive` (EN/UK from ISO build), or compile only the extra locale
/// with `--keep-existing` so pre-built locales are never wiped and recompiled.
fn decide_locale_gen(posix_locale: &str, archive_exists_nonempty: bool) -> LocaleGenAction {
    if !archive_exists_nonempty || posix_locale.is_empty() {
        return LocaleGenAction::FullRegen;
    }
    if matches!(posix_locale, "en_US.UTF-8" | "uk_UA.UTF-8") {
        LocaleGenAction::SkipPrebuilt
    } else {
        LocaleGenAction::KeepExisting(posix_locale.to_string())
    }
}

fn configure(c: &mut Ctx, d: &Devices) -> Result<(), String> {
    c.stage(6, "Writing the system configuration");
    // machine id (systemd + D-Bus link), as the shipped installer
    let t = c.target.to_string_lossy().to_string();
    if !c.dry() {
        let _ = std::fs::remove_file(c.t("/etc/machine-id"));
    }
    c.run("systemd-machine-id-setup", &[&format!("--root={t}")])?;
    if !c.dry() {
        let link = c.t("/var/lib/dbus/machine-id");
        let _ = std::fs::create_dir_all(link.parent().unwrap_or(Path::new("/")));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink("/etc/machine-id", &link).map_err(|e| format!("dbus machine-id: {e}"))?;
    }
    c.emit("File systems, language, time zone, keyboard, sign-in", 0.2, None, None);
    let root_uuid = c.blkid("UUID", &d.root)?;
    let boot_uuid = match &d.boot {
        Some(b) => Some(c.blkid("UUID", b)?),
        None => None,
    };
    let efi_uuid = match &d.efi {
        Some(e) => Some(c.blkid("UUID", e)?),
        None => None,
    };
    let home = match &d.home {
        Some(h) => {
            let fstype = if d.format_home { c.plan.root_fs.as_str().to_string() } else { c.blkid("TYPE", h)? };
            Some((c.blkid("UUID", h)?, fstype))
        }
        None => None,
    };
    let luks_uuid = match &d.luks_part {
        Some(lp) => Some(c.blkid("UUID", lp)?),
        None => None,
    };
    let no_other = no_other_os_possible(c.plan, c.probe);
    let os_prober_entries = if !c.dry() && !c.uses_steps() && !no_other {
        crate::probe::parse_os_prober(&c.run("os-prober", &[]).unwrap_or_default())
    } else {
        Vec::new()
    };
    if !c.dry()
        && !c.uses_steps()
        && os_prober_entries.is_empty()
        && !probe_has_other_os(c)
        && find_local_rtc_boot_manager(&c.t("/boot/efi")).is_none()
    {
        c.os_prober_confirmed_empty = true;
    }
    let dual_boot = !os_prober_entries.is_empty() || probe_has_other_os(c);
    let fstab = FstabSpec { root_uuid, root_fstype: root_fstype(c, d)?, btrfs_subvols: uses_subvols(c, d), boot_uuid, efi_uuid, home };
    let greeter = if c.dry() { pi::GREETER.to_string() } else { pi::pick_greeter(&c.target) };
    let inp = ConfigInputs { plan: c.plan, fstab, greeter, luks_uuid, dual_boot };
    if c.dry() {
        for f in [
            "/etc/fstab", "/etc/hostname", "/etc/hosts", "/etc/locale.conf", "/etc/default/locale", "/etc/locale.gen", "/etc/timezone", "/etc/localtime",
            "/etc/default/keyboard", "/etc/X11/xorg.conf.d/00-keyboard.conf", "/etc/lightdm/lightdm.conf", "/etc/sudoers.d/10-installer",
            "/etc/default/grub", "/etc/skel/.config/nfua/locale.json",
        ] {
            c.report.files.push(f.into());
        }
        c.report.files.push(format!("/var/lib/AccountsService/users/{}", c.plan.account.username));
        if let Some(lu) = &inp.luks_uuid {
            c.report.files.push("/etc/crypttab".into());
            c.report.files.push("/etc/initramfs-tools/initramfs.conf".into());
            if inp.fstab.boot_uuid.is_none() {
                c.report.files.push("/etc/default/grub.d/60-nfua-luks.cfg".into());
            }
            c.report.log.push(format!("crypttab:\n{}", pi::crypttab(pi::CRYPT_MAPPER_NAME, lu)));
            c.report.log.push("initramfs.conf: KEYMAP=y".into());
        }
        if inp.dual_boot {
            c.report.log.push("grub: dual-boot menu enabled (GRUB_TIMEOUT_STYLE=menu, GRUB_TIMEOUT=5)".into());
        }
        c.report.log.push(format!("fstab:\n{}", pi::fstab(&inp.fstab)));
    } else {
        let files = pi::write_config_tree(&c.target, &inp)?;
        c.report.files.extend(files);
    }
    c.emit("Generating locales", 0.5, None, None);
    let posix_locale = pi::target_posix_locale(c.plan);
    let archive_ready = !c.dry()
        && std::fs::metadata(c.t("/usr/lib/locale/locale-archive"))
            .is_ok_and(|m| m.is_file() && m.len() > 0);
    match decide_locale_gen(&posix_locale, archive_ready) {
        LocaleGenAction::SkipPrebuilt => {
            c.report
                .log
                .push(format!("locale-gen: skipped ({posix_locale} already pre-compiled in locale-archive)"));
        }
        LocaleGenAction::KeepExisting(loc) => {
            c.chroot(&["locale-gen", "--keep-existing", &loc], None)?;
        }
        LocaleGenAction::FullRegen => {
            c.chroot(&["locale-gen"], None)?;
        }
    }
    // network connections made in the live session (Wi-Fi joined while installing)
    copy_network_connections(c);
    // hardware clock: write --utc only when no local-RTC OS is present; when a local-RTC OS is
    // present and offline, leave the hardware clock untouched so dual-boot time is never shifted.
    c.emit("Setting the hardware clock", 0.8, None, None);
    clock(c, &os_prober_entries)?;
    if c.dry() && !c.uses_steps() {
        c.report.files.push("/var/lib/nfua-install/clock.record".into());
    }
    Ok(())
}

fn copy_network_connections(c: &mut Ctx) {
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
    const MAX_CONN_BYTES: u64 = 1024 * 1024;
    let src = Path::new("/etc/NetworkManager/system-connections");
    if c.dry() {
        return;
    }
    if std::fs::symlink_metadata(src).map_or(true, |m| m.file_type().is_symlink() || !m.is_dir()) {
        return;
    }
    let dst_dir = c.t("/etc/NetworkManager/system-connections");
    match std::fs::symlink_metadata(&dst_dir) {
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => return,
        Ok(_) => {
            let _ = std::fs::set_permissions(&dst_dir, std::fs::Permissions::from_mode(0o700));
        }
        Err(_) => {
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dst_dir);
            let _ = std::fs::set_permissions(&dst_dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    let Ok(rd) = std::fs::read_dir(src) else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(name_str) = name.to_str() else { continue };
        if name_str.is_empty() || name_str.starts_with('.') || name_str.contains('/') || name_str.contains('\0') {
            continue;
        }
        let Ok(f) = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(e.path())
        else {
            continue;
        };
        let Ok(meta) = f.metadata() else { continue };
        if !meta.is_file() || meta.len() > MAX_CONN_BYTES {
            continue;
        }
        let mut data = Vec::new();
        if f.take(MAX_CONN_BYTES + 1).read_to_end(&mut data).is_ok() && data.len() as u64 <= MAX_CONN_BYTES {
            let _ = c.write_file(&format!("/etc/NetworkManager/system-connections/{name_str}"), &data, 0o600);
        }
    }
}

fn find_local_rtc_boot_manager(esp_dir: &Path) -> Option<String> {
    let efi = ci_child(esp_dir, "EFI")?;
    let rd = std::fs::read_dir(&efi).ok()?;
    for vendor in rd.flatten() {
        if !vendor.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if let Some(boot) = ci_child(&vendor.path(), "Boot") {
            if let Some(bm) = ci_child(&boot, "bootmgfw.efi") {
                if let Ok(rel) = bm.strip_prefix(esp_dir) {
                    return Some(format!("/{}", rel.to_string_lossy()));
                }
            }
        }
    }
    None
}

fn clock(c: &mut Ctx, entries: &[crate::probe::OsProberEntry]) -> Result<(), String> {
    if c.uses_steps() {
        let extra: &[(&str, &str)] = if no_other_os_possible(c.plan, c.probe) {
            &[("NFUA_OTHER_OS_POSSIBLE", "0")]
        } else {
            &[]
        };
        return c.install_step_env("clock", 0.9, extra);
    }
    let mut found = pi::local_rtc_systems(entries);
    if found.is_empty() && !c.dry() {
        let efi_dir = c.t("/boot/efi");
        if let Some(bm) = find_local_rtc_boot_manager(&efi_dir) {
            found.push(format!("its boot manager on this EFI partition ({bm})"));
        }
    }
    if found.is_empty() {
        if let Err(e) = c.run("hwclock", &["--systohc", "--utc"]) {
            c.note(&format!("warning: the hardware clock could not be written: {e}"));
        }
        c.report.log.push("clock: no other system keeps the hardware clock in local time: UTC".into());
        return c.write_file("/var/lib/nfua-install/clock.record", b"rtc utc\n", 0o644);
    }
    let adj = pi::adjtime_local(c.read_target("/etc/adjtime").as_deref());
    c.write_file("/etc/adjtime", adj.as_bytes(), 0o644)?;
    c.note(&format!("clock: {} keeps the hardware clock in local time: NFUA OS reads it as local time too", found.join(", ")));
    let mut rec = format!("rtc local\nfound {}\n", found.join(", "));
    let synced = c.run("timedatectl", &["show", "-p", "NTPSynchronized", "--value"]).unwrap_or_default();
    if synced.trim() == "yes" && c.run("hwclock", &["--systohc", "--localtime", "--noadjfile"]).is_ok() {
        rec += "hwclock local\n";
    } else {
        rec += "hwclock kept\n";
    }
    c.write_file("/var/lib/nfua-install/clock.record", rec.as_bytes(), 0o644)
}

/// Copy only missing regular files and directories from `skel_dir` into an existing preserved
/// `home_abs` without ever overwriting existing user files or traversing symlinks.
pub(crate) fn copy_missing_skel_files(skel_dir: &Path, home_abs: &Path, uid: u32, gid: u32) -> Result<Vec<String>, String> {
    fn walk(skel_root: &Path, cur_skel: &Path, home_abs: &Path, uid: u32, gid: u32, copied: &mut Vec<String>) -> Result<(), String> {
        let Ok(rd) = std::fs::read_dir(cur_skel) else { return Ok(()) };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            let Ok(md) = std::fs::symlink_metadata(&p) else { continue };
            let Ok(rel) = p.strip_prefix(skel_root) else { continue };
            let Some(rel_str) = rel.to_str() else { continue };
            let dst = home_abs.join(rel);
            if md.file_type().is_symlink() {
                continue;
            }
            if md.file_type().is_dir() {
                // Only recurse into existing real directories (skip if user replaced it with a symlink or file).
                match std::fs::symlink_metadata(&dst) {
                    Ok(dmd) if dmd.file_type().is_dir() => {}
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => continue,
                }
                walk(skel_root, &p, home_abs, uid, gid, copied)?;
            } else if md.file_type().is_file() {
                // Never overwrite any existing user file, symlink, or directory on preserved /home.
                if std::fs::symlink_metadata(&dst).is_ok() {
                    continue;
                }
                let Ok(data) = std::fs::read(&p) else { continue };
                if write_user_home_file_safe(home_abs, rel_str, &data, uid, gid, false).is_ok() {
                    copied.push(rel_str.to_string());
                }
            }
        }
        Ok(())
    }
    let mut copied = Vec::new();
    if skel_dir.is_dir() {
        walk(skel_dir, skel_dir, home_abs, uid, gid, &mut copied)?;
    }
    Ok(copied)
}

fn create_user(c: &mut Ctx, g: &mut MountGuard, d: &Devices) -> Result<(), String> {
    c.stage(7, "Creating your account");
    let a = c.plan.account.clone();
    // Remove live user BEFORE mounting any preserved `/home` partition so `userdel --remove`
    // can never touch or delete anything on the preserved `/home`.
    let passwd = c.read_target("/etc/passwd").unwrap_or_default();
    if passwd.lines().any(|l| l.starts_with(&format!("{}:", pi::LIVE_USER))) {
        c.chroot(&["userdel", "--remove", pi::LIVE_USER], None)?;
    }
    let keep_home = d.home.is_some() && !d.format_home;
    if let (Some(h), false) = (&d.home, d.format_home) {
        c.emit(&format!("Mounting preserved /home partition {h}"), 0.15, None, None);
        let dst = c.t("/home");
        g.mount(c.ex, &["-o", "noatime"], h, &dst)?;
    }
    let groups_file = c.read_target("/etc/group").unwrap_or_default();
    let have = |grp: &str| groups_file.lines().any(|l| l.starts_with(&format!("{grp}:")));
    let mut groups: Vec<&str> = pi::USER_GROUPS.to_vec();
    let mut optional: Vec<&str> = pi::USER_GROUPS_OPTIONAL.to_vec();
    if a.autologin {
        optional.push(pi::AUTOLOGIN_GROUP);
    }
    for grp in optional {
        if c.dry() || !have(grp) {
            c.chroot(&["groupadd", "--force", "--system", grp], None)?;
        }
        groups.push(grp);
    }
    let gl = groups.join(",");
    let home = format!("/home/{}", a.username);
    if !c.dry() {
        if let Ok(md) = std::fs::symlink_metadata(c.t(&home)) {
            if md.file_type().is_symlink() || !md.is_dir() {
                return Err(format!("Refusing unsafe user home path {home}: symlink or non-directory on target"));
            }
        }
    }
    let home_exists = !c.dry() && c.t(&home).is_dir();
    let group_exists = !c.dry() && (have(&a.username) || (a.autologin && a.username == pi::AUTOLOGIN_GROUP));
    c.emit(&format!("Adding {}", a.username), 0.3, None, None);
    let mut ua_args: Vec<&str> = vec!["useradd"];
    if home_exists {
        ua_args.extend(["--no-create-home", "--home-dir", &home]);
    } else {
        ua_args.push("--create-home");
    }
    if group_exists {
        c.note(&format!(
            "note: group '{}' already exists on target; creating user with --no-user-group",
            a.username
        ));
        ua_args.push("--no-user-group");
    } else {
        ua_args.push("--user-group");
    }
    ua_args.extend(["--shell", pi::USER_SHELL, "--comment", &a.full_name, "--groups", &gl, &a.username]);
    c.chroot(&ua_args, None)?;
    if !home_exists {
        c.chroot(&["chmod", "0700", &home], None)?;
    }
    c.chroot(&["chpasswd"], Some(&format!("{}:{}\n", a.username, a.password)))?;
    if home_exists {
        // Check ownership of kept /home/<user> before recursing; skip chown -R if uid:gid already
        // matches, and warn instead of aborting if an immutable file resists chown.
        let passwd_after = c.read_target("/etc/passwd").unwrap_or_default();
        let ids = pi::passwd_ids(&passwd_after, &a.username);
        let needs_chown = match (ids, std::fs::symlink_metadata(c.t(&home))) {
            (Some((uid, gid)), Ok(md)) => {
                use std::os::unix::fs::MetadataExt as _;
                md.uid() != uid || md.gid() != gid
            }
            _ => true,
        };
        if needs_chown {
            let owner_spec = match ids {
                Some((uid, gid)) => format!("{uid}:{gid}"),
                None => format!("{0}:{0}", a.username),
            };
            // a kept home partition: the files become the new account's without following symlinks
            if let Err(e) = c.chroot(&["chown", "-R", "--no-dereference", &owner_spec, &home], None) {
                c.note(&format!(
                    "warning: chown -R on kept {home} reported errors (e.g. immutable files): {e}; continuing"
                ));
            }
        } else {
            c.report.log.push(format!("kept {home} already owned by {}: skipping chown -R", a.username));
        }
        if let Some((uid, gid)) = ids {
            if let Ok(copied) = copy_missing_skel_files(&c.t("/etc/skel"), &c.t(&home), uid, gid) {
                if !copied.is_empty() {
                    c.report.log.push(format!("copied missing skeleton files into kept {home}: {}", copied.join(", ")));
                }
            }
        }
    }
    c.emit("Keyboard, display and look for the new account", 0.8, None, None);
    write_user_home_files(c, &home, home_exists, keep_home)?;
    c.emit("Account ready", 1.0, None, None);
    Ok(())
}

/// Write `rel` inside `home_abs` using component-by-component `O_NOFOLLOW | O_DIRECTORY` traversal,
/// checking every existing parent/target belongs to `uid` and atomically replacing only regular files.
/// Pass `sync_each = false` for fresh-install batch writes (flushed once before unmount) and `true`
/// for runtime updates.
pub(crate) fn write_user_home_file_safe(
    home_abs: &Path,
    rel: &str,
    data: &[u8],
    uid: u32,
    gid: u32,
    sync_each: bool,
) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;

    let parts: Vec<&std::ffi::OsStr> = Path::new(rel)
        .components()
        .map(|comp| match comp {
            std::path::Component::Normal(p) => Ok(p),
            _ => Err(format!("Invalid relative user home path {rel:?}")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (leaf, parents) = parts
        .split_last()
        .ok_or_else(|| format!("Empty user home path {rel:?}"))?;

    let c_home = CString::new(home_abs.as_os_str().as_bytes())
        .map_err(|_| format!("Invalid user home path {}", home_abs.display()))?;
    let home_raw = unsafe {
        libc::open(
            c_home.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if home_raw < 0 {
        return Err(format!("open user home {}: {}", home_abs.display(), std::io::Error::last_os_error()));
    }
    // SAFETY: `home_raw` was just returned by `libc::open`.
    let mut cur = unsafe { OwnedFd::from_raw_fd(home_raw) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(cur.as_raw_fd(), &mut st) } != 0 {
        return Err(format!("stat user home {}: {}", home_abs.display(), std::io::Error::last_os_error()));
    }
    if st.st_uid != uid {
        return Err(format!(
            "Refusing user home {} owned by uid {} (expected {uid})",
            home_abs.display(),
            st.st_uid
        ));
    }

    for part in parents {
        let c_part = CString::new(part.as_bytes()).map_err(|_| format!("Invalid path component in {rel:?}"))?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let sub_raw = unsafe { libc::openat(cur.as_raw_fd(), c_part.as_ptr(), flags) };
        cur = if sub_raw >= 0 {
            // SAFETY: valid fd returned by `openat`.
            let sub = unsafe { OwnedFd::from_raw_fd(sub_raw) };
            let mut sub_st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(sub.as_raw_fd(), &mut sub_st) } != 0 {
                return Err(format!("stat {}: {}", rel, std::io::Error::last_os_error()));
            }
            if sub_st.st_uid != uid {
                return Err(format!(
                    "Refusing directory in kept user home ({rel}) owned by uid {} (expected {uid})",
                    sub_st.st_uid
                ));
            }
            sub
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("Refusing unsafe directory in user home ({rel}): {err}"));
            }
            if unsafe { libc::mkdirat(cur.as_raw_fd(), c_part.as_ptr(), 0o755) } != 0 {
                return Err(format!("mkdir {rel}: {}", std::io::Error::last_os_error()));
            }
            let new_raw = unsafe { libc::openat(cur.as_raw_fd(), c_part.as_ptr(), flags) };
            if new_raw < 0 {
                return Err(format!("open created dir {rel}: {}", std::io::Error::last_os_error()));
            }
            // SAFETY: valid fd returned by `openat`.
            let sub = unsafe { OwnedFd::from_raw_fd(new_raw) };
            if unsafe { libc::fchown(sub.as_raw_fd(), uid, gid) } != 0 {
                return Err(format!("fchown {rel}: {}", std::io::Error::last_os_error()));
            }
            sub
        };
    }

    let c_leaf = CString::new(leaf.as_bytes()).map_err(|_| format!("Invalid leaf name in {rel:?}"))?;
    let mut leaf_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(cur.as_raw_fd(), c_leaf.as_ptr(), &mut leaf_st, libc::AT_SYMLINK_NOFOLLOW) } == 0 {
        if (leaf_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(format!("Refusing symlink or non-regular target in user home ({rel})"));
        }
        if leaf_st.st_uid != uid {
            return Err(format!(
                "Refusing file in kept user home ({rel}) owned by uid {} (expected {uid})",
                leaf_st.st_uid
            ));
        }
    } else {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(format!("fstatat {rel}: {err}"));
        }
    }

    let leaf_str = leaf.to_str().unwrap_or("file");
    let tmp_name = format!(".{leaf_str}.nfua-new.{}.{}", std::process::id(), csprng_u64());
    let c_tmp = CString::new(tmp_name.as_str()).map_err(|_| "Invalid temp filename".to_string())?;
    let tmp_raw = unsafe {
        libc::openat(
            cur.as_raw_fd(),
            c_tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if tmp_raw < 0 {
        return Err(format!("create {rel}: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: valid fd returned by `openat`.
    let mut tmp_file = unsafe { std::fs::File::from_raw_fd(tmp_raw) };
    let write_res = (|| -> Result<(), String> {
        use std::os::fd::AsFd as _;
        tmp_file.write_all(data).map_err(|e| format!("write {rel}: {e}"))?;
        tmp_file
            .set_permissions(std::fs::Permissions::from_mode(0o644))
            .map_err(|e| format!("chmod {rel}: {e}"))?;
        if unsafe { libc::fchown(tmp_file.as_fd().as_raw_fd(), uid, gid) } != 0 {
            return Err(format!("fchown {rel}: {}", std::io::Error::last_os_error()));
        }
        if sync_each {
            tmp_file.sync_all().map_err(|e| format!("sync {rel}: {e}"))?;
        }
        drop(tmp_file);
        if unsafe { libc::renameat(cur.as_raw_fd(), c_tmp.as_ptr(), cur.as_raw_fd(), c_leaf.as_ptr()) } != 0 {
            return Err(format!("rename {rel}: {}", std::io::Error::last_os_error()));
        }
        if sync_each {
            let _ = unsafe { libc::fsync(cur.as_raw_fd()) };
        }
        Ok(())
    })();
    if write_res.is_err() {
        unsafe {
            libc::unlinkat(cur.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
    }
    write_res
}

/// The session keyboard and the wizard's look / display choices, in the new user's home, owned
/// by the new user (every folder made on the way too). When `keep_home && home_exists`, existing
/// user config files are preserved untouched (only missing config files are created), and hitting
/// a user symlink or ownership mismatch warns and skips that optional config instead of aborting.
fn write_user_home_files(c: &mut Ctx, home: &str, home_exists: bool, keep_home: bool) -> Result<(), String> {
    let files = pi::user_home_files(c.plan);
    if c.dry() {
        c.report.files.extend(files.iter().map(|(rel, _)| format!("{home}/{rel}")));
        return Ok(());
    }
    let passwd = c.read_target("/etc/passwd").unwrap_or_default();
    let (uid, gid) = pi::passwd_ids(&passwd, &c.plan.account.username)
        .ok_or_else(|| format!("{} is not in the new system's /etc/passwd", c.plan.account.username))?;
    let home_abs = c.t(home);
    for (rel, data) in files {
        if keep_home && home_exists && std::fs::symlink_metadata(home_abs.join(&rel)).is_ok() {
            c.report.log.push(format!("kept /home: preserving existing {home}/{rel}"));
            continue;
        }
        match write_user_home_file_safe(&home_abs, &rel, data.as_bytes(), uid, gid, false) {
            Ok(()) => c.report.files.push(format!("{home}/{rel}")),
            Err(e) if home_exists => {
                c.note(&format!("warning: skipping optional config {home}/{rel} on kept /home ({e})"));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Options passed to installer `apt-get` purge/pool calls: skip per-package dpkg fsyncs (target is
/// flushed cleanly via `btrfs filesystem sync` / `syncfs` before unmount) and suppress snapshot
/// hooks so `80-nfua-btrfs-snapshot` never snapshots the half-installed live tree.
const FAST_APT_INSTALLER_OPTS: &[&str] = &[
    "-o",
    "Dpkg::Options::=--force-unsafe-io",
    "-o",
    "DPkg::Pre-Invoke::=",
    "-o",
    "DPkg::Pre-Install-Pkgs::=",
    "-o",
    "DPkg::Post-Invoke::=",
];

/// RAII bind-mount guard that temporarily masks `$target/usr/sbin/update-initramfs` with `/bin/true`
/// during fallback package purges so `postrm`/triggers never build throwaway initrds before Stage 11.
struct UpdateInitramfsMaskGuard {
    target_path: PathBuf,
    dry: bool,
    mounted: bool,
}

impl UpdateInitramfsMaskGuard {
    fn mount(c: &mut Ctx) -> Self {
        let target_path = c.t("/usr/sbin/update-initramfs");
        let dry = c.dry();
        let can_mask = dry
            || (std::fs::symlink_metadata(&target_path).is_ok_and(|m| m.file_type().is_file())
                && Path::new("/bin/true").is_file());
        if !can_mask {
            return Self { target_path, dry, mounted: false };
        }
        let target_str = target_path.to_string_lossy().to_string();
        match c.ex.run("mount", &["--bind", "/bin/true", &target_str], None) {
            Ok(_) => Self { target_path, dry, mounted: true },
            Err(e) => {
                c.note(&format!("warning: could not bind-mask update-initramfs during purge ({e}); continuing"));
                Self { target_path, dry, mounted: false }
            }
        }
    }

    fn release(mut self, ex: &mut dyn Exec) {
        if !self.mounted {
            return;
        }
        let target_str = self.target_path.to_string_lossy().to_string();
        if ex.run("umount", &[&target_str], None).is_err() && !self.dry {
            let _ = ex.run("umount", &["-l", &target_str], None);
        }
        self.mounted = false;
    }
}

impl Drop for UpdateInitramfsMaskGuard {
    fn drop(&mut self) {
        if self.mounted && !self.dry {
            let ok = Command::new("umount")
                .arg(&self.target_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                let _ = Command::new("umount")
                    .args(["-l"])
                    .arg(&self.target_path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            self.mounted = false;
        }
    }
}

fn chroot_apt_purge_fast(c: &mut Ctx, pkgs: &[&str]) -> Result<String, String> {
    let guard = UpdateInitramfsMaskGuard::mount(c);
    let mut args = vec!["apt-get", "purge", "-y", "--no-download"];
    args.extend_from_slice(FAST_APT_INSTALLER_OPTS);
    args.extend_from_slice(pkgs);
    let res = c.chroot(&args, None);
    guard.release(c.ex);
    res
}

fn remove_live(c: &mut Ctx) -> Result<(), String> {
    c.stage(8, "Removing the live session's packages");
    if c.uses_steps() {
        if !c.plan.uefi {
            c.install_step("bootpkg", 0.05)?;
        }
        c.install_step("removelive", 0.3)?;
        return c.install_step("gpudriver", 0.8);
    }
    let status = c.read_target("/var/lib/dpkg/status").unwrap_or_default();
    let installed = pi::parse_dpkg_installed(&status);
    let share = Path::new(pi::LIVE_SHARE);
    let list = std::fs::read_to_string(share.join("remove-packages.list")).ok();
    if list.is_none() {
        c.report.log.push("removelive: no remove-packages.list on the live medium: fallback list".into());
    }
    let pkgs = if c.dry() {
        // a dry run cannot read the target's dpkg status: show the list as it would be
        let all: std::collections::HashSet<String> = list.as_deref().map(pi::parse_package_list).unwrap_or_else(|| {
            pi::FALLBACK_LIVE_PACKAGES.iter().map(|s| s.to_string()).collect()
        }).into_iter().chain(pi::ALWAYS_REMOVE.iter().map(|s| s.to_string())).collect();
        pi::live_removal_packages(list.as_deref(), &all)
    } else {
        pi::live_removal_packages(list.as_deref(), &installed)
    };
    if !pkgs.is_empty() {
        let refs: Vec<&str> = pkgs.iter().map(String::as_str).collect();
        chroot_apt_purge_fast(c, &refs)?;
    }
    let files = pi::live_removal_files(std::fs::read_to_string(share.join("remove-files.list")).ok().as_deref());
    for f in files {
        c.report.commands_note(&format!("rm -rf {}{f}", c.target.display()));
        if !c.dry() {
            let p = c.t(&f);
            let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
        }
    }
    c.emit("Choosing the graphics driver", 0.6, None, None);
    gpu_driver(c, share)
}

fn install_language_extras(c: &mut Ctx) -> Result<(), String> {
    if !c.plan.install_lang_extras {
        return Ok(());
    }
    let Some(pack) = crate::system::language_extra_pack(&c.plan.locale_code) else {
        return Ok(());
    };
    let online = if c.dry() { c.probe.online } else { crate::probe::detect_online() };
    if !online {
        c.note(&format!(
            "language extras: offline — skipping {} (installable later in Settings -> Language)",
            pack.title
        ));
        return Ok(());
    }
    c.emit(&format!("Installing {}", pack.title), 0.85, None, None);
    if !c.dry() {
        // Ensure DNS works inside chroot while /run is a fresh tmpfs
        if let Ok(dns) = std::fs::read("/etc/resolv.conf") {
            let stub = c.t("/run/systemd/resolve/stub-resolv.conf");
            if let Some(parent) = stub.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&stub, dns);
        }
    }
    if let Err(e) = c.chroot(&["apt-get", "update"], None) {
        c.note(&format!("warning: language extras apt-get update failed: {e}"));
        return Ok(());
    }
    let mut args = vec!["apt-get", "install", "-y"];
    args.extend_from_slice(pack.apt_packages);
    if let Err(e) = c.chroot(&args, None) {
        c.note(&format!(
            "warning: could not install {} ({e}); installable later in Settings -> Language",
            pack.title
        ));
        return Ok(());
    }
    if let Err(e) = c.chroot(&["apt-get", "clean"], None) {
        c.note(&format!("warning: language extras apt-get clean failed: {e}"));
    }
    if let Some(env_body) = pi::ime_environment_conf_for_plan(c.plan) {
        let name = crate::system::IME_DROPIN_FILENAME;
        c.write_file(&format!("/etc/environment.d/{name}"), env_body.as_bytes(), 0o644)?;
        c.write_file(&format!("/etc/skel/.config/environment.d/{name}"), env_body.as_bytes(), 0o644)?;
        let home_rel = format!("/home/{}", c.plan.account.username);
        let rel = format!(".config/environment.d/{name}");
        if c.dry() {
            c.report.files.push(format!("{home_rel}/{rel}"));
        } else {
            let passwd = c.read_target("/etc/passwd").unwrap_or_default();
            let (uid, gid) = pi::passwd_ids(&passwd, &c.plan.account.username)
                .ok_or_else(|| format!("{} is not in the new system's /etc/passwd", c.plan.account.username))?;
            if let Err(e) = write_user_home_file_safe(&c.t(&home_rel), &rel, env_body.as_bytes(), uid, gid, false) {
                c.note(&format!(
                    "warning: skipping {home_rel}/{rel} ({e}); system-wide /etc/environment.d/{name} is still active"
                ));
            } else {
                c.report.files.push(format!("{home_rel}/{rel}"));
            }
        }
        c.report.log.push(format!("language extras IME env:\n{env_body}"));
    }
    c.report.log.push(format!("language extras installed: {}", pack.apt_packages.join(" ")));
    Ok(())
}

impl RunReport {
    fn commands_note(&mut self, s: &str) {
        self.log.push(s.to_string());
    }
}

fn read_pci_displays() -> Vec<pi::PciDisplay> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/sys/bus/pci/devices") else { return out };
    for e in rd.flatten() {
        let p = e.path();
        let r = |n: &str| std::fs::read_to_string(p.join(n)).unwrap_or_default().trim().to_string();
        let class = r("class");
        if !class.starts_with("0x03") {
            continue;
        }
        out.push(pi::PciDisplay {
            slot: e.file_name().to_string_lossy().into(),
            vendor: r("vendor"),
            class,
            driver: std::fs::read_link(p.join("driver")).ok().and_then(|l| l.file_name().map(|n| n.to_string_lossy().into_owned())),
            modalias: r("modalias"),
        });
    }
    out
}

fn gpu_driver(c: &mut Ctx, share: &Path) -> Result<(), String> {
    // Share the exact same non-empty package list check used by `gpu_warning::is_nvidia_iso`.
    let nv_pkgs = crate::gpu_warning::nvidia_removal_packages(share);
    // Re-read dpkg status AFTER removelive purge so we only pass currently installed packages.
    let status = c.read_target("/var/lib/dpkg/status").unwrap_or_default();
    let installed = pi::parse_dpkg_installed(&status);
    let proc_gpus = std::fs::read_dir("/proc/driver/nvidia/gpus").map(|mut r| r.next().is_some()).unwrap_or(false);
    let cmd = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let decision = pi::gpu_driver_decision(nv_pkgs.is_some(), &read_pci_displays(), proc_gpus, &cmd, &pi::nvidia_modaliases(&status));
    match decision {
        GpuDriverDecision::NoDriverImage => {
            c.report.log.push("graphics driver: this image carries no NVIDIA driver: nothing to remove".into());
            Ok(())
        }
        GpuDriverDecision::Keep { reason } => {
            c.note(&format!("graphics driver: NVIDIA driver kept ({reason})"));
            c.write_file("/var/lib/nfua-install/gpu-driver.record", format!("decision keep\nreason {reason}\n").as_bytes(), 0o644)
        }
        GpuDriverDecision::Remove { reason } => {
            c.note(&format!("graphics driver: removing the NVIDIA driver ({reason})"));
            let pkgs: Vec<String> = nv_pkgs.unwrap_or_default().into_iter().filter(|p| installed.contains(p) || c.dry()).collect();
            let mut rec = format!("decision remove\nreason {reason}\n");
            let mut purged = true;
            if !pkgs.is_empty() {
                let refs: Vec<&str> = pkgs.iter().map(String::as_str).collect();
                if let Err(e) = chroot_apt_purge_fast(c, &refs) {
                    purged = false;
                    c.note(&format!("warning: graphics driver: the purge failed, NVIDIA packages left in place: {e}"));
                    rec += "leftovers kept: the purge failed\n";
                }
            }
            if purged && !c.dry() {
                for rel in nvidia_leftovers(&c.target) {
                    let from = c.t(&rel);
                    let to = c.t(&format!("/var/backups/nfua-install/nvidia-leftovers{rel}"));
                    let _ = std::fs::create_dir_all(to.parent().unwrap_or(Path::new("/")));
                    if std::fs::rename(&from, &to).is_ok() {
                        rec += &format!("moved {rel}\n");
                    }
                }
            }
            c.write_file("/var/lib/nfua-install/gpu-driver.record", rec.as_bytes(), 0o644)
        }
    }
}

/// NVIDIA files no installed package owns (relative to `root`, with a leading `/`).
fn nvidia_leftovers(root: &Path) -> Vec<String> {
    let mut owned = std::collections::HashSet::new();
    if let Ok(rd) = std::fs::read_dir(root.join("var/lib/dpkg/info")) {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|x| x == "list") {
                for l in std::fs::read_to_string(e.path()).unwrap_or_default().lines() {
                    owned.insert(l.to_string());
                }
            }
        }
    }
    let usr_merge = |rel: &str| -> String {
        for pre in ["/usr/lib/", "/usr/bin/", "/usr/sbin/"] {
            if let Some(rest) = rel.strip_prefix(pre) {
                return format!("/{}/{rest}", &pre[5..pre.len() - 1]);
            }
        }
        rel.to_string()
    };
    let mut out = Vec::new();
    let mut consider = |rel: String| {
        if !owned.contains(&rel) && !owned.contains(&usr_merge(&rel)) {
            out.push(rel);
        }
    };
    for dir in pi::NVIDIA_LEFTOVER_DIRS {
        if let Ok(rd) = std::fs::read_dir(root.join(dir)) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n.contains("nvidia") {
                    consider(format!("/{dir}/{n}"));
                }
            }
        }
    }
    for dir in ["usr/lib/systemd/system", "usr/bin"] {
        if let Ok(rd) = std::fs::read_dir(root.join(dir)) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with("nvidia") || (dir == "usr/bin" && n == "prime-select") {
                    consider(format!("/{dir}/{n}"));
                }
            }
        }
    }
    // Recursively scan /etc/systemd/system (including *.wants / *.requires drop-in symlinks)
    // without following symlinks.
    fn walk_systemd_dir(dir: &Path, rel_prefix: &str, consider: &mut dyn FnMut(String)) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            let rel = format!("{rel_prefix}/{n}");
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                walk_systemd_dir(&e.path(), &rel, consider);
            } else if n.starts_with("nvidia") {
                consider(rel);
            }
        }
    }
    walk_systemd_dir(&root.join("etc/systemd/system"), "/etc/systemd/system", &mut consider);
    if std::fs::symlink_metadata(root.join("etc/prime-discrete")).is_ok() {
        consider("/etc/prime-discrete".into());
    }
    out.sort();
    out
}

fn hardware_defaults(c: &mut Ctx) -> Result<(), String> {
    c.stage(9, "Applying the hardware defaults");
    if c.uses_steps() {
        return c.install_step("defaults", 0.1);
    }
    let bin = "/usr/bin/nfua-hwsetup";
    let ram = (c.probe.ram_gb * 1024.0 * 1024.0 * 1024.0) as u64;
    let t = c.target.to_string_lossy().to_string();
    let ram_s = ram.to_string();
    let mut args = vec!["--distro", "--target", t.as_str()];
    if ram > 0 {
        args.extend(["--ram-bytes", ram_s.as_str()]);
    }
    let posix_locale = pi::target_posix_locale(c.plan);
    args.extend(["--locale", posix_locale.as_str(), "--timezone", c.plan.region.timezone.as_str()]);
    if c.dry() || Path::new(bin).exists() {
        let args_owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let refs: Vec<&str> = args_owned.iter().map(String::as_str).collect();
        match c.ex.run(bin, &refs, None) {
            Ok(_) => c.report.log.push(format!("hardware defaults written ({})", cmdline(bin, &refs))),
            Err(e) => c.note(&format!("warning: hardware defaults NOT written (the base defaults stay): {e}")),
        }
    } else {
        c.note("warning: hardware defaults NOT written: nfua-hwsetup is missing (the base defaults stay)");
    }
    if !c.dry() {
        let _ = std::fs::remove_file(c.t(pi::INITRAMFS_MODULES_DROPIN));
    }
    c.report.log.push("initramfs: lean start-up image (MODULES=dep) is set up with the boot loader (nfua-bootctl)".into());
    // Bare-metal install: purge VM guest agents (mirrors install-step defaults).
    const VM_GUEST_PKGS: &[&str] = &[
        "open-vm-tools-desktop",
        "open-vm-tools",
        "spice-vdagent",
        "qemu-guest-agent",
    ];
    let virt = std::env::var("NFUA_INSTALL_VIRT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            c.ex.run("systemd-detect-virt", &["--vm"], None)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "none".to_string())
        });
    if virt == "none" {
        let vm_pkgs: Vec<&str> = if c.dry() {
            VM_GUEST_PKGS.to_vec()
        } else {
            let status = c.read_target("/var/lib/dpkg/status").unwrap_or_default();
            let installed = pi::parse_dpkg_installed(&status);
            VM_GUEST_PKGS.iter().copied().filter(|p| installed.contains(*p)).collect()
        };
        if !vm_pkgs.is_empty() {
            match chroot_apt_purge_fast(c, &vm_pkgs) {
                Ok(_) => c.report.log.push(format!("guest agents: purged on bare metal ({})", vm_pkgs.join(" "))),
                Err(e) => c.note(&format!("warning: guest agents: bare-metal purge failed (left installed): {e}")),
            }
        }
    } else {
        c.report.log.push(format!("guest agents: kept (virtual machine: {virt})"));
    }
    Ok(())
}

/// The ISO's `pool/` (BIOS GRUB packages), next to the squashfs folder.
fn iso_pool(squashfs: &Path) -> PathBuf {
    squashfs.parent().and_then(Path::parent).unwrap_or(Path::new("/cdrom")).join("pool")
}

/// The boot manager on the live system (also installed into the target).
pub const BOOTCTL: &str = "/usr/libexec/nfua/nfua-bootctl";

/// `nfua-bootctl install` arguments for the target.
fn bootctl_install_args(c: &mut Ctx, d: &Devices, mode: BootMode) -> Result<Vec<String>, String> {
    let t = c.target.to_string_lossy().to_string();
    let root_uuid = c.blkid("UUID", &d.root)?;
    let fstype = root_fstype(c, d)?;
    let mut a: Vec<String> = ["--root", &t, "install", "--mode", mode.as_str(), "--esp", "/boot/efi"].iter().map(|s| s.to_string()).collect();
    a.extend(["--firmware".into(), if c.plan.uefi { "uefi" } else { "bios" }.into()]);
    a.extend(["--root-uuid".into(), root_uuid, "--root-fs".into(), fstype.clone()]);
    if fstype == "btrfs" && !uses_subvols(c, d) {
        a.push("--no-subvol".into());
    }
    if let (true, Some(e)) = (c.plan.uefi, d.efi.clone()) {
        let id = c.blkid("UUID", &e)?;
        a.extend(["--esp-uuid".into(), id]);
    }
    if c.plan.encrypt_luks2 {
        a.push("--luks".into());
    }
    if probe_has_other_os(c) {
        a.push("--dual-boot".into());
    }
    Ok(a)
}

/// Write the boot configuration into the target (lean start-up image, kernel command line, boot
/// mode). Returns the mode that was set up, or `None` when the old broad setup stays (no
/// `nfua-bootctl` on this live system). A systemd-boot setup that fails falls back to GRUB-lean.
fn boot_setup(c: &mut Ctx, d: &Devices) -> Result<Option<BootMode>, String> {
    if c.uses_steps() {
        return Ok(None);
    }
    if !(c.dry() || Path::new(BOOTCTL).exists()) {
        c.note("warning: nfua-bootctl is missing: the broad start-up image and the normal GRUB menu stay");
        return Ok(None);
    }
    let mode = crate::plan::boot_mode(c.plan, c.probe);
    c.emit("Setting up a fast start (lean start-up image)", 0.08, None, None);
    let args = match bootctl_install_args(c, d, mode) {
        Ok(a) => a,
        Err(e) => {
            c.note(&format!("warning: boot setup skipped ({e}); the broad start-up image stays"));
            return Ok(None);
        }
    };
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    match c.ex.run(BOOTCTL, &refs, None) {
        Ok(_) => {
            c.report.log.push(format!("boot: {} ({})", mode.as_str(), cmdline(BOOTCTL, &refs)));
            Ok(Some(mode))
        }
        Err(e) if mode == BootMode::SdBoot => {
            c.note(&format!("warning: systemd-boot setup failed ({e}); using the GRUB menu instead"));
            let args = bootctl_install_args(c, d, BootMode::GrubLean)?;
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            match c.ex.run(BOOTCTL, &refs, None) {
                Ok(_) => Ok(Some(BootMode::GrubLean)),
                Err(e) => {
                    c.note(&format!("warning: boot setup failed ({e}); the broad start-up image stays"));
                    Ok(None)
                }
            }
        }
        Err(e) => {
            c.note(&format!("warning: boot setup failed ({e}); the broad start-up image stays"));
            Ok(None)
        }
    }
}

/// The lean setup could not be completed: the broad start-up image (`MODULES=most`) with the
/// GRUB menu (`nfua-bootctl install --initrd full`). If even that fails, the lean config is
/// removed so `update-initramfs` builds the broad image of `initramfs.conf`.
fn broad_boot_fallback(c: &mut Ctx, d: &Devices) -> Option<BootMode> {
    let mode = if c.plan.uefi { BootMode::GrubLean } else { BootMode::Bios };
    let res = bootctl_install_args(c, d, mode).and_then(|mut args| {
        args.extend(["--initrd".to_string(), "full".to_string()]);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        c.ex.run(BOOTCTL, &refs, None)
    });
    match res {
        Ok(_) => {
            c.report.log.push(format!("boot: {} with the broad start-up image", mode.as_str()));
            Some(mode)
        }
        Err(e) => {
            c.note(&format!("warning: broad boot setup failed ({e}); removing the lean start-up image config"));
            if !c.dry() {
                let _ = std::fs::remove_file(c.t(LEAN_CONF));
            }
            None
        }
    }
}

/// Lean start-up image config `nfua-bootctl install` writes into the target.
const LEAN_CONF: &str = "/etc/initramfs-tools/conf.d/90-nfua-lean.conf";

/// GRUB modes: the full-driver start-up image for the "all drivers" menu entry (built before
/// update-grub, which adds the entry). A failure only loses that entry.
fn grub_all_drivers_image(c: &mut Ctx) {
    c.emit("Building the all-drivers start-up image", 0.2, None, None);
    if let Err(e) = c.chroot(&[BOOTCTL, "kernel-added", "--all"], None) {
        c.note(&format!("warning: the all-drivers start-up image was not built ({e})"));
    }
}

/// Before reporting success: unless systemd-boot mode was set up completely, the EFI partition
/// must hand over to GRUB (grub-install's own config, not the systemd-boot router).
fn verify_grub_handoff(c: &mut Ctx, mode: Option<BootMode>) -> Result<(), String> {
    if !c.plan.uefi || c.dry() || mode == Some(BootMode::SdBoot) {
        return Ok(());
    }
    let cfg = c.t("/boot/efi/EFI/ubuntu/grub.cfg");
    match std::fs::read_to_string(&cfg) {
        Ok(t) if t.starts_with("# NFUA OS boot router") => {
            Err("boot loader: the EFI partition still routes to systemd-boot after the switch to the GRUB menu".into())
        }
        _ => Ok(()),
    }
}

/// Units that mark a counted start-up as good and rebuild the lean image after a fallback
/// start. Without them every new image runs out of tries and the computer falls back for good.
const BOOT_HEALTH_UNITS: [&str; 2] = ["nfua-boot-bless.service", "nfua-boot-heal.service"];

fn enable_boot_health_units(c: &mut Ctx) {
    let mut args = vec!["systemctl", "enable"];
    args.extend(BOOT_HEALTH_UNITS);
    if let Err(e) = c.chroot(&args, None) {
        c.note(&format!("warning: could not enable the start-up health units ({e}); run: sudo systemctl enable {}", BOOT_HEALTH_UNITS.join(" ")));
    }
}

const MKINITRAMFS_TMPDIR: &str = "/run/nfua-mkinitramfs";
const SKIP_OS_PROBER_DROPIN: &str = "/etc/default/grub.d/zz-nfua-install-skip-os-prober.cfg";

struct TempDirCleanupGuard(PathBuf);

impl Drop for TempDirCleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TempFileCleanupGuard(PathBuf);

impl Drop for TempFileCleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Enumerate installed kernel versions from `<target>/boot/vmlinuz-*` (sorted deterministically).
fn enumerate_boot_kernels(target: &Path) -> Vec<String> {
    let mut versions = Vec::new();
    let Ok(rd) = std::fs::read_dir(target.join("boot")) else {
        return versions;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(ver) = name.strip_prefix("vmlinuz-") {
            if !ver.is_empty()
                && !ver.ends_with(".old")
                && !ver.ends_with(".bak")
                && !ver.ends_with(".new")
                && !ver.contains('/')
            {
                versions.push(ver.to_string());
            }
        }
    }
    versions.sort();
    versions.dedup();
    versions
}

/// Parallelize multi-kernel `mkinitramfs` (and concurrent `grub-install`) only when host RAM is
/// at least 2.5 GiB so low-memory machines stay safe on a sequential fallback.
fn should_parallelize_mkinitramfs(kernel_count: usize, ram_gb: f64) -> bool {
    kernel_count > 1 && ram_gb >= 2.5
}

/// Build UEFI `grub-install` arguments: omits BIOS-only `--recheck` and passes `--no-nvram`
/// upfront when `install-step finish` or `efi_finish` creates `"NFUA OS"` right after.
fn uefi_grub_install_args(use_secure_boot: bool, preemptive_no_nvram: bool) -> Vec<String> {
    let mut args = vec![
        "grub-install".into(),
        "--target=x86_64-efi".into(),
        "--efi-directory=/boot/efi".into(),
        format!("--bootloader-id={}", pi::EFI_BOOTLOADER_ID),
        "--force".into(),
    ];
    if use_secure_boot {
        args.push("--uefi-secure-boot".into());
    }
    if preemptive_no_nvram {
        args.push("--no-nvram".into());
    }
    args
}

fn prepare_mkinitramfs_tmpdir(target: &Path) -> Result<TempDirCleanupGuard, String> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = target.join(MKINITRAMFS_TMPDIR.trim_start_matches('/'));
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    Ok(TempDirCleanupGuard(dir))
}

fn cleanup_initrd_new_files(target: &Path, kernels: &[String]) {
    for ver in kernels {
        let _ = std::fs::remove_file(target.join(format!("boot/initrd.img-{ver}.new")));
    }
}

/// Atomically rename `initrd.img-<ver>.new` -> `initrd.img-<ver>` (`0600`) and invoke
/// `/etc/initramfs/post-update.d/` hooks when `/etc/nfua/boot.toml` exists.
fn finalize_parallel_initrds(c: &mut Ctx, kernels: &[String]) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    for ver in kernels {
        let tmp = c.t(&format!("/boot/initrd.img-{ver}.new"));
        let dst = c.t(&format!("/boot/initrd.img-{ver}"));
        if tmp.is_file() {
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("chmod 0600 {}: {e}", tmp.display()))?;
            std::fs::rename(&tmp, &dst)
                .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), dst.display()))?;
        }
    }
    if c.t("/etc/nfua/boot.toml").is_file() && c.t("/etc/initramfs/post-update.d").is_dir() {
        for ver in kernels {
            let initrd = format!("/boot/initrd.img-{ver}");
            c.chroot(
                &[
                    "run-parts",
                    "--arg",
                    ver.as_str(),
                    "--arg",
                    initrd.as_str(),
                    "/etc/initramfs/post-update.d",
                ],
                None,
            )?;
        }
    }
    Ok(())
}

/// Build all kernel initrds using `mkinitramfs` in tmpfs (`/run/nfua-mkinitramfs`) in parallel
/// when RAM >= 2.5 GiB, falling back to `update-initramfs -u -k all` when dry-running or when no
/// `/boot/vmlinuz-*` files exist.
fn build_initramfs_only(c: &mut Ctx, kernels: &[String]) -> Result<(), String> {
    if c.dry() || kernels.is_empty() {
        return c.chroot(&["update-initramfs", "-u", "-k", "all"], None).map(|_| ());
    }
    let _tmp_guard = prepare_mkinitramfs_tmpdir(&c.target)?;
    let cmds: Vec<(String, Vec<String>)> = kernels
        .iter()
        .map(|ver| {
            let out = format!("/boot/initrd.img-{ver}.new");
            c.chroot_cmd(&[
                "TMPDIR=/run/nfua-mkinitramfs",
                "mkinitramfs",
                "-o",
                out.as_str(),
                ver.as_str(),
            ])
        })
        .collect();
    let parallel = should_parallelize_mkinitramfs(kernels.len(), c.probe.ram_gb);
    let results = c.ex.run_batch(&cmds, parallel);
    if let Some(Err(e)) = results.into_iter().find(Result::is_err) {
        cleanup_initrd_new_files(&c.target, kernels);
        return Err(e);
    }
    finalize_parallel_initrds(c, kernels)
}

/// Run `update-grub` inside chroot, skipping `os-prober` ONLY for this Stage 11 invocation when
/// no other OS exists (leaving `/etc/default/grub` at `GRUB_DISABLE_OS_PROBER=false`).
fn run_update_grub(c: &mut Ctx, skip_os_prober: bool) -> Result<String, String> {
    if !skip_os_prober {
        return c.chroot(&["update-grub"], None);
    }
    // `grub-mkconfig` resets `GRUB_DISABLE_OS_PROBER="auto"` and sources `/etc/default/grub`
    // (`false`) before sourcing `/etc/default/grub.d/*.cfg`, so pair the env var with a transient
    // drop-in removed immediately on drop.
    let _dropin_guard = if !c.dry() {
        let p = c.t(SKIP_OS_PROBER_DROPIN);
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&p, b"GRUB_DISABLE_OS_PROBER=true\n");
        Some(TempFileCleanupGuard(p))
    } else {
        None
    };
    c.chroot(&["GRUB_DISABLE_OS_PROBER=true", "update-grub"], None)
}

fn boot_loader(c: &mut Ctx, d: &Devices) -> Result<(), String> {
    c.stage(10, "Installing the boot loader");
    if !c.plan.uefi && !c.uses_steps() {
        // BIOS: the BIOS GRUB package from the ISO's pool replaces the EFI one (offline)
        let pool = iso_pool(&c.plan.squashfs_path);
        let mut debs: Vec<String> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&pool) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n.ends_with(".deb") {
                    if !c.dry() {
                        let to = c.t(&format!("/var/cache/nfua-pool/{n}"));
                        let _ = std::fs::create_dir_all(to.parent().unwrap_or(Path::new("/")));
                        std::fs::copy(e.path(), &to).map_err(|er| format!("copy {n}: {er}"))?;
                    }
                    debs.push(format!("/var/cache/nfua-pool/{n}"));
                }
            }
        }
        debs.sort();
        if c.dry() && debs.is_empty() {
            debs.push("/var/cache/nfua-pool/grub-pc_*.deb".into());
        }
        if !debs.is_empty() {
            c.emit("Installing the BIOS boot packages", 0.05, None, None);
            let mut args = vec!["apt-get", "install", "-y"];
            args.extend_from_slice(FAST_APT_INSTALLER_OPTS);
            args.extend(debs.iter().map(String::as_str));
            c.chroot(&args, None)?;
        }
        if !c.dry() {
            let _ = std::fs::remove_dir_all(c.t("/var/cache/nfua-pool"));
        }
    }
    if c.plan.encrypt_luks2 {
        c.emit("Saving console keymap for encrypted boot", 0.12, None, None);
        if let Err(e) = c.chroot(&["setupcon", "--save-only"], None) {
            c.note(&format!("warning: setupcon --save-only failed (initramfs keymap may fall back to US): {e}"));
        }
    }
    let mut boot_mode = boot_setup(c, d)?;
    if boot_mode.is_some() {
        enable_boot_health_units(c);
    }

    let preemptive_no_nvram = c.plan.uefi && (c.uses_steps() || d.efi.is_some());
    let mut used_no_nvram = preemptive_no_nvram;
    let grub_args: Vec<String> = if c.plan.uefi {
        let use_sb = c.dry() || c.t("/usr/lib/grub/x86_64-efi-signed").is_dir();
        uefi_grub_install_args(use_sb, preemptive_no_nvram)
    } else {
        vec![
            "grub-install".into(),
            "--target=i386-pc".into(),
            "--recheck".into(),
            "--force".into(),
            d.disk.clone(),
        ]
    };

    let kernels = if c.dry() { Vec::new() } else { enumerate_boot_kernels(&c.target) };
    if !kernels.is_empty() {
        c.emit("Building the start-up image (initramfs) and installing GRUB", 0.15, None, None);
        let grub_res = {
            let _tmp_guard = prepare_mkinitramfs_tmpdir(&c.target)?;
            let mut batch: Vec<(String, Vec<String>)> = kernels
                .iter()
                .map(|ver| {
                    let out = format!("/boot/initrd.img-{ver}.new");
                    c.chroot_cmd(&[
                        "TMPDIR=/run/nfua-mkinitramfs",
                        "mkinitramfs",
                        "-o",
                        out.as_str(),
                        ver.as_str(),
                    ])
                })
                .collect();
            let grub_refs: Vec<&str> = grub_args.iter().map(String::as_str).collect();
            batch.push(c.chroot_cmd(&grub_refs));
            let parallel = c.probe.ram_gb >= 2.5;
            let mut results = c.ex.run_batch(&batch, parallel);
            let grub_res = results
                .pop()
                .unwrap_or_else(|| Err("grub-install batch worker missing result".into()));
            let initrd_err = results.into_iter().find_map(Result::err);
            match initrd_err {
                None => finalize_parallel_initrds(c, &kernels)?,
                Some(e) => {
                    cleanup_initrd_new_files(&c.target, &kernels);
                    if boot_mode.is_none() {
                        return Err(e);
                    }
                    c.note(&format!(
                        "warning: the lean start-up image could not be built ({e}); using the broad start-up image and the GRUB menu"
                    ));
                    boot_mode = broad_boot_fallback(c, d);
                    build_initramfs_only(c, &kernels)?;
                }
            }
            grub_res
        };
        if matches!(boot_mode, Some(BootMode::GrubLean | BootMode::Bios)) {
            grub_all_drivers_image(c);
        }
        if let Err(first_err) = grub_res {
            if c.plan.uefi && !preemptive_no_nvram {
                c.note(&format!(
                    "warning: grub-install failed ({first_err}); retrying with --no-nvram for locked or full UEFI NVRAM"
                ));
                let mut retry_args: Vec<&str> = grub_args.iter().map(String::as_str).collect();
                retry_args.push("--no-nvram");
                c.chroot(&retry_args, None)?;
                used_no_nvram = true;
            } else {
                return Err(first_err);
            }
        }
        if c.plan.uefi {
            find_installed_efi_loader(&c.t("/boot/efi"))?;
        }
    } else {
        c.emit("Building the start-up image (initramfs)", 0.15, None, None);
        if let Err(e) = c.chroot(&["update-initramfs", "-u", "-k", "all"], None) {
            if boot_mode.is_none() {
                return Err(e);
            }
            // the lean image could not be built: back to the broad start-up image and the GRUB menu
            c.note(&format!(
                "warning: the lean start-up image could not be built ({e}); using the broad start-up image and the GRUB menu"
            ));
            boot_mode = broad_boot_fallback(c, d);
            c.chroot(&["update-initramfs", "-u", "-k", "all"], None)?;
        }
        if matches!(boot_mode, Some(BootMode::GrubLean | BootMode::Bios)) {
            grub_all_drivers_image(c);
        }
        c.emit("Installing GRUB", 0.55, None, None);
        let grub_refs: Vec<&str> = grub_args.iter().map(String::as_str).collect();
        if let Err(first_err) = c.chroot(&grub_refs, None) {
            if c.plan.uefi && !preemptive_no_nvram {
                c.note(&format!(
                    "warning: grub-install failed ({first_err}); retrying with --no-nvram for locked or full UEFI NVRAM"
                ));
                let mut retry_args = grub_refs;
                retry_args.push("--no-nvram");
                c.chroot(&retry_args, None)?;
                used_no_nvram = true;
            } else {
                return Err(first_err);
            }
        }
        if c.plan.uefi && !c.dry() {
            find_installed_efi_loader(&c.t("/boot/efi"))?;
        }
    }

    let skip_os_prober = no_other_os_possible(c.plan, c.probe) || c.os_prober_confirmed_empty;
    c.emit("Writing the boot menu (other systems included)", 0.75, None, None);
    run_update_grub(c, skip_os_prober)?;
    if boot_mode == Some(BootMode::SdBoot) {
        // unified kernel images, the Canonical kernel copies, systemd-boot entries and the
        // Secure Boot router on the EFI partition (written last, after grub-install)
        c.emit("Writing the start-up image files (systemd-boot)", 0.82, None, None);
        if let Err(e) = c.chroot(&[BOOTCTL, "kernel-added", "--all"], None) {
            c.note(&format!("warning: systemd-boot files not written ({e}); switching to the GRUB menu"));
            let switched = bootctl_install_args(c, d, BootMode::GrubLean).and_then(|args| {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                c.ex.run(BOOTCTL, &refs, None)
            });
            boot_mode = match switched {
                Ok(_) => Some(BootMode::GrubLean),
                Err(e) => {
                    c.note(&format!("warning: GRUB-lean setup failed too ({e})"));
                    broad_boot_fallback(c, d)
                }
            };
            build_initramfs_only(c, &kernels)?;
            if boot_mode.is_some() {
                grub_all_drivers_image(c);
            }
            run_update_grub(c, skip_os_prober)?;
        }
    }
    verify_grub_handoff(c, boot_mode)?;
    if uses_subvols(c, d) {
        // O2: Write restore.json AFTER Stage 9-10 package purges so 80-nfua-btrfs-snapshot never
        // creates bogus pre-install snapshots of the half-installed live tree during install.
        if c.dry() {
            c.report.files.push(format!("/{}", pi::RESTORE_CONF));
            c.report.log.push(format!("restore.json:\n{}", pi::restore_settings()));
        } else {
            let path = pi::write_restore_config(&c.target)?;
            c.report.files.push(path);
        }
        // The boot guard: the ESP failed-start counter, the (empty) snapshot menu and the engine state,
        // and the boot step that promotes a snapshot from the boot menu. Never fatal: a computer that
        // starts without them still starts.
        let snapshot = "/usr/libexec/nfua/nfua-snapshot";
        if c.dry() || c.t(snapshot).is_file() {
            if let Err(e) = c.chroot(&[snapshot, "boot-entries", "--init"], None) {
                c.note(&format!("warning: the snapshot boot menu was not set up: {e}"));
            }
        }
        if c.dry() || c.t("/usr/lib/systemd/system/nfua-restore-boot.service").is_file() {
            if let Err(e) = c.chroot(&["systemctl", "enable", "nfua-restore-boot.service"], None) {
                c.note(&format!("warning: the restore boot step was not switched on: {e}"));
            }
        }
    }
    // the initrds hold no secrets, but are root-only on NFUA OS
    if !c.dry() {
        if let Ok(rd) = std::fs::read_dir(c.t("/boot")) {
            use std::os::unix::fs::PermissionsExt;
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with("initrd.img-") {
                    let _ = std::fs::set_permissions(e.path(), std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        for store in [pi::SNAPSHOTS, pi::RESTORE_SNAPSHOTS] {
            let snaps = c.t(store);
            if snaps.is_dir() {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&snaps, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    if c.uses_steps() {
        c.install_step("finish", 0.9)?;
        if c.plan.uefi && !c.dry() && used_no_nvram {
            verify_uefi_boot_path_after_step(c, d)?;
        }
    } else if c.plan.uefi {
        efi_finish(c, d, used_no_nvram)?;
    }
    c.emit("Boot loader installed", 1.0, None, None);
    Ok(())
}

/// Locate the installed UEFI loader binary (`shimx64.efi` preferred, else `grubx64.efi`) inside
/// `<esp>/EFI/<EFI_BOOTLOADER_ID>/` and verify it is a non-empty regular file.
fn find_installed_efi_loader(esp: &Path) -> Result<(PathBuf, PathBuf, &'static str), String> {
    let efi_dir = ci_child(esp, "EFI").ok_or_else(|| {
        format!("UEFI boot setup failed: EFI directory missing on {}", esp.display())
    })?;
    let ub = ci_child(&efi_dir, pi::EFI_BOOTLOADER_ID).ok_or_else(|| {
        format!(
            "UEFI boot setup failed: EFI/{} directory missing after grub-install",
            pi::EFI_BOOTLOADER_ID
        )
    })?;
    for name in ["shimx64.efi", "grubx64.efi"] {
        if let Some(p) = ci_child(&ub, name) {
            if std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.len() > 0) {
                return Ok((ub, p, name));
            }
        }
    }
    Err(format!(
        "UEFI boot setup failed: neither shimx64.efi nor grubx64.efi was installed under {}",
        ub.display()
    ))
}

/// True when `EFI/BOOT/BOOTX64.EFI` exists, is non-empty, and matches our `nfua-os-fallback.sha256` marker.
fn fallback_loader_verified_ours(c: &mut Ctx, esp: &Path) -> bool {
    let Some(efi_dir) = ci_child(esp, "EFI") else { return false };
    let Some(boot) = ci_child(&efi_dir, "BOOT") else { return false };
    let (Some(loader), Some(mark)) = (ci_child(&boot, "BOOTX64.EFI"), ci_child(&boot, "nfua-os-fallback.sha256")) else {
        return false;
    };
    if !std::fs::metadata(&loader).is_ok_and(|m| m.is_file() && m.len() > 0) {
        return false;
    }
    let want = std::fs::read_to_string(&mark)
        .unwrap_or_default()
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string();
    if want.is_empty() {
        return false;
    }
    let got = c
        .ex
        .run("sha256sum", &[&loader.to_string_lossy()], None)
        .ok()
        .and_then(|s| s.split_whitespace().next().map(String::from));
    got.as_deref() == Some(want.as_str())
}

/// Verify after `install-step finish` (when `grub-install --no-nvram` was used) that either a
/// verified UEFI NVRAM entry exists for our EFI partition OR our `EFI/BOOT/BOOTX64.EFI` fallback
/// is verified installed.
fn verify_uefi_boot_path_after_step(c: &mut Ctx, d: &Devices) -> Result<(), String> {
    let esp = c.t("/boot/efi");
    let _ = find_installed_efi_loader(&esp)?;
    if fallback_loader_verified_ours(c, &esp) {
        return Ok(());
    }
    if let Some(efi) = &d.efi {
        let num = partition_number(efi);
        let uuid = c.blkid("PARTUUID", efi).map(|u| u.to_ascii_lowercase()).ok();
        if let (Some(num), Some(uuid)) = (num, uuid) {
            let listing = c.run("efibootmgr", &["-v"]).unwrap_or_default();
            if !pi::efibootmgr_our_entries(&listing, &uuid, num).is_empty() {
                return Ok(());
            }
        }
    }
    Err(
        "UEFI boot setup failed: grub-install required --no-nvram, no UEFI NVRAM boot entry was verified, and EFI/BOOT/BOOTX64.EFI fallback is not ours (occupied by another system or unavailable). Enable UEFI NVRAM writes in firmware settings or use a dedicated EFI System Partition."
            .into(),
    )
}

/// Fallback path `EFI/BOOT/BOOTX64.EFI` (only when free or ours), `BOOTX64.CSV` with our name,
/// and exactly one firmware entry "NFUA OS" on the target EFI partition. When `!dry`, verifies
/// that the installed EFI loader exists AND that either a UEFI NVRAM entry OR our fallback
/// `EFI/BOOT/BOOTX64.EFI` path was verified; fails with a distinct boot-setup error if neither exists.
fn efi_finish(c: &mut Ctx, d: &Devices, used_no_nvram: bool) -> Result<(), String> {
    let Some(efi) = d.efi.clone() else { return Ok(()) };
    c.emit("Naming the firmware boot entry \"NFUA OS\"", 0.85, None, None);
    let esp = c.t("/boot/efi");
    let mut fallback_verified = false;
    let loader_name: &'static str = if c.dry() {
        "shimx64.efi"
    } else {
        let (ub, loader_src, name) = find_installed_efi_loader(&esp)?;
        let efi_dir = ci_child(&esp, "EFI").unwrap_or_else(|| esp.join("EFI"));
        let boot = ci_child(&efi_dir, "BOOT").unwrap_or_else(|| efi_dir.join("BOOT"));
        let loader = ci_child(&boot, "BOOTX64.EFI");
        let mark = ci_child(&boot, "nfua-os-fallback.sha256");
        let mut sum = |p: &Path| {
            c.ex.run("sha256sum", &[&p.to_string_lossy()], None)
                .ok()
                .and_then(|s| s.split_whitespace().next().map(String::from))
        };
        let ours = match (&loader, &mark) {
            (None, _) => true,
            (Some(l), Some(m)) => {
                let want = std::fs::read_to_string(m)
                    .unwrap_or_default()
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_string();
                !want.is_empty() && sum(l).as_deref() == Some(want.as_str())
            }
            _ => false,
        };
        if ours {
            std::fs::create_dir_all(&boot).map_err(|e| format!("create EFI/BOOT: {e}"))?;
            let l = loader.unwrap_or_else(|| boot.join("BOOTX64.EFI"));
            std::fs::copy(&loader_src, &l).map_err(|e| format!("fallback loader: {e}"))?;
            if name == "shimx64.efi" {
                let grub_src = ci_child(&ub, "grubx64.efi").unwrap_or_else(|| ub.join("grubx64.efi"));
                std::fs::copy(&grub_src, boot.join("grubx64.efi")).map_err(|e| format!("fallback GRUB: {e}"))?;
                if let Some(mm) = ci_child(&ub, "mmx64.efi").filter(|p| p.is_file()) {
                    let _ = std::fs::copy(&mm, boot.join("mmx64.efi"));
                }
            }
            let copied_ok = std::fs::metadata(&l).is_ok_and(|m| m.is_file() && m.len() > 0);
            if let Some(s) = sum(&l) {
                let _ = std::fs::write(
                    mark.unwrap_or_else(|| boot.join("nfua-os-fallback.sha256")),
                    format!("{s}  BOOTX64.EFI\n"),
                );
            }
            fallback_verified = copied_ok;
        } else {
            c.note("the fallback loader EFI/BOOT/BOOTX64.EFI belongs to another system: left as it is");
        }
        if let Some(csv) = ci_child(&ub, "BOOTX64.CSV").filter(|p| p.is_file()) {
            let _ = std::fs::write(csv, pi::bootx64_csv());
        }
        name
    };
    // the firmware entry: ours first, then the old ones on this partition are dropped
    let disk = crate::probe::disk_of_partition(&efi).unwrap_or_default();
    let num = partition_number(&efi);
    let uuid = c.blkid("PARTUUID", &efi).map(|u| u.to_ascii_lowercase()).ok();
    let mut nvram_verified = false;
    if let (Some(num), Some(uuid)) = (num, uuid.filter(|u| u.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-'))) {
        if !disk.is_empty() {
            let listing = c.run("efibootmgr", &["-v"]).unwrap_or_default();
            let old = pi::efibootmgr_our_entries(&listing, &uuid, num);
            let n = num.to_string();
            let loader = format!("\\EFI\\{}\\{loader_name}", pi::EFI_BOOTLOADER_ID);
            match c.run("efibootmgr", &["-q", "-c", "-d", &disk, "-p", &n, "-L", pi::DISTRIBUTOR, "-l", &loader]) {
                Ok(_) => {
                    for id in old {
                        let _ = c.run("efibootmgr", &["-q", "-b", &id, "-B"]);
                    }
                    if c.dry() {
                        nvram_verified = true;
                    } else {
                        let after = c.run("efibootmgr", &["-v"]).unwrap_or_default();
                        nvram_verified = !pi::efibootmgr_our_entries(&after, &uuid, num).is_empty();
                        if !nvram_verified {
                            c.note("warning: efibootmgr -c succeeded but no NFUA OS entry appeared in efibootmgr -v");
                        }
                    }
                }
                Err(e) => {
                    c.note(&format!("the firmware did not take the \"NFUA OS\" entry (locked or full NVRAM?): {e}"));
                    // Only count pre-existing NVRAM entry if grub-install succeeded WITHOUT --no-nvram.
                    nvram_verified = !used_no_nvram && !old.is_empty();
                }
            }
        }
    } else {
        c.note("no partition number or PARTUUID for the EFI partition: firmware entries left as they are");
    }
    if !c.dry() && !nvram_verified && !fallback_verified {
        return Err(
            "UEFI boot setup failed: no usable UEFI boot path could be registered (firmware NVRAM entry was not created/verified and EFI/BOOT/BOOTX64.EFI fallback is occupied by another system or unavailable). Enable UEFI NVRAM writes in firmware settings or install with a dedicated EFI System Partition."
                .into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::tests::{live_probe, plan};
    use std::sync::mpsc::channel;

    fn dry(plan: &InstallPlan, probe: &SystemProbe) -> (Result<RunReport, String>, Vec<ProgressEvent>) {
        dry_with(plan, probe, None)
    }

    pub(crate) const TEST_TARGET: &str = "/tmp/nfua-setup-root-test/target";

    fn dry_with(plan: &InstallPlan, probe: &SystemProbe, steps: Option<&str>) -> (Result<RunReport, String>, Vec<ProgressEvent>) {
        let (tx, rx) = channel();
        let opts = RunOptions {
            dry_run: true,
            dry_step_delay: Duration::ZERO,
            target_dir: PathBuf::from(TEST_TARGET),
            step_command: steps.map(PathBuf::from),
            steps_in_dry_run: steps.is_some(),
            step_timeouts: step_timeouts(None),
            quiet_stdout: false,
            cancel: None,
            mountinfo: None,
        };
        let r = run_install_with(plan, probe, &opts, tx);
        (r, rx.into_iter().collect())
    }

    #[test]
    fn stale_mounts_of_a_killed_run_are_removed_before_the_in_use_check() {
        let mut pr = live_probe();
        let sda = pr.disks.iter_mut().find(|d| d.path == "/dev/sda").expect("fixture has /dev/sda");
        sda.mountpoint = Some("/tmp/nfua-setup-root-dead01/target".into());
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        // Without the mount table, the stale mount refuses the run (as before).
        let (r, _) = dry_with(&p, &pr, None);
        assert!(r.unwrap_err().contains("in use (mounted at /tmp/nfua-setup-root-dead01/target)"));
        let mi = "\
22 1 8:2 / / rw - ext4 /dev/sdb2 rw
101 22 8:2 / /tmp/nfua-setup-root-dead01/target rw - btrfs /dev/sda rw
102 101 0:5 / /tmp/nfua-setup-root-dead01/target/dev rw - devtmpfs udev rw
103 22 8:2 / /tmp/nfua-setup-root-test/target rw - btrfs /dev/sda rw
104 22 8:9 / /mnt/nfua-setup-root-x/target rw - ext4 /dev/sdc1 rw
";
        let (tx, _rx) = channel();
        let opts = RunOptions {
            dry_run: true,
            dry_step_delay: Duration::ZERO,
            target_dir: PathBuf::from(TEST_TARGET),
            step_command: None,
            steps_in_dry_run: false,
            step_timeouts: step_timeouts(None),
            quiet_stdout: false,
            cancel: None,
            mountinfo: Some(mi.into()),
        };
        let r = run_install_with(&p, &pr, &opts, tx).unwrap();
        assert_eq!(r.commands[0], "umount /tmp/nfua-setup-root-dead01/target/dev");
        assert_eq!(r.commands[1], "umount /tmp/nfua-setup-root-dead01/target");
        let wipe = r.commands.iter().position(|c| c.starts_with("wipefs")).unwrap();
        assert!(wipe > 1, "cleanup runs before the first destructive command");
        assert!(!r.commands[..wipe].iter().any(|c| c.contains("nfua-setup-root-test")), "the own session is never cleared up front");
        assert!(!r.commands.iter().any(|c| c.contains("/mnt/nfua-setup-root-x")), "other paths are never touched");
    }

    fn has_cmd(r: &RunReport, needle: &str) -> bool {
        r.commands.iter().any(|c| c.contains(needle))
    }

    #[test]
    fn install_step_contract_uefi() {
        let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p.oobe.scale = Some(1.5);
        p.oobe.theme = "dark".into();
        let (r, ev) = dry_with(&p, &live_probe(), Some(STEP_COMMAND));
        let r = r.unwrap();
        let steps: Vec<&str> = r
            .commands
            .iter()
            .filter_map(|c| c.strip_prefix("/usr/libexec/nfua-live/install-step "))
            .map(|c| c.split(' ').next().unwrap())
            .collect();
        assert_eq!(steps, ["espcheck", "clock", "removelive", "gpudriver", "defaults", "finish"], "UEFI: no bootpkg");
        assert!(r.commands.iter().all(|c| !c.contains("install-step") || c.ends_with(" /tmp/nfua-setup-root-test/target")));
        let idx = |n: &str| r.commands.iter().position(|c| c.contains(n)).unwrap_or_else(|| panic!("no {n}"));
        // the profile's sequence
        assert!(idx("mount -t vfat") < idx("install-step espcheck"));
        assert!(idx("install-step espcheck") < idx("unsquashfs"));
        assert!(!has_cmd(&r, "hwclock --systohc --utc"), "install-step clock owns RTC writing so offline dual-boot never shifts");
        assert!(idx("locale-gen") < idx("install-step clock"));
        assert!(idx("useradd") < idx("install-step removelive"));
        assert!(idx("install-step defaults") < idx("update-initramfs"));
        assert!(idx("update-grub") < idx("install-step finish"));
        // the built-in steps are not run as well
        assert!(!r.commands.iter().any(|c| c.contains("efibootmgr") || c.contains("nfua-hwsetup") || c.contains("apt-get purge") || c.contains("os-prober")));
        // the contract lines are logged in order
        let lines: Vec<&String> = r.log.iter().filter(|l| l.starts_with("nfua-setup: run ")).collect();
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[0], "nfua-setup: run /usr/libexec/nfua-live/install-step espcheck /tmp/nfua-setup-root-test/target");
        assert_eq!(lines[5], "nfua-setup: run /usr/libexec/nfua-live/install-step finish /tmp/nfua-setup-root-test/target");
        assert!(ev.last().unwrap().done && ev.last().unwrap().error.is_none());
        // the new user's files
        for f in ["/home/anna/.config/nfua/session/keyboard.json", "/home/anna/.config/nfua/shell/scale.json", "/home/anna/.config/nfua/shell/theme.json"] {
            assert!(r.files.iter().any(|x| x == f), "{f} not written: {:?}", r.files);
        }
    }

    #[test]
    fn install_step_contract_bios_has_bootpkg_first() {
        let mut pr = live_probe();
        pr.uefi = false;
        let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p.uefi = false;
        let (r, _) = dry_with(&p, &pr, Some(STEP_COMMAND));
        let r = r.unwrap();
        let steps: Vec<&str> = r.commands.iter().filter_map(|c| c.strip_prefix("/usr/libexec/nfua-live/install-step ")).map(|c| c.split(' ').next().unwrap()).collect();
        assert_eq!(steps, ["espcheck", "clock", "bootpkg", "removelive", "gpudriver", "defaults", "finish"]);
        assert!(!r.commands.iter().any(|c| c.contains("nfua-pool")), "the BIOS packages come from bootpkg");
    }

    #[test]
    fn target_prefix_and_timeouts() {
        let d1 = default_target_dir();
        let d2 = default_target_dir();
        assert!(d1.to_string_lossy().starts_with("/tmp/nfua-setup-root-"));
        assert!(d1.to_string_lossy().ends_with("/target"), "must mount inside 0700 parent dir: {}", d1.display());
        assert!(is_valid_target_dir(&d1));
        assert!(is_valid_target_dir(Path::new("/run/nfua-setup/root-abc123")));
        // Direct child of /tmp (no 0700 parent dir) MUST be rejected!
        assert!(!is_valid_target_dir(Path::new("/tmp/nfua-setup-root-flat")));
        assert!(!is_valid_target_dir(Path::new("/tmp/nfua-setup-root-abc/../etc")));
        assert_ne!(d1, d2, "target mount path must be unpredictable, not fixed PID");
        assert!(!d1.to_string_lossy().ends_with(&format!("-{}", std::process::id())));
        let priv_dir = create_private_temp_dir("/tmp/nfua-setup-test-priv-").unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&priv_dir).unwrap().permissions().mode() & 0o777, 0o700);
        // Verify private child creation inside 0700 parent
        let child = create_private_mount_child_in(&priv_dir, "mnt-").unwrap();
        assert_eq!(std::fs::metadata(&child).unwrap().permissions().mode() & 0o777, 0o700);
        let _ = std::fs::remove_dir(&child);
        let _ = std::fs::remove_dir(&priv_dir);
        let (tx, _rx) = channel();
        let opts = RunOptions { dry_run: true, target_dir: PathBuf::from("/mnt/x"), ..RunOptions::default() };
        let e = run_install_with(&plan(TargetMode::EraseDisk { disk: "/dev/sda".into() }), &live_probe(), &opts, tx).unwrap_err();
        assert!(e.contains("/tmp/nfua-setup-root-"), "{e}");
        let (tx2, _rx2) = channel();
        let opts_flat = RunOptions { dry_run: true, target_dir: PathBuf::from("/tmp/nfua-setup-root-flat"), ..RunOptions::default() };
        assert!(run_install_with(&plan(TargetMode::EraseDisk { disk: "/dev/sda".into() }), &live_probe(), &opts_flat, tx2).is_err());
        let t = step_timeouts(Some(r#"{"step_timeouts": {"espcheck": 5, "finish": 0}}"#));
        assert_eq!(t[0], ("espcheck".to_string(), 5));
        assert_eq!(t.iter().find(|x| x.0 == "finish").unwrap().1, 1800, "0 is no limit: default");
        assert_eq!(step_timeouts(None).len(), 7);
        let profile = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/setup-profile.json")).unwrap();
        let t = step_timeouts(Some(&profile));
        assert_eq!(t.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["espcheck", "clock", "bootpkg", "removelive", "gpudriver", "defaults", "finish"]);
        assert_eq!(t[0].1, 86400);
        assert_eq!(step_line(Path::new(STEP_COMMAND), "finish", Path::new("/tmp/nfua-setup-root-42/target")), "nfua-setup: run /usr/libexec/nfua-live/install-step finish /tmp/nfua-setup-root-42/target");
    }

    #[test]
    fn real_exec_step_timeout_stops_the_process() {
        let mut ex = RealExec::default();
        let start = Instant::now();
        let mut lines = Vec::new();
        let r = ex.run_lines_timeout("sh", &["-c", "echo started; sleep 30"], Duration::from_millis(300), &mut |l: &str| lines.push(l.to_string()));
        assert!(r.unwrap_err().contains("did not finish within"));
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(lines, ["started"]);
        let r = ex.run_lines_timeout("sh", &["-c", "echo ok"], Duration::from_secs(20), &mut |_: &str| {});
        assert!(r.is_ok());
        let r = ex.run_lines_timeout("sh", &["-c", "echo bad >&2; exit 3"], Duration::from_secs(20), &mut |_: &str| {});
        assert!(r.unwrap_err().contains("bad"));
    }

    #[test]
    fn stages_sum_to_100() {
        let s: f32 = STAGES.iter().map(|s| s.1).sum();
        assert!((s - 100.0).abs() < 0.001);
    }

    #[test]
    fn unsquashfs_progress_parse() {
        assert_eq!(parse_unsquashfs_progress("42"), Some(42.0));
        assert_eq!(parse_unsquashfs_progress(" 100 "), Some(100.0));
        assert_eq!(parse_unsquashfs_progress("[=======|      ] 1234/5678  21%"), Some(21.0));
        assert_eq!(parse_unsquashfs_progress("Parallel unsquashfs: Using 8 processors"), None);
        assert_eq!(parse_unsquashfs_progress("130"), None);
        assert_eq!(parse_unsquashfs_progress("created 1234 files"), None);
        let (sp, eta) = copy_rate(10_000_000_000, 50.0, Duration::from_secs(20));
        assert_eq!(sp, Some(250.0));
        assert_eq!(eta, Some(20));
        assert_eq!(copy_rate(0, 50.0, Duration::from_secs(20)), (None, None));
        assert_eq!(copy_rate(1, 0.0, Duration::from_secs(20)), (None, None));
    }

    #[test]
    fn dry_run_erase_disk_uefi_stream() {
        let (r, ev) = dry(&plan(TargetMode::EraseDisk { disk: "/dev/sda".into() }), &live_probe());
        let r = r.unwrap();
        // events: monotonic percent, every stage seen, ends done at 100
        let mut last = -1.0;
        for e in &ev {
            assert!(e.percent + 0.001 >= last, "percent went back: {} -> {} ({})", last, e.percent, e.detail);
            last = e.percent;
            assert_eq!(e.step_count, STAGES.len());
            assert!(e.error.is_none());
        }
        let stages: std::collections::BTreeSet<usize> = ev.iter().map(|e| e.step_idx).collect();
        assert_eq!(stages.len(), STAGES.len(), "every stage reported");
        let end = ev.last().unwrap();
        assert!(end.done && end.percent == 100.0 && end.detail.contains("nothing was written"));
        assert_eq!(ev.iter().filter(|e| e.done).count(), 1);
        let copy: Vec<&ProgressEvent> = ev.iter().filter(|e| e.step_idx == 5 && e.detail.contains('%')).collect();
        assert!(copy.len() >= 20, "smooth copy progress");
        assert!(copy.last().unwrap().percent > 60.0);
        // commands, in order
        let idx = |n: &str| r.commands.iter().position(|c| c.contains(n)).unwrap_or_else(|| panic!("no {n}: {:#?}", r.commands));
        assert!(idx("wipefs --all --force /dev/sda") < idx("sfdisk"));
        assert!(idx("sfdisk") < idx("mkfs.vfat -F 32 -n EFI /dev/sda1"));
        assert!(has_cmd(&r, "mkfs.btrfs -f -L 'NFUA OS' /dev/sda2"));
        for sv in ["@", "@home", "@var_log", "@var_cache", "@snapshots"] {
            assert!(has_cmd(&r, &format!("btrfs subvolume create /tmp/nfua-setup-root-test/top/{sv}")), "{sv}");
        }
        assert!(!has_cmd(&r, "top/@restore") && !has_cmd(&r, "top/@log"));
        assert!(has_cmd(&r, "chmod 0700 /tmp/nfua-setup-root-test/top/@snapshots"));
        assert!(has_cmd(&r, "mkdir -m 0700 /tmp/nfua-setup-root-test/top/@snapshots/.nfua"));
        assert!(has_cmd(&r, "subvol=@var_log /dev/sda2 /tmp/nfua-setup-root-test/target/var/log"));
        assert!(has_cmd(&r, "subvol=@var_cache /dev/sda2 /tmp/nfua-setup-root-test/target/var/cache"));
        assert!(has_cmd(&r, "subvol=@snapshots /dev/sda2 /tmp/nfua-setup-root-test/target/.snapshots"));
        // Parents first: / before /var/log and /var/cache.
        assert!(idx("subvol=@ /dev/sda2") < idx("subvol=@var_log") && idx("subvol=@var_log") < idx("subvol=@var_cache"));
        // The boot guard is set up after the boot menu was written.
        assert!(idx("update-grub") < idx("nfua-snapshot boot-entries --init"));
        assert!(has_cmd(&r, "systemctl enable nfua-restore-boot.service"));
        assert!(has_cmd(&r, "mount -t vfat -o umask=0077 /dev/sda1 /tmp/nfua-setup-root-test/target/boot/efi"));
        assert!(idx("unsquashfs -f -percentage -d /tmp/nfua-setup-root-test/target /cdrom/casper/filesystem.squashfs") < idx("locale-gen"));
        assert!(has_cmd(&r, "mount -t efivarfs efivarfs /tmp/nfua-setup-root-test/target/sys/firmware/efi/efivars"));
        assert!(has_cmd(&r, "systemd-machine-id-setup --root=/tmp/nfua-setup-root-test/target"));
        assert!(has_cmd(&r, "useradd --create-home --user-group --shell /bin/bash --comment 'Anna Smith' --groups adm,cdrom,dip,lpadmin,plugdev,sudo,sambashare,systemd-journal anna"));
        assert!(has_cmd(&r, "chpasswd"));
        assert!(!r.commands.iter().any(|c| c.contains("secret pass")), "password never logged");
        assert!(has_cmd(&r, "apt-get purge -y --no-download"));
        assert!(has_cmd(&r, "nfua-hwsetup --distro --target /tmp/nfua-setup-root-test/target --ram-bytes 17179869184 --locale uk_UA.UTF-8 --timezone Europe/Kyiv"));
        assert!(idx("update-initramfs -u -k all") < idx("grub-install"));
        assert!(has_cmd(&r, "grub-install --target=x86_64-efi --efi-directory=/boot/efi --bootloader-id=ubuntu --force --uefi-secure-boot --no-nvram"));
        assert!(!r.commands.iter().any(|c| c.contains("grub-install --target=x86_64-efi") && c.contains("--recheck")), "UEFI grub-install must omit BIOS-only --recheck");
        assert!(idx("grub-install") < idx("update-grub"));
        assert!(has_cmd(&r, "efibootmgr -q -c -d /dev/sda -p 1 -L 'NFUA OS' -l '\\EFI\\ubuntu\\shimx64.efi'"));
        assert!(!r.commands.iter().any(|c| c == "sync"), "O5: duplicate top-level sync removed (MountGuard::release flushes target)");
        let final_umount = r
            .commands
            .iter()
            .rposition(|c| c.starts_with("umount "))
            .unwrap();
        assert!(idx("update-grub") < final_umount);
        // another system on the second disk: GRUB-lean with its menu, lean start-up image
        let bc = idx("/usr/libexec/nfua/nfua-bootctl --root /tmp/nfua-setup-root-test/target install --mode grub-lean --esp /boot/efi --firmware uefi --root-uuid 00000000-0000-4000-8000-00000000d7e5 --root-fs btrfs --esp-uuid D7E5-0001 --dual-boot");
        assert!(bc < idx("update-initramfs -u -k all"), "the lean config must exist before the start-up images are built");
        // the all-drivers image for the GRUB menu, before update-grub adds its entry
        let full = idx("nfua-bootctl kernel-added --all");
        assert!(idx("update-initramfs -u -k all") < full && full < idx("update-grub"));
        // every mount is unmounted, in reverse order (ignoring mount --make-rslave propagation flags)
        let mounts: Vec<String> = r
            .commands
            .iter()
            .filter(|c| c.starts_with("mount ") && !c.starts_with("mount --make-"))
            .map(|c| c.rsplit(' ').next().unwrap().to_string())
            .collect();
        let umounts: Vec<String> = r.commands.iter().filter(|c| c.starts_with("umount ")).map(|c| c[7..].to_string()).collect();
        assert_eq!(mounts.len(), umounts.len());
        let top = "/tmp/nfua-setup-root-test/top".to_string();
        let mut rest: Vec<String> = mounts.into_iter().filter(|m| *m != top).collect();
        rest.reverse();
        let after_top: Vec<String> = umounts.into_iter().filter(|m| *m != top).collect();
        assert_eq!(after_top, rest, "reverse order");
        for f in ["/etc/fstab", "/etc/hostname", "/etc/locale.conf", "/etc/lightdm/lightdm.conf", "/etc/default/grub", "/var/lib/nfua-install/clock.record"] {
            assert!(r.files.iter().any(|x| x == f), "{f} not written");
        }
        assert!(r.log.iter().any(|l| l.contains("subvol=@snapshots,nosuid,nodev,noexec")));
        assert!(r.files.iter().any(|x| x == "/etc/nfua-restore/restore.json"), "btrfs installs are protected (F8)");
    }

    #[test]
    fn dry_run_erase_disk_alone_uses_systemd_boot() {
        let mut pr = live_probe();
        for d in pr.disks.iter_mut() {
            for part in d.partitions.iter_mut() {
                part.os_hint = None;
            }
        }
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        assert_eq!(crate::plan::boot_mode(&p, &pr), BootMode::SdBoot);
        let (r, _) = dry(&p, &pr);
        let r = r.unwrap();
        let idx = |n: &str| r.commands.iter().position(|c| c.contains(n)).unwrap_or_else(|| panic!("no {n}: {:#?}", r.commands));
        let install = idx("/usr/libexec/nfua/nfua-bootctl --root /tmp/nfua-setup-root-test/target install --mode sdboot --esp /boot/efi --firmware uefi --root-uuid 00000000-0000-4000-8000-00000000d7e5 --root-fs btrfs --esp-uuid D7E5-0001");
        assert!(!r.commands[install].contains("--dual-boot"));
        let added = idx("/usr/libexec/nfua/nfua-bootctl kernel-added --all");
        assert!(r.commands[added].starts_with("chroot /tmp/nfua-setup-root-test/target "), "UKIs are built inside the new system");
        assert!(install < idx("update-initramfs -u -k all"));
        assert!(idx("update-initramfs -u -k all") < idx("grub-install"));
        assert!(idx("grub-install") < idx("update-grub"));
        assert!(idx("update-grub") < added, "the router replaces grub-install's EFI config last");
        assert!(r.log.iter().any(|l| l.starts_with("boot: sdboot")));
        let units = idx("systemctl enable nfua-boot-bless.service nfua-boot-heal.service");
        assert!(r.commands[units].starts_with("chroot /tmp/nfua-setup-root-test/target "), "enabled inside the new system");
        assert!(install < units && units < added, "boot counting is never left without its blesser");
        assert!(r.log.iter().any(|l| l.contains("lean start-up image")));
    }

    #[test]
    fn systemd_boot_failure_falls_back_to_grub_lean() {
        struct FailBootctl {
            commands: Vec<String>,
        }
        impl Exec for FailBootctl {
            fn run(&mut self, prog: &str, args: &[&str], _stdin: Option<&str>) -> Result<String, String> {
                let line = cmdline(prog, args);
                self.commands.push(line.clone());
                if line.contains("kernel-added --all") {
                    return Err("linuxx64.efi.stub: No such file or directory".into());
                }
                Ok(match prog {
                    "blkid" => "0f0e\n".into(),
                    _ => String::new(),
                })
            }
            fn run_lines(&mut self, prog: &str, args: &[&str], _line: &mut dyn FnMut(&str)) -> Result<(), String> {
                self.commands.push(cmdline(prog, args));
                Ok(())
            }
            fn is_dry(&self) -> bool {
                true
            }
            fn record(&self) -> &[String] {
                &self.commands
            }
        }
        let mut pr = live_probe();
        for d in pr.disks.iter_mut() {
            for part in d.partitions.iter_mut() {
                part.os_hint = None;
            }
        }
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        let (tx, _rx) = channel();
        let mut ex = FailBootctl { commands: Vec::new() };
        let mut ctx = Ctx {
            plan: &p,
            probe: &pr,
            ex: &mut ex,
            tx,
            target: PathBuf::from(TEST_TARGET),
            step: 0,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: None,
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: false,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        let dev = Devices { root: "/dev/sda2".into(), efi: Some("/dev/sda1".into()), disk: "/dev/sda".into(), format_root: true, format_efi: true, ..Default::default() };
        boot_loader(&mut ctx, &dev).expect("a failed systemd-boot setup never fails the install");
        assert!(ctx.report.log.iter().any(|l| l.contains("switching to the GRUB menu")));
        drop(ctx);
        let pos = |n: &str| ex.commands.iter().rposition(|c| c.contains(n)).unwrap_or_else(|| panic!("no {n}: {:#?}", ex.commands));
        let first = |n: &str| ex.commands.iter().position(|c| c.contains(n)).unwrap();
        assert!(first("kernel-added --all") < pos("install --mode grub-lean"));
        assert!(pos("install --mode grub-lean") < pos("update-initramfs -u -k all"), "start-up images rebuilt for GRUB-lean");
        assert!(pos("update-initramfs -u -k all") < pos("update-grub"));
        assert!(pos("kernel-added --all") < pos("update-grub"), "all-drivers image for the GRUB menu");
    }

    /// The lean start-up image cannot be built: the install rolls back to the broad image with
    /// the GRUB menu instead of aborting.
    #[test]
    fn lean_initramfs_failure_rolls_back_to_the_broad_image() {
        struct FailLean {
            commands: Vec<String>,
            failed: bool,
        }
        impl Exec for FailLean {
            fn run(&mut self, prog: &str, args: &[&str], _stdin: Option<&str>) -> Result<String, String> {
                let line = cmdline(prog, args);
                self.commands.push(line.clone());
                if line.contains("update-initramfs -u -k all") && !self.failed {
                    self.failed = true;
                    return Err("mkinitramfs: failed to determine device for /".into());
                }
                Ok(match prog {
                    "blkid" => "0f0e\n".into(),
                    _ => String::new(),
                })
            }
            fn run_lines(&mut self, prog: &str, args: &[&str], _line: &mut dyn FnMut(&str)) -> Result<(), String> {
                self.commands.push(cmdline(prog, args));
                Ok(())
            }
            fn is_dry(&self) -> bool {
                true
            }
            fn record(&self) -> &[String] {
                &self.commands
            }
        }
        let mut pr = live_probe();
        for d in pr.disks.iter_mut() {
            for part in d.partitions.iter_mut() {
                part.os_hint = None;
            }
        }
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        let (tx, _rx) = channel();
        let mut ex = FailLean { commands: Vec::new(), failed: false };
        let mut ctx = Ctx {
            plan: &p,
            probe: &pr,
            ex: &mut ex,
            tx,
            target: PathBuf::from(TEST_TARGET),
            step: 0,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: None,
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: false,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        let dev = Devices { root: "/dev/sda2".into(), efi: Some("/dev/sda1".into()), disk: "/dev/sda".into(), format_root: true, format_efi: true, ..Default::default() };
        boot_loader(&mut ctx, &dev).expect("a failed lean image rolls back instead of failing the install");
        assert!(ctx.report.log.iter().any(|l| l.contains("lean start-up image could not be built")));
        assert!(ctx.report.log.iter().any(|l| l == "boot: grub-lean with the broad start-up image"));
        drop(ctx);
        let first = |n: &str| ex.commands.iter().position(|c| c.contains(n)).unwrap_or_else(|| panic!("no {n}: {:#?}", ex.commands));
        let last = |n: &str| ex.commands.iter().rposition(|c| c.contains(n)).unwrap();
        let broad = first("install --mode grub-lean");
        assert!(ex.commands[broad].ends_with(" --initrd full"), "{}", ex.commands[broad]);
        assert!(first("update-initramfs -u -k all") < broad && broad < last("update-initramfs -u -k all"), "rebuilt after the rollback");
        assert!(!ex.commands.iter().any(|c| c.contains("kernel-added --all") && c.contains("sdboot")));
        assert!(last("update-initramfs -u -k all") < first("grub-install") && first("grub-install") < first("update-grub"));
        assert!(first("kernel-added --all") < first("update-grub"), "all-drivers entry for the GRUB menu");
    }

    #[test]
    fn dry_run_replace_partition_keeps_esp() {
        let (r, _) = dry(
            &plan(TargetMode::ReplacePartition { root_part: "/dev/nvme0n1p4".into(), efi_part: Some("/dev/nvme0n1p1".into()) }),
            &live_probe(),
        );
        let r = r.unwrap();
        assert!(!has_cmd(&r, "sfdisk") && !r.commands.iter().any(|c| c == "wipefs --all --force /dev/nvme0n1"), "partition table untouched");
        assert!(has_cmd(&r, "wipefs --all --force /dev/nvme0n1p4"), "root partition signatures wiped before mkfs");
        assert!(!has_cmd(&r, "wipefs --all --force /dev/nvme0n1p1"), "kept ESP is never wiped");
        assert!(!has_cmd(&r, "mkfs.vfat"), "the shared ESP is never formatted");
        assert!(has_cmd(&r, "mkfs.btrfs -f -L 'NFUA OS' /dev/nvme0n1p4"));
        assert!(!r.commands.iter().any(|c| c.contains("mkfs") && c.contains("nvme0n1p3")));
        assert!(has_cmd(&r, "efibootmgr -q -c -d /dev/nvme0n1 -p 1"));
    }

    #[test]
    fn dry_run_bios_ext4() {
        let mut pr = live_probe();
        pr.uefi = false;
        let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p.uefi = false;
        p.root_fs = RootFs::Ext4;
        p.account.autologin = true;
        let (r, ev) = dry(&p, &pr);
        let r = r.unwrap();
        assert!(ev.last().unwrap().done);
        assert!(has_cmd(&r, "sfdisk --wipe always --wipe-partitions always /dev/sda"));
        assert!(has_cmd(&r, "mkfs.ext4 -F -q -L 'NFUA OS' /dev/sda1"));
        assert!(!has_cmd(&r, "btrfs subvolume") && !has_cmd(&r, "mkfs.vfat") && !has_cmd(&r, "efivarfs"));
        assert!(
            r.commands.iter().any(|c| c.contains("apt-get install -y") && c.contains("--force-unsafe-io") && c.contains("/var/cache/nfua-pool/")),
            "BIOS GRUB from the ISO pool with fast dpkg options: {:?}",
            r.commands
        );
        assert!(has_cmd(&r, "grub-install --target=i386-pc --recheck --force /dev/sda"));
        assert!(!has_cmd(&r, "efibootmgr"));
        assert!(has_cmd(&r, "nfua-bootctl --root /tmp/nfua-setup-root-test/target install --mode bios --esp /boot/efi --firmware bios"));
        assert!(has_cmd(&r, "--root-fs ext4"));
        assert!(!has_cmd(&r, "--esp-uuid"));
        assert!(has_cmd(&r, "nfua-bootctl kernel-added --all"), "BIOS keeps an all-drivers entry too");
        assert!(has_cmd(&r, "groupadd --force --system autologin"));
        assert!(has_cmd(&r, ",autologin anna"));
        assert!(r.log.iter().any(|l| l.contains("/\text4\tdefaults,noatime,errors=remount-ro")));
        assert!(!r.files.iter().any(|x| x.contains("nfua-restore")), "ext4: no restore.json (unchanged behaviour)");
        assert!(!has_cmd(&r, "nfua-snapshot"));
    }

    #[test]
    fn refused_plan_sends_error_event() {
        let (r, ev) = dry(&plan(TargetMode::EraseDisk { disk: "/dev/sdb".into() }), &live_probe());
        let e = r.unwrap_err();
        assert!(e.contains("live medium"));
        assert_eq!(ev.len(), 1);
        assert!(ev[0].done && ev[0].error.as_deref() == Some(e.as_str()));
    }

    #[test]
    fn real_run_refused_under_automation_or_without_root() {
        // the test runner never has root here, and may run under automation: either refusal is fine,
        // and neither touches anything
        let (tx, rx) = channel();
        // a path that never exists: even as root outside automation the run stops before any write
        let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p.squashfs_path = "/nonexistent/nfua-setup-test.squashfs".into();
        let r = run_install(&p, &live_probe(), false, tx);
        let e = r.unwrap_err();
        assert!(e.contains("automation") || e.contains("root") || e.contains("not found"), "{e}");
        assert!(rx.into_iter().last().unwrap().done);
    }

    #[test]
    fn mount_guard_dry_reverse_and_partial() {
        let mut ex = DryExec::default();
        let mut g = MountGuard::new(true);
        for d in ["/t", "/t/home", "/t/boot/efi", "/t/proc"] {
            g.mount(&mut ex, &["--bind"], "x", Path::new(d)).unwrap();
        }
        g.unmount_from(Path::new("/t/boot/efi"), &mut ex).unwrap();
        assert_eq!(g.mounted(), [PathBuf::from("/t"), PathBuf::from("/t/home")]);
        assert!(g.release(Some(&mut ex)).is_empty());
        let um: Vec<&String> = ex.commands.iter().filter(|c| c.starts_with("umount")).collect();
        assert_eq!(um, ["umount /t/proc", "umount /t/boot/efi", "umount /t/home", "umount /t"]);
        assert!(g.mounted().is_empty());
    }

    #[test]
    fn cmdline_quoting() {
        assert_eq!(cmdline("a", &["b c", "d", "it's", ""]), "a 'b c' d 'it'\\''s' ''");
    }

    #[test]
    fn leftovers_skip_owned_files() {
        let t = crate::testutil::TempDir::new("leftovers");
        let r = t.path();
        for f in ["etc/modprobe.d/nvidia-graphics.conf", "etc/modprobe.d/other.conf", "usr/lib/systemd/system/nvidia-persistenced.service", "usr/bin/prime-select", "etc/prime-discrete"] {
            std::fs::create_dir_all(r.join(f).parent().unwrap()).unwrap();
            std::fs::write(r.join(f), "").unwrap();
        }
        std::fs::create_dir_all(r.join("var/lib/dpkg/info")).unwrap();
        std::fs::write(r.join("var/lib/dpkg/info/nvidia-compute-utils.list"), "/lib/systemd/system/nvidia-persistenced.service\n").unwrap();
        assert_eq!(nvidia_leftovers(r), ["/etc/modprobe.d/nvidia-graphics.conf", "/etc/prime-discrete", "/usr/bin/prime-select"]);
    }

    #[test]
    fn dry_run_shrink_ntfs_and_ext4() {
        use crate::plan::GIB;
        let mut pr = live_probe();
        pr.disks[2].partitions[2].used_bytes = Some(150 * GIB);
        let p = plan(TargetMode::ShrinkAndInstallAlong {
            source_part: "/dev/nvme0n1p3".into(),
            efi_part: Some("/dev/nvme0n1p1".into()),
            new_existing_bytes: 300 * GIB,
            nfua_alloc_bytes: 200 * GIB,
        });
        let (r, ev) = dry(&p, &pr);
        let r = r.unwrap();
        assert!(ev.last().unwrap().done && ev.last().unwrap().error.is_none());
        let idx = |n: &str| r.commands.iter().position(|c| c.contains(n)).unwrap_or_else(|| panic!("no {n}: {:#?}", r.commands));
        assert!(idx("sfdisk --no-act --no-reread /dev/nvme0n1") < idx("ntfsinfo -m /dev/nvme0n1p3"));
        assert!(idx("ntfsinfo -m /dev/nvme0n1p3") < idx("ntfsresize --no-action --no-progress-bar --size 307200Mi /dev/nvme0n1p3"));
        assert!(!r.commands.iter().any(|c| c.contains("ntfsresize") && c.contains("--no-action") && c.contains("--force")), "ntfsresize pre-check must NOT pass --force");
        assert!(idx("ntfsresize --no-action --no-progress-bar --size 307200Mi /dev/nvme0n1p3") < idx("ntfsresize --force --size 307200Mi /dev/nvme0n1p3"));
        assert!(idx("ntfsresize --force --size 307200Mi /dev/nvme0n1p3") < idx("sfdisk --no-reread /dev/nvme0n1"));
        assert!(r.log.iter().any(|l| l.contains("start=") && l.contains("size=")));
        assert!(r.log.iter().any(|l| l.contains("GRUB_TIMEOUT_STYLE=menu, GRUB_TIMEOUT=5")));
        // nvme0n1 in live_probe() has p1..=p5, so the new partition is p6
        assert!(has_cmd(&r, "mkfs.btrfs -f -L 'NFUA OS' /dev/nvme0n1p6"));
        assert!(!has_cmd(&r, "mkfs.vfat"), "existing ESP is never formatted");
        assert!(has_cmd(&r, "mount -t vfat -o umask=0077 /dev/nvme0n1p1"));

        // ext4 shrink + gap filling (when p2 is absent, p2 is reused cleanly)
        let mut pr_gap = pr.clone();
        pr_gap.disks[2].partitions.remove(1);
        pr_gap.disks[2].partitions[2].used_bytes = Some(30 * GIB);
        let p_ext = plan(TargetMode::ShrinkAndInstallAlong {
            source_part: "/dev/nvme0n1p4".into(),
            efi_part: Some("/dev/nvme0n1p1".into()),
            new_existing_bytes: 60 * GIB,
            nfua_alloc_bytes: 40 * GIB,
        });
        let (r_ext, _) = dry(&p_ext, &pr_gap);
        let r_ext = r_ext.unwrap();
        let idx_e = |n: &str| r_ext.commands.iter().position(|c| c.contains(n)).unwrap_or_else(|| panic!("no {n}: {:#?}", r_ext.commands));
        assert!(idx_e("sfdisk --no-act --no-reread /dev/nvme0n1") < idx_e("e2fsck -f -p /dev/nvme0n1p4"));
        assert!(idx_e("e2fsck -f -p /dev/nvme0n1p4") < idx_e("resize2fs /dev/nvme0n1p4 61440M"));
        assert!(idx_e("resize2fs /dev/nvme0n1p4 61440M") < idx_e("sfdisk --no-reread /dev/nvme0n1"));
        assert!(has_cmd(&r_ext, "mkfs.btrfs -f -L 'NFUA OS' /dev/nvme0n1p2"));

        // BIOS shrink (no ESP; GPT disk with BIOS boot partition)
        let mut pr_bios = live_probe();
        pr_bios.uefi = false;
        pr_bios.disks[2].partitions[1].parttype = crate::probe::BIOS_GRUB_PARTTYPE.into();
        pr_bios.disks[2].partitions[2].used_bytes = Some(150 * GIB);
        let mut p_bios = plan(TargetMode::ShrinkAndInstallAlong {
            source_part: "/dev/nvme0n1p3".into(),
            efi_part: None,
            new_existing_bytes: 300 * GIB,
            nfua_alloc_bytes: 200 * GIB,
        });
        p_bios.uefi = false;
        let (r_bios, _) = dry(&p_bios, &pr_bios);
        let r_bios = r_bios.unwrap();
        assert!(!has_cmd(&r_bios, "mount -t vfat"));
        assert!(has_cmd(&r_bios, "grub-install --target=i386-pc --recheck --force /dev/nvme0n1"));
    }

    #[test]
    fn dry_run_luks2_encryption_commands_and_crypttab() {
        // P0-1: UEFI + LUKS2 uses EraseDisk with p1=512M ESP, p2=1024M ext4 /boot, p3=LUKS2 root,
        // mounts /boot before /boot/efi, writes KEYMAP=y, and NEVER writes 60-nfua-luks.cfg.
        let pr = live_probe();
        let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p.encrypt_luks2 = true;
        p.luks_passphrase = "TopSecret#Luks2Pass".into();
        let (r, ev) = dry(&p, &pr);
        let r = r.unwrap();
        assert!(ev.last().unwrap().done && ev.last().unwrap().error.is_none());
        let idx = |n: &str| r.commands.iter().position(|c| c.contains(n)).unwrap_or_else(|| panic!("no {n}: {:#?}", r.commands));
        let boot_mkfs = idx("mkfs.ext4 -F -q -L 'NFUA BOOT' /dev/sda2");
        let wipe_luks = idx("wipefs --all --force /dev/sda3");
        let fmt_pos = idx("cryptsetup luksFormat --type luks2 --cipher aes-xts-plain64 --key-size 512 --hash sha512 --pbkdf argon2id --batch-mode --key-file - /dev/sda3");
        let open_pos = idx("cryptsetup open --key-file - /dev/sda3 cryptroot");
        let mkfs_pos = idx("mkfs.btrfs -f -L 'NFUA OS' /dev/mapper/cryptroot");
        let mount_boot = idx("mount -t ext4 -o defaults /dev/sda2 /tmp/nfua-setup-root-test/target/boot");
        let mount_efi = idx("mount -t vfat -o umask=0077 /dev/sda1 /tmp/nfua-setup-root-test/target/boot/efi");
        let setupcon_pos = idx("setupcon --save-only");
        let initrd_pos = idx("update-initramfs -u -k all");
        let close_pos = idx("cryptsetup close cryptroot");
        assert!(boot_mkfs < wipe_luks && wipe_luks < fmt_pos && fmt_pos < open_pos && open_pos < mkfs_pos);
        assert!(mount_boot < mount_efi, "/boot MUST mount before /boot/efi");
        assert!(mkfs_pos < setupcon_pos && setupcon_pos < initrd_pos && initrd_pos < close_pos);
        let bc = r.commands.iter().position(|c| c.contains("nfua-bootctl") && c.contains(" install ")).expect("boot setup");
        assert!(r.commands[bc].contains(" --luks"), "{}", r.commands[bc]);
        assert!(bc < initrd_pos);
        let last_umount = r.commands.iter().rposition(|c| c.starts_with("umount ")).unwrap();
        assert!(last_umount < close_pos, "cryptsetup close must happen after all unmounts");
        assert!(r.files.iter().any(|f| f == "/etc/crypttab"));
        assert!(r.files.iter().any(|f| f == "/etc/initramfs-tools/initramfs.conf"));
        assert!(!r.files.iter().any(|f| f.contains("60-nfua-luks.cfg")), "separate /boot must NOT emit GRUB_ENABLE_CRYPTODISK");
        assert!(r.log.iter().any(|l| l.contains("KEYMAP=y")));
        assert!(r.log.iter().any(|l| l.contains("\t/boot\text4\tdefaults\t0\t2")));
        assert!(r.log.iter().any(|l| l.contains("cryptroot\tUUID=00000000-0000-4000-8000-00000000d7e5\tnone\tluks,discard,initramfs")));
        assert!(r.log.iter().any(|l| l.contains("UUID=11111111-2222-4000-8000-00000000c207\t/\tbtrfs")));
        assert!(!r.commands.iter().any(|c| c.contains("TopSecret#Luks2Pass")));
        assert!(!r.log.iter().any(|l| l.contains("TopSecret#Luks2Pass")));

        // BIOS + EraseDisk + LUKS2: p1=1024M bootable ext4 /boot, p2=LUKS2 root, zero cryptodisk drop-in
        let mut pr_bios = live_probe();
        pr_bios.uefi = false;
        let mut p_bios = p.clone();
        p_bios.uefi = false;
        let (r_b, _) = dry(&p_bios, &pr_bios);
        let r_b = r_b.unwrap();
        assert!(has_cmd(&r_b, "mkfs.ext4 -F -q -L 'NFUA BOOT' /dev/sda1"));
        assert!(has_cmd(&r_b, "cryptsetup luksFormat --type luks2 --cipher aes-xts-plain64 --key-size 512 --hash sha512 --pbkdf argon2id --batch-mode --key-file - /dev/sda2"));
        assert!(!r_b.files.iter().any(|f| f.contains("60-nfua-luks.cfg")));
        assert!(r_b.log.iter().any(|l| l.contains("\t/boot\text4\tdefaults\t0\t2")));
    }

    #[test]
    fn real_exec_allow_codes_and_sparse_sfdisk_validation() {
        let mut ex = RealExec::default();
        // Accepts code 0 and 1, rejects code 2, and uses stdout fallback when stderr is empty
        assert_eq!(ex.run_allow_codes("sh", &["-c", "echo ok; exit 1"], None, &[0, 1]).unwrap(), (1, "ok\n".into()));
        let err = ex.run_allow_codes("sh", &["-c", "echo fatal-stdout-reason; exit 4"], None, &[0, 1]).unwrap_err();
        assert!(err.contains("fatal-stdout-reason"), "{err}");

        // Verify sparse-image GPT sfdisk -J / --no-act / --append / readback AND 4-primary MBR refusal
        let td = crate::testutil::TempDir::new("sfdisk-real");
        let gpt_img = td.path().join("gpt.img");
        std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(&gpt_img).unwrap().set_len(26 * 1024 * 1024 * 1024).unwrap();
        let gpt_s = format!(
            "label: gpt\nstart=2048, size={}, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7\n",
            25 * 1024 * 1024 * 1024u64 / 512
        );
        ex.run("sfdisk", &[gpt_img.to_str().unwrap()], Some(&gpt_s)).unwrap();
        let before_j = ex.run("sfdisk", &["-J", gpt_img.to_str().unwrap()], None).unwrap();
        let before_tbl = crate::shrink::parse_sfdisk_json(&before_j).unwrap();
        let p1 = before_tbl.partitions[0].node.clone();
        let dump = ex.run("sfdisk", &["-d", gpt_img.to_str().unwrap()], None).unwrap();
        let geom = crate::shrink::compute_shrink_sfdisk_geom(&before_tbl, &p1, 4 * crate::plan::GIB, 20 * crate::plan::GIB).unwrap();
        let noact_s = crate::shrink::build_sfdisk_noact_script(&dump, &p1, &geom).unwrap();
        let noact_out = ex.run("sfdisk", &["--no-act", "--no-reread", gpt_img.to_str().unwrap()], Some(&noact_s)).unwrap();
        crate::shrink::verify_sfdisk_noact_output(&noact_out, before_tbl.partitions.len()).unwrap();

        // Execute atomic table write (shrunk p1 + appended p2 in ONE sfdisk call) on the temp image
        ex.run("sfdisk", &["--no-reread", gpt_img.to_str().unwrap()], Some(&noact_s)).unwrap();
        let after_j = ex.run("sfdisk", &["-J", gpt_img.to_str().unwrap()], None).unwrap();
        let after_tbl = crate::shrink::parse_sfdisk_json(&after_j).unwrap();
        let new_node = crate::shrink::find_new_sfdisk_partition(
            &before_tbl,
            &after_tbl,
            geom.new_start_sector,
            geom.create_sectors,
            Some(2),
        )
        .unwrap();
        assert_eq!(after_tbl.partitions.len(), 2);
        assert!(new_node.ends_with('2'), "{new_node}");

        // 4-primary MBR image: sfdisk --no-act catches silent "All partitions used."
        let mbr_img = td.path().join("mbr4.img");
        std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(&mbr_img).unwrap().set_len(128 * 1024 * 1024).unwrap();
        let mbr_s = "label: dos\nstart=2048, size=40960, type=7\nstart=43008, size=20480, type=83\nstart=63488, size=20480, type=83\nstart=83968, size=20480, type=83\n";
        ex.run("sfdisk", &[mbr_img.to_str().unwrap()], Some(mbr_s)).unwrap();
        let out = ex.run("sfdisk", &["--no-act", "--no-reread", "--append", mbr_img.to_str().unwrap()], Some("size=20480, type=83\n")).unwrap();
        assert!(crate::shrink::verify_sfdisk_noact_output(&out, 4).is_err());
    }

    #[test]
    fn dry_run_language_extras_online_cjk_complex_and_offline() {
        // 1. Japanese online -> apt-get install -y exact packages + /etc/environment.d/65-nfua-ime.conf
        let mut pr_on = live_probe();
        pr_on.online = true;
        let mut p_ja = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p_ja.locale_code = "ja".into();
        p_ja.region = crate::system::region_for_locale("ja").unwrap();
        p_ja.install_lang_extras = true;
        let (r_ja, ev_ja) = dry(&p_ja, &pr_on);
        let r_ja = r_ja.unwrap();
        assert!(ev_ja.last().unwrap().done && ev_ja.last().unwrap().error.is_none());
        assert!(has_cmd(&r_ja, "apt-get update"));
        assert!(has_cmd(
            &r_ja,
            "apt-get install -y fcitx5 fcitx5-mozc fcitx5-frontend-gtk3 fcitx5-frontend-gtk4 fcitx5-frontend-qt6 fonts-noto-cjk"
        ));
        assert!(has_cmd(&r_ja, "apt-get clean"), "apt cache must be cleaned after language extras install");
        assert!(r_ja.files.iter().any(|f| f == "/etc/environment.d/65-nfua-ime.conf"));
        assert!(r_ja.files.iter().any(|f| f == "/etc/skel/.config/environment.d/65-nfua-ime.conf"));
        assert!(r_ja.files.iter().any(|f| f == "/home/anna/.config/environment.d/65-nfua-ime.conf"));
        assert!(r_ja.log.iter().any(|l| l.contains("GTK_IM_MODULE=fcitx") && l.contains("QT_IM_MODULE=fcitx") && l.contains("XMODIFIERS=@im=fcitx")));

        // 2. Complex script (Thai) online -> apt-get install fonts-noto-core fonts-noto-extra, NO 65-nfua-ime.conf
        let mut p_th = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p_th.locale_code = "th".into();
        p_th.region = crate::system::region_for_locale("th").unwrap();
        p_th.install_lang_extras = true;
        let (r_th, _) = dry(&p_th, &pr_on);
        let r_th = r_th.unwrap();
        assert!(has_cmd(&r_th, "apt-get install -y fonts-noto-core fonts-noto-extra"));
        assert!(!r_th.files.iter().any(|f| f.contains("65-nfua-ime.conf")));

        // 3. Japanese offline -> skips apt-get install & does not write 65-nfua-ime.conf
        let mut pr_off = live_probe();
        pr_off.online = false;
        let (r_off, _) = dry(&p_ja, &pr_off);
        let r_off = r_off.unwrap();
        assert!(!has_cmd(&r_off, "fcitx5-mozc"));
        assert!(!r_off.files.iter().any(|f| f.contains("65-nfua-ime.conf")));
        assert!(r_off.log.iter().any(|l| l.contains("offline")));

        // 4. Standard Latin/Cyrillic (uk) -> never queues extras even if online
        let mut p_uk = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p_uk.install_lang_extras = true;
        let (r_uk, _) = dry(&p_uk, &pr_on);
        let r_uk = r_uk.unwrap();
        assert!(!has_cmd(&r_uk, "apt-get install -y fonts-noto"));
        assert!(!r_uk.files.iter().any(|f| f.contains("65-nfua-ime.conf")));
    }

    #[test]
    fn root_mount_check_and_kept_home_symlink_refusal() {
        let td = crate::testutil::TempDir::new("laser3-runner");
        let root = td.path();
        assert!(check_root_mount_empty(root).is_ok());
        std::fs::create_dir(root.join("lost+found")).unwrap();
        assert!(check_root_mount_empty(root).is_ok(), "lost+found is permitted on fresh ext4");
        std::fs::create_dir(root.join("etc")).unwrap();
        assert!(check_root_mount_empty(root).unwrap_err().contains("non-empty root filesystem"));

        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        let home = root.join("home-alice");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, home.join(".config")).unwrap();
        assert!(
            write_user_home_file_safe(&home, ".config/nfua/locale.json", b"{\"locale\":\"en\"}", uid, gid, false).is_err(),
            "symlink directory in kept /home must be refused"
        );
        std::fs::remove_file(home.join(".config")).unwrap();
        write_user_home_file_safe(&home, ".config/nfua/locale.json", b"{\"locale\":\"uk\"}", uid, gid, false).unwrap();
        assert_eq!(std::fs::read_to_string(home.join(".config/nfua/locale.json")).unwrap(), "{\"locale\":\"uk\"}");
        write_user_home_file_safe(&home, ".config/nfua/locale.json", b"{\"locale\":\"en\"}", uid, gid, true).unwrap();
        assert_eq!(std::fs::read_to_string(home.join(".config/nfua/locale.json")).unwrap(), "{\"locale\":\"en\"}");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn fallback_hardware_defaults_purges_vm_guest_agents_on_bare_metal() {
        let pr = live_probe();
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        let (rep, _) = dry(&p, &pr);
        let rep = rep.unwrap();
        assert!(
            rep.commands.iter().any(|c| {
                c.contains("apt-get purge -y --no-download")
                    && c.contains("Dpkg::Options::=--force-unsafe-io")
                    && c.contains("DPkg::Pre-Invoke::=")
                    && c.contains("DPkg::Pre-Install-Pkgs::=")
                    && c.contains("DPkg::Post-Invoke::=")
                    && c.contains("open-vm-tools-desktop open-vm-tools spice-vdagent qemu-guest-agent")
            }),
            "fallback !uses_steps() must purge VM guest agents with fast dpkg opts & suppressed snapshot hooks: {:?}",
            rep.commands
        );
    }

    #[test]
    fn dry_run_rslave_devpts_lc_all_and_real_exec_env() {
        let (r, _) = dry(&plan(TargetMode::EraseDisk { disk: "/dev/sda".into() }), &live_probe());
        let r = r.unwrap();
        let idx = |n: &str| r.commands.iter().position(|c| c.contains(n)).unwrap_or_else(|| panic!("no {n}: {:#?}", r.commands));
        let target_rslave = idx("mount --make-rslave /tmp/nfua-setup-root-test/target");
        let dev_bind = idx("mount --bind /dev /tmp/nfua-setup-root-test/target/dev");
        let dev_rslave = idx("mount --make-rslave /tmp/nfua-setup-root-test/target/dev");
        let devpts = idx("mount -t devpts -o gid=5,mode=620,ptmxmode=0666 devpts /tmp/nfua-setup-root-test/target/dev/pts");
        let udev_bind = idx("mount --bind /run/udev /tmp/nfua-setup-root-test/target/run/udev");
        let udev_rslave = idx("mount --make-rslave /tmp/nfua-setup-root-test/target/run/udev");
        assert!(target_rslave < dev_bind);
        assert!(dev_bind < dev_rslave && dev_rslave < devpts, "devpts must mount AFTER --make-rslave on /dev");
        assert!(udev_bind < udev_rslave, "run/udev must get --make-rslave");
        assert!(!has_cmd(&r, "mount --bind /dev/pts"), "/dev/pts must NOT be bind-mounted from host");
        assert!(
            has_cmd(&r, "env -u LANGUAGE DEBIAN_FRONTEND=noninteractive LC_ALL=C.UTF-8 LANG=C.UTF-8 locale-gen"),
            "chroot must force LC_ALL=C.UTF-8 and unset LANGUAGE"
        );

        let mut ex = RealExec::default();
        let out = ex.run("sh", &["-c", "printf '%s|%s' \"$LC_ALL\" \"${LANGUAGE:-UNSET}\""], None).unwrap();
        assert_eq!(out, "C.UTF-8|UNSET");
    }

    #[test]
    fn dry_run_wipefs_and_home_label_in_manual_mode() {
        let p = plan(TargetMode::Manual {
            root_part: "/dev/nvme0n1p4".into(),
            format_root: true,
            efi_part: Some("/dev/nvme0n1p1".into()),
            format_efi: true,
            home_part: Some("/dev/sda1".into()),
            format_home: true,
        });
        let (r, _) = dry(&p, &live_probe());
        let r = r.unwrap();
        let idx = |n: &str| r.commands.iter().position(|c| c.contains(n)).unwrap_or_else(|| panic!("no {n}: {:#?}", r.commands));
        assert!(idx("wipefs --all --force /dev/nvme0n1p1") < idx("mkfs.vfat -F 32 -n EFI /dev/nvme0n1p1"));
        assert!(idx("wipefs --all --force /dev/nvme0n1p4") < idx("mkfs.btrfs -f -L 'NFUA OS' /dev/nvme0n1p4"));
        assert!(idx("wipefs --all --force /dev/sda1") < idx("mkfs.btrfs -f -L 'NFUA HOME' /dev/sda1"));
    }

    #[test]
    fn grub_install_retries_with_no_nvram_on_failure() {
        struct FailFirstGrubExec {
            commands: Vec<String>,
            failed_once: bool,
        }
        impl Exec for FailFirstGrubExec {
            fn run(&mut self, prog: &str, args: &[&str], _stdin: Option<&str>) -> Result<String, String> {
                let line = cmdline(prog, args);
                self.commands.push(line.clone());
                if line.contains("grub-install") && !line.contains("--no-nvram") && !self.failed_once {
                    self.failed_once = true;
                    return Err("efibootmgr failed: No space left on device".into());
                }
                Ok(String::new())
            }
            fn run_lines(&mut self, prog: &str, args: &[&str], _line: &mut dyn FnMut(&str)) -> Result<(), String> {
                self.commands.push(cmdline(prog, args));
                Ok(())
            }
            fn is_dry(&self) -> bool {
                true
            }
            fn record(&self) -> &[String] {
                &self.commands
            }
        }
        let pr = live_probe();
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        let (tx, _rx) = channel();
        let mut ex = FailFirstGrubExec { commands: Vec::new(), failed_once: false };
        let mut ctx = Ctx {
            plan: &p,
            probe: &pr,
            ex: &mut ex,
            tx,
            target: PathBuf::from(TEST_TARGET),
            step: 0,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: None,
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: false,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        // Standard UEFI install with ESP passes --no-nvram directly (no throwaway "ubuntu" NVRAM write) and omits --recheck.
        let dev_efi = Devices {
            root: "/dev/sda2".into(),
            efi: Some("/dev/sda1".into()),
            disk: "/dev/sda".into(),
            format_root: true,
            format_efi: true,
            ..Default::default()
        };
        boot_loader(&mut ctx, &dev_efi).expect("UEFI grub-install with ESP should pass --no-nvram directly");
        drop(ctx);
        assert!(!ex.failed_once);
        let grub_calls: Vec<&String> = ex.commands.iter().filter(|c| c.contains("grub-install")).collect();
        assert_eq!(grub_calls.len(), 1, "{grub_calls:?}");
        assert!(grub_calls[0].contains("--no-nvram"));
        assert!(!grub_calls[0].contains("--recheck"));

        // Edge case without efi_finish (efi: None): still tries without --no-nvram first and retries with --no-nvram on failure.
        let (tx2, _rx2) = channel();
        let mut ex2 = FailFirstGrubExec { commands: Vec::new(), failed_once: false };
        let mut ctx2 = Ctx {
            plan: &p,
            probe: &pr,
            ex: &mut ex2,
            tx: tx2,
            target: PathBuf::from(TEST_TARGET),
            step: 0,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: None,
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: false,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        let dev_no_efi = Devices {
            root: "/dev/sda2".into(),
            efi: None,
            disk: "/dev/sda".into(),
            format_root: true,
            format_efi: false,
            ..Default::default()
        };
        boot_loader(&mut ctx2, &dev_no_efi).expect("grub-install should succeed via --no-nvram fallback");
        assert!(ctx2.report.log.iter().any(|l| l.contains("--no-nvram")));
        drop(ctx2);
        assert!(ex2.failed_once);
        let grub_calls2: Vec<&String> = ex2.commands.iter().filter(|c| c.contains("grub-install")).collect();
        assert_eq!(grub_calls2.len(), 2, "{grub_calls2:?}");
        assert!(!grub_calls2[0].contains("--no-nvram"));
        assert!(grub_calls2[1].contains("--no-nvram"));
    }

    #[test]
    fn offline_dual_boot_rtc_leaves_hwclock_untouched_and_utc_when_alone() {
        let pr = live_probe();
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });

        // 1. Offline + local-RTC OS present: hwclock MUST NOT be invoked at all
        let (tx, _rx) = channel();
        let mut ex = DryExec::default();
        let mut ctx = Ctx {
            plan: &p,
            probe: &pr,
            ex: &mut ex,
            tx,
            target: PathBuf::from(TEST_TARGET),
            step: 6,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: None,
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: false,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        let win = crate::probe::parse_os_prober("/dev/nvme0n1p1@/efi/Microsoft/Boot/bootmgfw.efi:Windows Boot Manager:Windows:efi\n");
        clock(&mut ctx, &win).unwrap();
        assert!(ctx.report.files.iter().any(|f| f == "/etc/adjtime"));
        drop(ctx);
        assert!(!ex.commands.iter().any(|c| c.starts_with("hwclock ")), "offline dual-boot must never touch RTC: {:?}", ex.commands);

        // 2. No local-RTC OS present: hwclock --systohc --utc IS invoked
        let (tx2, _rx2) = channel();
        let mut ex2 = DryExec::default();
        let mut ctx2 = Ctx {
            plan: &p,
            probe: &pr,
            ex: &mut ex2,
            tx: tx2,
            target: PathBuf::from(TEST_TARGET),
            step: 6,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: None,
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: false,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        clock(&mut ctx2, &[]).unwrap();
        assert!(ex2.commands.iter().any(|c| c == "hwclock --systohc --utc"), "{:?}", ex2.commands);
    }

    #[test]
    fn dry_run_bios_over_2tib_uses_gpt_and_bios_boot() {
        use crate::plan::GIB;
        let mut pr = live_probe();
        pr.uefi = false;
        pr.disks[0].size_bytes = 4 * 1024 * GIB;
        let mut p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        p.uefi = false;
        let (r, ev) = dry(&p, &pr);
        let r = r.unwrap();
        assert!(ev.last().unwrap().done && ev.last().unwrap().error.is_none());
        let tbl = r.log.iter().find(|l| l.starts_with("partition table of /dev/sda:")).unwrap();
        assert!(tbl.contains("label: gpt"), "{tbl}");
        assert!(tbl.contains("size=1MiB"), "{tbl}");
        assert!(tbl.contains(&crate::probe::BIOS_GRUB_PARTTYPE.to_ascii_uppercase()), "{tbl}");
        assert!(has_cmd(&r, "mkfs.btrfs -f -L 'NFUA OS' /dev/sda2"), "p1 is BIOS boot, p2 is root: {:?}", r.commands);
        assert!(!has_cmd(&r, "mkfs.vfat"));
        assert!(has_cmd(&r, "grub-install --target=i386-pc --recheck --force /dev/sda"));

        // Also with LUKS2 on 4 TiB BIOS disk: p1=BIOS boot, p2=/boot, p3=LUKS2 root
        p.encrypt_luks2 = true;
        p.luks_passphrase = "NfuaBios4TiB!".into();
        let (r_luks, _) = dry(&p, &pr);
        let r_luks = r_luks.unwrap();
        assert!(has_cmd(&r_luks, "mkfs.ext4 -F -q -L 'NFUA BOOT' /dev/sda2"));
        assert!(has_cmd(&r_luks, "cryptsetup luksFormat") && has_cmd(&r_luks, "/dev/sda3"));
    }

    #[test]
    fn kept_home_symlink_warns_and_skips_instead_of_aborting() {
        let td = crate::testutil::TempDir::new("kept-home-skip");
        let root = td.path();
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::write(root.join("etc/passwd"), format!("anna:x:{uid}:{gid}:Anna:/home/anna:/bin/bash\n")).unwrap();
        let home = root.join("home/anna");
        let elsewhere = td.path().join("elsewhere");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, home.join(".config")).unwrap();

        let pr = live_probe();
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        let (tx, _rx) = channel();
        let mut ex = RealExec::default();
        let mut ctx = Ctx {
            plan: &p,
            probe: &pr,
            ex: &mut ex,
            tx,
            target: root.to_path_buf(),
            step: 7,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: None,
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: false,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        // Kept /home (home_exists == true): warns & skips symlinked .config without aborting
        write_user_home_files(&mut ctx, "/home/anna", true, false).expect("kept /home symlink must warn & skip");
        assert!(ctx.report.log.iter().any(|l| l.contains("skipping optional config")));
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        // Fresh /home (home_exists == false): still refuses symlinked .config
        assert!(write_user_home_files(&mut ctx, "/home/anna", false, false).is_err());
    }

    #[test]
    fn leftovers_scans_systemd_subdirectories_recursively() {
        let t = crate::testutil::TempDir::new("leftovers-systemd-rec");
        let r = t.path();
        let wants = r.join("etc/systemd/system/multi-user.target.wants");
        std::fs::create_dir_all(&wants).unwrap();
        std::os::unix::fs::symlink("/usr/lib/systemd/system/nvidia-persistenced.service", wants.join("nvidia-persistenced.service")).unwrap();
        let found = nvidia_leftovers(r);
        assert!(
            found.contains(&"/etc/systemd/system/multi-user.target.wants/nvidia-persistenced.service".to_string()),
            "{found:?}"
        );
    }

    #[test]
    fn early_refused_plan_never_emits_negative_zero_percent() {
        let pr = live_probe();
        let mut p = plan(TargetMode::EraseDisk { disk: "/dev/nonexistent".into() });
        p.account.username = "root".into();
        let (tx, rx) = channel();
        let opts = RunOptions { dry_run: true, target_dir: PathBuf::from("/tmp/nfua-setup-root-neg0/target"), ..Default::default() };
        assert!(run_install_with(&p, &pr, &opts, tx).is_err());
        let evs: Vec<ProgressEvent> = rx.iter().collect();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].percent, 0.0);
        assert!(!evs[0].percent.is_sign_negative(), "percent must never be -0.0");
        assert_eq!(format!("{:5.1}%", evs[0].percent), "  0.0%");
    }

    #[test]
    fn dry_run_chmods_new_user_home_to_0700() {
        let pr = live_probe();
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        let (tx, _rx) = channel();
        let opts = RunOptions { dry_run: true, target_dir: PathBuf::from("/tmp/nfua-setup-root-chmod/target"), ..Default::default() };
        let r = run_install_with(&p, &pr, &opts, tx).unwrap();
        assert!(
            r.commands.iter().any(|c| c.contains("chmod 0700 /home/anna")),
            "expected chmod 0700 /home/anna in commands: {:?}",
            r.commands
        );
    }

    #[test]
    fn close_luks_retries_and_falls_back_to_deferred_when_mounts_clean() {
        // 1. Succeeds on 3rd attempt -> 2 settles, no --deferred.
        let mut calls = Vec::new();
        let mut settles = 0usize;
        let used_deferred = close_luks_with_retries(
            "cryptroot",
            true,
            8,
            |args| {
                calls.push(args.join(" "));
                if calls.len() < 3 { Err("busy".into()) } else { Ok(()) }
            },
            || settles += 1,
        )
        .unwrap();
        assert!(!used_deferred);
        assert_eq!(calls.len(), 3);
        assert_eq!(settles, 2);

        // 2. Busy across all 8 attempts, mounts_clean=true -> falls back to --deferred and succeeds.
        let mut calls = Vec::new();
        let mut settles = 0usize;
        let used_deferred = close_luks_with_retries(
            "cryptroot",
            true,
            8,
            |args| {
                calls.push(args.join(" "));
                if args.contains(&"--deferred") { Ok(()) } else { Err("Device cryptroot is still in use.".into()) }
            },
            || settles += 1,
        )
        .unwrap();
        assert!(used_deferred);
        assert_eq!(calls.len(), 9);
        assert_eq!(settles, 7);
        assert_eq!(calls.last().unwrap(), "close --deferred cryptroot");

        // 3. Both retries and --deferred fail -> returns error.
        let err = close_luks_with_retries(
            "cryptroot",
            true,
            3,
            |_| Err("still busy".into()),
            || {},
        )
        .unwrap_err();
        assert!(err.contains("deferred close also failed"), "{err}");

        // 4. mounts_clean=false -> must NOT fall back to --deferred.
        let mut saw_deferred = false;
        let err = close_luks_with_retries(
            "cryptroot",
            false,
            2,
            |args| {
                if args.contains(&"--deferred") {
                    saw_deferred = true;
                }
                Err("busy".into())
            },
            || {},
        )
        .unwrap_err();
        assert!(!saw_deferred);
        assert_eq!(err, "busy");
    }

    #[test]
    fn keep_home_defers_mount_until_after_unsquashfs_and_userdel_and_preserves_files() {
        // 1. Dry-run ordering: unsquashfs runs BEFORE preserved /home is mounted, and preserved /home
        //    is mounted right before useradd.
        let p = plan(TargetMode::Manual {
            root_part: "/dev/nvme0n1p4".into(),
            format_root: true,
            efi_part: Some("/dev/nvme0n1p1".into()),
            format_efi: false,
            home_part: Some("/dev/sda1".into()),
            format_home: false,
        });
        let (r, _) = dry(&p, &live_probe());
        let r = r.unwrap();
        let idx = |n: &str| r.commands.iter().position(|c| c.contains(n)).unwrap_or_else(|| panic!("no {n}: {:#?}", r.commands));
        let unsq = idx("unsquashfs ");
        let mnt_home = idx("mount -o noatime /dev/sda1 /tmp/nfua-setup-root-test/target/home");
        let useradd = idx("useradd ");
        assert!(unsq < mnt_home, "preserved /home must NOT be mounted during unsquashfs: {unsq} vs {mnt_home}");
        assert!(mnt_home < useradd, "preserved /home must mount before useradd: {mnt_home} vs {useradd}");

        // 2. Non-dry fake exec: live user `nfua` is removed BEFORE mounting preserved /home,
        //    existing files in kept /home/anna are NOT overwritten, and missing skel files ARE copied.
        struct FakeHomeExec {
            commands: Vec<String>,
        }
        impl Exec for FakeHomeExec {
            fn run(&mut self, prog: &str, args: &[&str], _stdin: Option<&str>) -> Result<String, String> {
                self.commands.push(cmdline(prog, args));
                Ok(String::new())
            }
            fn run_lines(&mut self, prog: &str, args: &[&str], _line: &mut dyn FnMut(&str)) -> Result<(), String> {
                self.commands.push(cmdline(prog, args));
                Ok(())
            }
            fn is_dry(&self) -> bool {
                false
            }
            fn record(&self) -> &[String] {
                &self.commands
            }
        }
        let td = crate::testutil::TempDir::new("keep-home-order");
        let root = td.path();
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        std::fs::create_dir_all(root.join("etc/skel/.config/nfua")).unwrap();
        std::fs::write(root.join("etc/skel/.bashrc"), "# skel bashrc\n").unwrap();
        std::fs::write(root.join("etc/skel/.profile"), "# skel profile\n").unwrap();
        std::fs::write(
            root.join("etc/passwd"),
            format!("nfua:x:999:999:Live:/home/nfua:/bin/bash\nanna:x:{uid}:{gid}:Anna:/home/anna:/bin/bash\n"),
        )
        .unwrap();
        std::fs::write(root.join("etc/group"), "sudo:x:27:\nsambashare:x:100:\nsystemd-journal:x:101:\n").unwrap();
        // Existing user home with custom .bashrc and custom keyboard.json
        std::fs::create_dir_all(root.join("home/anna/.config/nfua/session")).unwrap();
        std::fs::write(root.join("home/anna/.bashrc"), "# my precious user bashrc\n").unwrap();
        std::fs::write(root.join("home/anna/.config/nfua/session/keyboard.json"), "{\"custom\":true}\n").unwrap();

        let pr = live_probe();
        let (tx, _rx) = channel();
        let mut ex = FakeHomeExec { commands: Vec::new() };
        let mut g = MountGuard::new(true);
        let mut ctx = Ctx {
            plan: &p,
            probe: &pr,
            ex: &mut ex,
            tx,
            target: root.to_path_buf(),
            step: 7,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: None,
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: false,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        let dev = Devices {
            root: "/dev/nvme0n1p4".into(),
            home: Some("/dev/sda1".into()),
            format_home: false,
            ..Default::default()
        };
        create_user(&mut ctx, &mut g, &dev).unwrap();
        let cmds = ex.commands.clone();
        let userdel_idx = cmds.iter().position(|c| c.contains("userdel --remove nfua")).unwrap();
        let mount_idx = cmds.iter().position(|c| c.contains("mount -o noatime /dev/sda1")).unwrap();
        let useradd_idx = cmds.iter().position(|c| c.contains("useradd --no-create-home")).unwrap();
        assert!(userdel_idx < mount_idx, "userdel --remove MUST run before mounting kept /home: {cmds:?}");
        assert!(mount_idx < useradd_idx, "kept /home MUST mount before useradd: {cmds:?}");
        // Existing user files preserved untouched; missing skeleton file (.profile) copied!
        assert_eq!(std::fs::read_to_string(root.join("home/anna/.bashrc")).unwrap(), "# my precious user bashrc\n");
        assert_eq!(
            std::fs::read_to_string(root.join("home/anna/.config/nfua/session/keyboard.json")).unwrap(),
            "{\"custom\":true}\n"
        );
        assert_eq!(std::fs::read_to_string(root.join("home/anna/.profile")).unwrap(), "# skel profile\n");
    }

    #[test]
    fn uefi_no_nvram_requires_verified_nvram_or_ours_fallback_and_existing_loader() {
        struct FakeUefiExec {
            commands: Vec<String>,
            nvram_write_fails: bool,
            nvram_listing: String,
        }
        impl Exec for FakeUefiExec {
            fn run(&mut self, prog: &str, args: &[&str], _stdin: Option<&str>) -> Result<String, String> {
                let line = cmdline(prog, args);
                self.commands.push(line.clone());
                if prog == "chroot" && line.contains("grub-install") && !line.contains("--no-nvram") {
                    return Err("efibootmgr: NVRAM locked".into());
                }
                if prog == "blkid" && args.contains(&"PARTUUID") {
                    return Ok("2222bbbb-0000-0000-0000-000000000000\n".into());
                }
                if prog == "sha256sum" {
                    return Ok("deadbeef  BOOTX64.EFI\n".into());
                }
                if prog == "efibootmgr" && args.contains(&"-c") {
                    if self.nvram_write_fails {
                        return Err("Could not prepare Boot variable: Read-only file system".into());
                    }
                    return Ok(String::new());
                }
                if prog == "efibootmgr" && args.contains(&"-v") {
                    return Ok(self.nvram_listing.clone());
                }
                Ok(String::new())
            }
            fn run_lines(&mut self, prog: &str, args: &[&str], _line: &mut dyn FnMut(&str)) -> Result<(), String> {
                self.commands.push(cmdline(prog, args));
                Ok(())
            }
            fn is_dry(&self) -> bool {
                false
            }
            fn record(&self) -> &[String] {
                &self.commands
            }
        }

        let pr = live_probe();
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        let dev = Devices {
            root: "/dev/sda2".into(),
            efi: Some("/dev/sda1".into()),
            disk: "/dev/sda".into(),
            format_root: true,
            format_efi: false,
            ..Default::default()
        };

        // Case 1: --no-nvram + efibootmgr fails + foreign EFI/BOOT/BOOTX64.EFI -> MUST FAIL with boot-setup error
        let td1 = crate::testutil::TempDir::new("uefi-fail-foreign");
        std::fs::create_dir_all(td1.path().join("boot/efi/EFI/ubuntu")).unwrap();
        std::fs::write(td1.path().join("boot/efi/EFI/ubuntu/shimx64.efi"), b"SHIM").unwrap();
        std::fs::write(td1.path().join("boot/efi/EFI/ubuntu/grubx64.efi"), b"GRUB").unwrap();
        std::fs::create_dir_all(td1.path().join("boot/efi/EFI/BOOT")).unwrap();
        std::fs::write(td1.path().join("boot/efi/EFI/BOOT/BOOTX64.EFI"), b"FOREIGN").unwrap();
        let (tx, _rx) = channel();
        let mut ex1 = FakeUefiExec { commands: Vec::new(), nvram_write_fails: true, nvram_listing: String::new() };
        let mut ctx1 = Ctx {
            plan: &p, probe: &pr, ex: &mut ex1, tx, target: td1.path().to_path_buf(),
            step: 10, report: RunReport::default(), delay: Duration::ZERO, steps: None,
            esp_preflight: PreflightEspState::NotChecked, quiet_stdout: false, cancel: None, os_prober_confirmed_empty: false,
        };
        let err = boot_loader(&mut ctx1, &dev).unwrap_err();
        assert!(err.contains("UEFI boot setup failed"), "{err}");

        // Case 2: --no-nvram + efibootmgr fails + FREE EFI/BOOT/BOOTX64.EFI -> installs fallback & succeeds
        let td2 = crate::testutil::TempDir::new("uefi-ok-fallback");
        std::fs::create_dir_all(td2.path().join("boot/efi/EFI/ubuntu")).unwrap();
        std::fs::write(td2.path().join("boot/efi/EFI/ubuntu/shimx64.efi"), b"SHIM").unwrap();
        std::fs::write(td2.path().join("boot/efi/EFI/ubuntu/grubx64.efi"), b"GRUB").unwrap();
        let (tx, _rx) = channel();
        let mut ex2 = FakeUefiExec { commands: Vec::new(), nvram_write_fails: true, nvram_listing: String::new() };
        let mut ctx2 = Ctx {
            plan: &p, probe: &pr, ex: &mut ex2, tx, target: td2.path().to_path_buf(),
            step: 10, report: RunReport::default(), delay: Duration::ZERO, steps: None,
            esp_preflight: PreflightEspState::NotChecked, quiet_stdout: false, cancel: None, os_prober_confirmed_empty: false,
        };
        boot_loader(&mut ctx2, &dev).expect("free fallback should allow --no-nvram install to succeed");
        assert!(td2.path().join("boot/efi/EFI/BOOT/BOOTX64.EFI").is_file());
        assert!(td2.path().join("boot/efi/EFI/BOOT/nfua-os-fallback.sha256").is_file());

        // Case 3: Missing shimx64.efi & grubx64.efi -> MUST FAIL
        let td3 = crate::testutil::TempDir::new("uefi-fail-noloader");
        std::fs::create_dir_all(td3.path().join("boot/efi/EFI/ubuntu")).unwrap();
        let (tx, _rx) = channel();
        let mut ex3 = FakeUefiExec { commands: Vec::new(), nvram_write_fails: false, nvram_listing: String::new() };
        let mut ctx3 = Ctx {
            plan: &p, probe: &pr, ex: &mut ex3, tx, target: td3.path().to_path_buf(),
            step: 10, report: RunReport::default(), delay: Duration::ZERO, steps: None,
            esp_preflight: PreflightEspState::NotChecked, quiet_stdout: false, cancel: None, os_prober_confirmed_empty: false,
        };
        let err3 = boot_loader(&mut ctx3, &dev).unwrap_err();
        assert!(err3.contains("neither shimx64.efi nor grubx64.efi"), "{err3}");

        // Case 4: --no-nvram + foreign fallback + efibootmgr -c succeeds and verified in efibootmgr -v -> succeeds
        let (tx, _rx) = channel();
        let mut ex4 = FakeUefiExec {
            commands: Vec::new(),
            nvram_write_fails: false,
            nvram_listing: "Boot0001* NFUA OS\tHD(1,GPT,2222bbbb-0000-0000-0000-000000000000,0x800,0x100000)/File(\\EFI\\ubuntu\\shimx64.efi)\n".into(),
        };
        let mut ctx4 = Ctx {
            plan: &p, probe: &pr, ex: &mut ex4, tx, target: td1.path().to_path_buf(),
            step: 10, report: RunReport::default(), delay: Duration::ZERO, steps: None,
            esp_preflight: PreflightEspState::NotChecked, quiet_stdout: false, cancel: None, os_prober_confirmed_empty: false,
        };
        boot_loader(&mut ctx4, &dev).expect("verified NVRAM entry should succeed even with foreign fallback");
    }

    #[test]
    fn real_exec_broken_pipe_reaps_and_surfaces_stderr_and_watchdog_kills_stderr_grandchild() {
        // 1. Child exits immediately with stderr while fed 1 MiB on stdin -> BrokenPipe ignored,
        //    child reaped (no zombie), and real stderr is surfaced.
        let mut ex = RealExec::default();
        let big_stdin = "x".repeat(1024 * 1024);
        let err = ex
            .run_allow_codes("sh", &["-c", "echo actual-child-error >&2; exit 7"], Some(&big_stdin), &[0])
            .unwrap_err();
        assert!(err.contains("actual-child-error"), "must surface child stderr, not BrokenPipe: {err}");
        assert!(!err.contains("Broken pipe"), "{err}");

        // 2. Grandchild keeps stderr open after direct child exits -> watchdog stays active and kills PGID!
        let start = Instant::now();
        let r = ex.run_lines_timeout(
            "sh",
            &["-c", "(sleep 30) & echo parent-done"],
            Duration::from_millis(350),
            &mut |_| {},
        );
        assert!(r.unwrap_err().contains("did not finish within"));
        assert!(start.elapsed() < Duration::from_secs(5), "watchdog must kill grandchild holding pipes");
    }

    #[test]
    fn verify_kernel_partition_matches_catches_stale_geometry_and_parent() {
        let td = crate::testutil::TempDir::new("kern-part-verify");
        let sys = td.path().join("sys");
        let dev = td.path().join("dev");
        let part_dir = sys.join("devices/pci0/block/sda/sda2");
        std::fs::create_dir_all(&part_dir).unwrap();
        std::fs::create_dir_all(sys.join("class/block")).unwrap();
        std::fs::create_dir_all(&dev).unwrap();
        std::os::unix::fs::symlink(&part_dir, sys.join("class/block/sda2")).unwrap();
        std::fs::write(dev.join("sda2"), "").unwrap();
        std::fs::write(part_dir.join("partition"), "2\n").unwrap();
        std::fs::write(part_dir.join("start"), "1050624\n").unwrap();
        std::fs::write(part_dir.join("size"), "41943040\n").unwrap();

        let ok_part = crate::shrink::SfdiskPart {
            node: "/dev/sda2".into(),
            start: 1_050_624,
            size: 41_943_040,
            parttype: LINUX_PARTTYPE.into(),
        };
        assert!(verify_kernel_partition_matches(&sys, &dev, "/dev/sda", &ok_part, 512).is_ok());

        // Stale kernel start sector -> rejected
        let mut stale_start = ok_part.clone();
        stale_start.start = 2_000_000;
        assert!(verify_kernel_partition_matches(&sys, &dev, "/dev/sda", &stale_start, 512).unwrap_err().contains("Stale kernel partition geometry"));

        // Wrong parent disk -> rejected
        assert!(verify_kernel_partition_matches(&sys, &dev, "/dev/sdb", &ok_part, 512).unwrap_err().contains("parent disk"));

        // 4096-byte logical sector scaling (sfdisk sectors * 8 == kernel 512-byte sectors)
        let part_4k = crate::shrink::SfdiskPart {
            node: "/dev/sda2".into(),
            start: 1_050_624 / 8,
            size: 41_943_040 / 8,
            parttype: LINUX_PARTTYPE.into(),
        };
        assert!(verify_kernel_partition_matches(&sys, &dev, "/dev/sda", &part_4k, 4096).is_ok());
    }

    #[test]
    fn shared_esp_preflight_ownership_carried_across_root_uuid_change() {
        struct FakeBlkidExec {
            commands: Vec<String>,
            root_uuid: String,
        }
        impl Exec for FakeBlkidExec {
            fn run(&mut self, prog: &str, args: &[&str], _stdin: Option<&str>) -> Result<String, String> {
                self.commands.push(cmdline(prog, args));
                if prog == "blkid" && args.contains(&"UUID") {
                    return Ok(format!("{}\n", self.root_uuid));
                }
                Ok(String::new())
            }
            fn run_lines(&mut self, prog: &str, args: &[&str], _line: &mut dyn FnMut(&str)) -> Result<(), String> {
                self.commands.push(cmdline(prog, args));
                Ok(())
            }
            fn is_dry(&self) -> bool {
                false
            }
            fn record(&self) -> &[String] {
                &self.commands
            }
        }
        let td = crate::testutil::TempDir::new("esp-preflight-carry");
        let esp = td.path().join("boot/efi");
        std::fs::create_dir_all(esp.join("EFI/ubuntu")).unwrap();
        let old_uuid = "11111111-2222-3333-4444-555555555555";
        std::fs::write(
            esp.join("EFI/ubuntu/grub.cfg"),
            format!("search.fs_uuid {old_uuid} root hd0,gpt4\n"),
        )
        .unwrap();

        let pr = live_probe();
        let mut p = plan(TargetMode::ReplacePartition {
            root_part: "/dev/nvme0n1p4".into(),
            efi_part: Some("/dev/nvme0n1p1".into()),
        });
        p.continue_on_shared_esp = false;

        let (tx, _rx) = channel();
        let mut ex = FakeBlkidExec { commands: Vec::new(), root_uuid: old_uuid.into() };
        let mut ctx = Ctx {
            plan: &p, probe: &pr, ex: &mut ex, tx, target: td.path().to_path_buf(),
            step: 0, report: RunReport::default(), delay: Duration::ZERO, steps: None,
            esp_preflight: PreflightEspState::NotChecked, quiet_stdout: false, cancel: None, os_prober_confirmed_empty: false,
        };
        // Pre-format inspection sees our own root UUID -> OwnedOrEmpty
        let (owner, stub_ids) = inspect_shared_esp(&mut ctx, &esp, Some("/dev/nvme0n1p4"));
        assert!(owner.is_none());
        assert_eq!(stub_ids, vec![old_uuid.to_string()]);
        ctx.esp_preflight = PreflightEspState::OwnedOrEmpty { stub_ids };
        drop(ctx);

        // Simulate mkfs changing root partition's UUID to a brand new UUID
        ex.root_uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into();
        let (tx2, _rx2) = channel();
        let mut ctx2 = Ctx {
            plan: &p, probe: &pr, ex: &mut ex, tx: tx2, target: td.path().to_path_buf(),
            step: 4, report: RunReport::default(), delay: Duration::ZERO, steps: None,
            esp_preflight: PreflightEspState::OwnedOrEmpty { stub_ids: vec![old_uuid.into()] },
            quiet_stdout: false, cancel: None, os_prober_confirmed_empty: false,
        };
        let dev = Devices { root: "/dev/nvme0n1p4".into(), efi: Some("/dev/nvme0n1p1".into()), format_efi: false, ..Default::default() };
        // Post-format esp_check MUST NOT falsely abort even though root's UUID changed!
        esp_check(&mut ctx2, &dev).expect("preflight ownership must prevent post-format false foreign abort");
    }

    #[test]
    fn mount_guard_retains_failed_unmounts_until_retry_succeeds() {
        struct FlakyUmountExec {
            commands: Vec<String>,
            fail_target: Option<String>,
        }
        impl Exec for FlakyUmountExec {
            fn run(&mut self, prog: &str, args: &[&str], _stdin: Option<&str>) -> Result<String, String> {
                self.commands.push(cmdline(prog, args));
                if prog == "umount" && self.fail_target.as_deref() == args.first().copied() {
                    return Err("target is busy".into());
                }
                Ok(String::new())
            }
            fn run_lines(&mut self, prog: &str, args: &[&str], _line: &mut dyn FnMut(&str)) -> Result<(), String> {
                self.commands.push(cmdline(prog, args));
                Ok(())
            }
            fn is_dry(&self) -> bool {
                true
            }
            fn record(&self) -> &[String] {
                &self.commands
            }
        }
        let mut ex = FlakyUmountExec { commands: Vec::new(), fail_target: Some("/t/home".into()) };
        let mut g = MountGuard::new(true);
        for d in ["/t", "/t/home", "/t/proc"] {
            g.mount(&mut ex, &["--bind"], "x", Path::new(d)).unwrap();
        }
        // unmount_from(/t/home) unmounts /t/proc cleanly, fails on /t/home -> retains /t/home!
        assert!(g.unmount_from(Path::new("/t/home"), &mut ex).is_err());
        assert_eq!(g.mounted(), [PathBuf::from("/t"), PathBuf::from("/t/home")]);

        // release() fails on /t/home, unmounts /t, retains /t/home for retry!
        let errs = g.release(Some(&mut ex));
        assert_eq!(errs.len(), 1);
        assert_eq!(g.mounted(), [PathBuf::from("/t/home")]);

        // Once no longer busy, retry succeeds and removes /t/home!
        ex.fail_target = None;
        assert!(g.release(Some(&mut ex)).is_empty());
        assert!(g.mounted().is_empty());
    }

    #[test]
    fn cooperative_cancel_aborts_install_cleanly() {
        let pr = live_probe();
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (tx, rx) = channel();
        let opts = RunOptions {
            dry_run: true,
            target_dir: PathBuf::from(TEST_TARGET),
            cancel: Some(cancel),
            ..Default::default()
        };
        let err = run_install_with(&p, &pr, &opts, tx).unwrap_err();
        assert!(err.contains("cancelled"), "{err}");
        let last = rx.into_iter().last().unwrap();
        assert!(last.done && last.error.is_some());
    }

    #[test]
    fn o1_o6_parallel_mkinitramfs_tmpfs_hooks_and_concurrent_grub_install() {
        use std::os::unix::fs::PermissionsExt as _;

        struct BatchInspectExec {
            commands: Vec<String>,
            root: PathBuf,
            saw_parallel: Vec<bool>,
            batch_sizes: Vec<usize>,
            tmpdir_existed_during_batch: bool,
        }
        impl Exec for BatchInspectExec {
            fn run(&mut self, prog: &str, args: &[&str], _stdin: Option<&str>) -> Result<String, String> {
                self.commands.push(cmdline(prog, args));
                if prog == "blkid" && args.contains(&"PARTUUID") {
                    return Ok("2222bbbb-0000-0000-0000-000000000000\n".into());
                }
                if prog == "sha256sum" {
                    return Ok("deadbeef  BOOTX64.EFI\n".into());
                }
                if prog == "efibootmgr" && args.contains(&"-v") {
                    return Ok("Boot0001* NFUA OS\tHD(1,GPT,2222bbbb-0000-0000-0000-000000000000,0x800,0x100000)/File(\\EFI\\ubuntu\\shimx64.efi)\n".into());
                }
                Ok(String::new())
            }
            fn run_lines(&mut self, prog: &str, args: &[&str], _line: &mut dyn FnMut(&str)) -> Result<(), String> {
                self.commands.push(cmdline(prog, args));
                Ok(())
            }
            fn run_batch(&mut self, cmds: &[(String, Vec<String>)], parallel: bool) -> Vec<Result<String, String>> {
                self.saw_parallel.push(parallel);
                self.batch_sizes.push(cmds.len());
                self.tmpdir_existed_during_batch = self.root.join("run/nfua-mkinitramfs").is_dir();
                cmds.iter()
                    .map(|(prog, args)| {
                        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                        let line = cmdline(prog, &refs);
                        self.commands.push(line.clone());
                        if let Some(pos) = args.iter().position(|a| a == "-o") {
                            if let Some(out_rel) = args.get(pos + 1) {
                                let p = self.root.join(out_rel.trim_start_matches('/'));
                                std::fs::write(&p, b"INITRD-DATA").unwrap();
                            }
                        }
                        Ok(String::new())
                    })
                    .collect()
            }
            fn is_dry(&self) -> bool {
                false
            }
            fn record(&self) -> &[String] {
                &self.commands
            }
        }

        let td = crate::testutil::TempDir::new("o1-o6-parallel");
        let root = td.path();
        std::fs::create_dir_all(root.join("boot/efi/EFI/ubuntu")).unwrap();
        std::fs::write(root.join("boot/vmlinuz-7.3.8-nfua4"), b"kern1").unwrap();
        std::fs::write(root.join("boot/vmlinuz-7.0.0-48-generic"), b"kern2").unwrap();
        std::fs::write(root.join("boot/vmlinuz-7.0.0-48-generic.old"), b"ignored").unwrap();
        std::fs::write(root.join("boot/efi/EFI/ubuntu/shimx64.efi"), b"SHIM").unwrap();
        std::fs::write(root.join("boot/efi/EFI/ubuntu/grubx64.efi"), b"GRUB").unwrap();
        std::fs::create_dir_all(root.join("etc/nfua")).unwrap();
        std::fs::write(root.join("etc/nfua/boot.toml"), "mode = \"grub-lean\"\n").unwrap();
        std::fs::create_dir_all(root.join("etc/initramfs/post-update.d")).unwrap();
        assert_eq!(enumerate_boot_kernels(root), ["7.0.0-48-generic", "7.3.8-nfua4"]);
        assert!(should_parallelize_mkinitramfs(2, 16.0));
        assert!(!should_parallelize_mkinitramfs(2, 2.0));
        assert!(!should_parallelize_mkinitramfs(1, 16.0));

        // 16 GiB host: parallel=true, batch has 2 mkinitramfs + 1 grub-install concurrently!
        let pr = live_probe();
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        let dev = Devices {
            root: "/dev/sda2".into(),
            efi: Some("/dev/sda1".into()),
            disk: "/dev/sda".into(),
            format_root: true,
            format_efi: true,
            ..Default::default()
        };
        let (tx, _rx) = channel();
        let mut ex = BatchInspectExec {
            commands: Vec::new(),
            root: root.to_path_buf(),
            saw_parallel: Vec::new(),
            batch_sizes: Vec::new(),
            tmpdir_existed_during_batch: false,
        };
        let mut ctx = Ctx {
            plan: &p,
            probe: &pr,
            ex: &mut ex,
            tx,
            target: root.to_path_buf(),
            step: 10,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: None,
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: false,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        boot_loader(&mut ctx, &dev).unwrap();
        drop(ctx);
        assert_eq!(ex.saw_parallel, vec![true]);
        assert_eq!(ex.batch_sizes, vec![3], "2 mkinitramfs + 1 grub-install in one concurrent batch");
        assert!(ex.tmpdir_existed_during_batch, "/run/nfua-mkinitramfs must exist during mkinitramfs");
        assert!(!root.join("run/nfua-mkinitramfs").exists(), "/run/nfua-mkinitramfs must be cleaned up after");
        for ver in ["7.0.0-48-generic", "7.3.8-nfua4"] {
            let final_p = root.join(format!("boot/initrd.img-{ver}"));
            assert!(final_p.is_file(), "atomic rename must produce {}", final_p.display());
            assert!(!root.join(format!("boot/initrd.img-{ver}.new")).exists(), ".new must be renamed away");
            assert_eq!(std::fs::metadata(&final_p).unwrap().permissions().mode() & 0o777, 0o600);
            assert!(
                ex.commands.iter().any(|c| c.contains("TMPDIR=/run/nfua-mkinitramfs mkinitramfs -o") && c.contains(ver)),
                "missing tmpfs mkinitramfs for {ver}: {:?}",
                ex.commands
            );
            assert!(
                ex.commands.iter().any(|c| c.contains("run-parts --arg") && c.contains(&format!("/boot/initrd.img-{ver}")) && c.contains("/etc/initramfs/post-update.d")),
                "missing post-update.d hook for {ver}: {:?}",
                ex.commands
            );
        }
        assert!(
            ex.commands.iter().any(|c| c.contains("grub-install --target=x86_64-efi") && c.contains("--no-nvram") && !c.contains("--recheck")),
            "UEFI grub-install must omit --recheck and pass --no-nvram: {:?}",
            ex.commands
        );

        // Low-RAM (< 2.5 GiB) host: falls back to sequential (parallel=false)
        let mut pr_low = live_probe();
        pr_low.ram_gb = 2.0;
        let (tx2, _rx2) = channel();
        let mut ex2 = BatchInspectExec {
            commands: Vec::new(),
            root: root.to_path_buf(),
            saw_parallel: Vec::new(),
            batch_sizes: Vec::new(),
            tmpdir_existed_during_batch: false,
        };
        let mut ctx2 = Ctx {
            plan: &p,
            probe: &pr_low,
            ex: &mut ex2,
            tx: tx2,
            target: root.to_path_buf(),
            step: 10,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: None,
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: false,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        boot_loader(&mut ctx2, &dev).unwrap();
        drop(ctx2);
        assert_eq!(ex2.saw_parallel, vec![false], "< 2.5 GiB RAM must fall back to sequential");

        // RealExec::run_batch genuinely executes commands in parallel and preserves result ordering.
        let mut real = RealExec::default();
        let cmds = vec![
            ("sh".into(), vec!["-c".into(), "sleep 0.15; echo first".into()]),
            ("sh".into(), vec!["-c".into(), "sleep 0.15; echo second".into()]),
        ];
        let t0 = Instant::now();
        let res = real.run_batch(&cmds, true);
        let elapsed = t0.elapsed();
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].as_deref(), Ok("first\n"));
        assert_eq!(res[1].as_deref(), Ok("second\n"));
        assert!(elapsed < Duration::from_millis(280), "expected parallel overlap (<280ms), took {elapsed:?}");
    }

    #[test]
    fn o1_purge_bind_masks_update_initramfs_and_unmounts_on_error() {
        struct FailPurgeExec {
            commands: Vec<String>,
        }
        impl Exec for FailPurgeExec {
            fn run(&mut self, prog: &str, args: &[&str], _stdin: Option<&str>) -> Result<String, String> {
                let line = cmdline(prog, args);
                self.commands.push(line.clone());
                if prog == "chroot" && line.contains("apt-get purge") {
                    return Err("simulated dpkg failure".into());
                }
                Ok(String::new())
            }
            fn run_lines(&mut self, prog: &str, args: &[&str], _line: &mut dyn FnMut(&str)) -> Result<(), String> {
                self.commands.push(cmdline(prog, args));
                Ok(())
            }
            fn is_dry(&self) -> bool {
                false
            }
            fn record(&self) -> &[String] {
                &self.commands
            }
        }
        let td = crate::testutil::TempDir::new("o1-mask-guard");
        let root = td.path();
        std::fs::create_dir_all(root.join("usr/sbin")).unwrap();
        std::fs::write(root.join("usr/sbin/update-initramfs"), "#!/bin/sh\n").unwrap();
        let pr = live_probe();
        let p = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        let (tx, _rx) = channel();
        let mut ex = FailPurgeExec { commands: Vec::new() };
        let mut ctx = Ctx {
            plan: &p,
            probe: &pr,
            ex: &mut ex,
            tx,
            target: root.to_path_buf(),
            step: 8,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: None,
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: false,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        let err = chroot_apt_purge_fast(&mut ctx, &["casper"]).unwrap_err();
        assert!(err.contains("simulated dpkg failure"));
        drop(ctx);
        let ui = root.join("usr/sbin/update-initramfs").display().to_string();
        let m_idx = ex.commands.iter().position(|c| c == &format!("mount --bind /bin/true {ui}")).expect("bind mount");
        let p_idx = ex.commands.iter().position(|c| {
            c.contains("apt-get purge -y --no-download")
                && c.contains("--force-unsafe-io")
                && c.contains("DPkg::Pre-Invoke::=")
                && c.contains("DPkg::Pre-Install-Pkgs::=")
                && c.contains("DPkg::Post-Invoke::=")
        }).expect("fast purge");
        let u_idx = ex.commands.iter().position(|c| c == &format!("umount {ui}")).expect("guaranteed unmount");
        assert!(m_idx < p_idx && p_idx < u_idx, "{:?}", ex.commands);
    }

    #[test]
    fn o2_o3_o4_deferred_restore_json_prebuilt_locale_skip_and_single_disk_os_prober_skip() {
        struct RecordingExec {
            commands: Vec<String>,
            step_envs: Vec<(String, Vec<(String, String)>)>,
            dropin_seen_during_update_grub: bool,
            root: PathBuf,
        }
        impl Exec for RecordingExec {
            fn run(&mut self, prog: &str, args: &[&str], _stdin: Option<&str>) -> Result<String, String> {
                let line = cmdline(prog, args);
                self.commands.push(line.clone());
                if prog == "blkid" && args.contains(&"UUID") {
                    return Ok("11111111-2222-4000-8000-00000000aaaa\n".into());
                }
                if prog == "blkid" && args.contains(&"PARTUUID") {
                    return Ok("2222bbbb-0000-0000-0000-000000000000\n".into());
                }
                if prog == "sha256sum" {
                    return Ok("deadbeef  BOOTX64.EFI\n".into());
                }
                if prog == "efibootmgr" && args.contains(&"-v") {
                    return Ok("Boot0001* NFUA OS\tHD(1,GPT,2222bbbb-0000-0000-0000-000000000000,0x800,0x100000)/File(\\EFI\\ubuntu\\shimx64.efi)\n".into());
                }
                if prog == "chroot" && line.contains("update-grub") {
                    self.dropin_seen_during_update_grub =
                        self.root.join("etc/default/grub.d/zz-nfua-install-skip-os-prober.cfg").is_file();
                }
                Ok(String::new())
            }
            fn run_lines(&mut self, prog: &str, args: &[&str], _line: &mut dyn FnMut(&str)) -> Result<(), String> {
                self.commands.push(cmdline(prog, args));
                Ok(())
            }
            fn run_lines_timeout_env(
                &mut self,
                prog: &str,
                args: &[&str],
                env: &[(&str, &str)],
                _limit: Duration,
                _line: &mut dyn FnMut(&str),
            ) -> Result<(), String> {
                self.commands.push(cmdline(prog, args));
                self.step_envs.push((
                    args.first().copied().unwrap_or("").to_string(),
                    env.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect(),
                ));
                Ok(())
            }
            fn is_dry(&self) -> bool {
                false
            }
            fn record(&self) -> &[String] {
                &self.commands
            }
        }

        // O3 unit decision matrix
        assert_eq!(decide_locale_gen("en_US.UTF-8", true), LocaleGenAction::SkipPrebuilt);
        assert_eq!(decide_locale_gen("uk_UA.UTF-8", true), LocaleGenAction::SkipPrebuilt);
        assert_eq!(decide_locale_gen("ja_JP.UTF-8", true), LocaleGenAction::KeepExisting("ja_JP.UTF-8".into()));
        assert_eq!(decide_locale_gen("uk_UA.UTF-8", false), LocaleGenAction::FullRegen);

        // Single-disk probe: EraseDisk wipes the only target disk -> no_other_os_possible == true
        let mut pr_single = live_probe();
        pr_single.disks.retain(|d| d.path != "/dev/nvme0n1");
        let p_uk = plan(TargetMode::EraseDisk { disk: "/dev/sda".into() });
        assert!(no_other_os_possible(&p_uk, &pr_single));
        // Multi-disk probe with Windows on nvme0n1 -> no_other_os_possible == false
        assert!(!no_other_os_possible(&p_uk, &live_probe()));

        // Fake root with pre-built locale-archive & UEFI loader
        let td = crate::testutil::TempDir::new("o2-o3-o4-fake");
        let root = td.path();
        std::fs::create_dir_all(root.join("usr/lib/locale")).unwrap();
        std::fs::write(root.join("usr/lib/locale/locale-archive"), b"PREBUILT-ARCHIVE").unwrap();
        std::fs::create_dir_all(root.join("etc/default/grub.d")).unwrap();
        std::fs::write(root.join("etc/default/grub"), "GRUB_DEFAULT=0\n").unwrap();
        std::fs::create_dir_all(root.join("boot/efi/EFI/ubuntu")).unwrap();
        std::fs::write(root.join("boot/efi/EFI/ubuntu/shimx64.efi"), b"SHIM").unwrap();
        std::fs::write(root.join("boot/efi/EFI/ubuntu/grubx64.efi"), b"GRUB").unwrap();

        let dev = Devices {
            root: "/dev/sda2".into(),
            efi: Some("/dev/sda1".into()),
            disk: "/dev/sda".into(),
            format_root: true,
            format_efi: true,
            ..Default::default()
        };

        // 1. configure() with uk_UA.UTF-8 + steps mode on single disk:
        //    - O2: does NOT write restore.json yet
        //    - O3: skips locale-gen completely (0 ms)
        //    - O4: passes NFUA_OTHER_OS_POSSIBLE=0 to install-step clock
        let (tx, _rx) = channel();
        let mut ex = RecordingExec {
            commands: Vec::new(),
            step_envs: Vec::new(),
            dropin_seen_during_update_grub: false,
            root: root.to_path_buf(),
        };
        let mut ctx = Ctx {
            plan: &p_uk,
            probe: &pr_single,
            ex: &mut ex,
            tx,
            target: root.to_path_buf(),
            step: 6,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: Some((PathBuf::from(STEP_COMMAND), step_timeouts(None))),
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: true,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        configure(&mut ctx, &dev).unwrap();
        assert!(!root.join("etc/nfua-restore/restore.json").exists(), "O2: restore.json must NOT exist before purges");
        assert!(ctx.report.log.iter().any(|l| l.contains("locale-gen: skipped")), "O3: expected skip log");
        // Now run boot_loader(): writes restore.json AND skips os-prober during update-grub while keeping /etc/default/grub=false!
        boot_loader(&mut ctx, &dev).unwrap();
        assert!(root.join("etc/nfua-restore/restore.json").is_file(), "O2: restore.json must be written in Stage 11");
        assert!(!root.join("etc/default/grub.d/zz-nfua-install-skip-os-prober.cfg").exists(), "O4: transient drop-in must be removed");
        let grub_def = std::fs::read_to_string(root.join("etc/default/grub")).unwrap();
        assert!(grub_def.contains("GRUB_DISABLE_OS_PROBER=false"), "O4: /etc/default/grub must keep os-prober enabled for installed system");
        drop(ctx);
        assert!(!ex.commands.iter().any(|c| c.contains("locale-gen")), "O3: pre-built uk_UA.UTF-8 must skip locale-gen");
        assert!(
            ex.step_envs.iter().any(|(s, env)| s == "clock" && env.iter().any(|(k, v)| k == "NFUA_OTHER_OS_POSSIBLE" && v == "0")),
            "O4: single-disk EraseDisk must pass NFUA_OTHER_OS_POSSIBLE=0 to install-step clock: {:?}",
            ex.step_envs
        );
        assert!(ex.dropin_seen_during_update_grub, "O4: transient drop-in must be active during Stage 11 update-grub");
        assert!(
            ex.commands.iter().any(|c| c.contains("GRUB_DISABLE_OS_PROBER=true update-grub")),
            "O4: Stage 11 update-grub must pass GRUB_DISABLE_OS_PROBER=true when alone: {:?}",
            ex.commands
        );

        // 2. Non-prebuilt locale (ja_JP.UTF-8) with locale-archive present -> uses --keep-existing ja_JP.UTF-8
        let mut p_ja = p_uk.clone();
        p_ja.locale_code = "ja".into();
        p_ja.region = crate::system::region_for_locale("ja").unwrap();
        let (tx2, _rx2) = channel();
        let mut ex2 = RecordingExec {
            commands: Vec::new(),
            step_envs: Vec::new(),
            dropin_seen_during_update_grub: false,
            root: root.to_path_buf(),
        };
        let mut ctx2 = Ctx {
            plan: &p_ja,
            probe: &live_probe(),
            ex: &mut ex2,
            tx: tx2,
            target: root.to_path_buf(),
            step: 6,
            report: RunReport::default(),
            delay: Duration::ZERO,
            steps: Some((PathBuf::from(STEP_COMMAND), step_timeouts(None))),
            esp_preflight: PreflightEspState::NotChecked,
            quiet_stdout: true,
            cancel: None,
            os_prober_confirmed_empty: false,
        };
        configure(&mut ctx2, &dev).unwrap();
        drop(ctx2);
        assert!(
            ex2.commands.iter().any(|c| c.contains("locale-gen --keep-existing ja_JP.UTF-8")),
            "O3: extra locale must use --keep-existing: {:?}",
            ex2.commands
        );
        assert!(
            ex2.step_envs.iter().any(|(s, env)| s == "clock" && env.is_empty()),
            "O4: dual-boot probe must NOT pass NFUA_OTHER_OS_POSSIBLE=0: {:?}",
            ex2.step_envs
        );
    }
}
