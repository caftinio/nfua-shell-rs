//! Programs the helper may start. The set is closed: a request can never name a program.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    Nft,
    Ufw,
    UpdateGrub,
    OsProber,
    Umount,
    UdevReload,
    GroupAdd,
    GroupDel,
    GroupMod,
    Gpasswd,
    Chage,
    Cp,
    Systemctl,
    SmbPasswd,
    PdbEdit,
    SmbControl,
    TestParm,
    SmbStatus,
    AptGet,
    Curl,
    DebconfSetSelections,
    Journalctl,
    Snap,
    Flatpak,
    DpkgQuery,
    Rsync,
    Btrfs,
    Mount,
    Du,
    Blkid,
    AptCache,
    Dpkg,
    DpkgDeb,
    Ip,
    Iw,
    Locale,
    LocaleGen,
    LocaleDef,
    Findmnt,
    GpuSmi,
    PackageData,
    FcCache,
    UpdateInitramfs,
    Lsinitramfs,
    Loginctl,
    SystemdRun,
    Conntrack,
    GpuBoot,
}

impl Tool {
    pub fn path(self) -> &'static str {
        match self {
            Tool::Nft => "/usr/sbin/nft",
            Tool::Ufw => "/usr/sbin/ufw",
            Tool::UpdateGrub => "/usr/sbin/update-grub",
            Tool::OsProber => "/usr/bin/os-prober",
            Tool::Umount => "/usr/bin/umount",
            Tool::UdevReload => "/usr/bin/udevadm",
            Tool::GroupAdd => "/usr/sbin/groupadd",
            Tool::GroupDel => "/usr/sbin/groupdel",
            Tool::GroupMod => "/usr/sbin/groupmod",
            Tool::Gpasswd => "/usr/bin/gpasswd",
            Tool::Chage => "/usr/bin/chage",
            Tool::Cp => "/usr/bin/cp",
            Tool::Systemctl => "/usr/bin/systemctl",
            Tool::SmbPasswd => "/usr/bin/smbpasswd",
            Tool::PdbEdit => "/usr/bin/pdbedit",
            Tool::SmbControl => "/usr/bin/smbcontrol",
            Tool::TestParm => "/usr/bin/testparm",
            Tool::SmbStatus => "/usr/bin/smbstatus",
            Tool::Curl => "/usr/bin/curl",
            Tool::DebconfSetSelections => "/usr/bin/debconf-set-selections",
            Tool::AptGet => "/usr/bin/apt-get",
            Tool::Journalctl => "/usr/bin/journalctl",
            Tool::Snap => "/usr/bin/snap",
            Tool::Flatpak => "/usr/bin/flatpak",
            Tool::DpkgQuery => "/usr/bin/dpkg-query",
            Tool::Rsync => "/usr/bin/rsync",
            Tool::Btrfs => "/usr/bin/btrfs",
            Tool::Mount => "/usr/bin/mount",
            Tool::Du => "/usr/bin/du",
            Tool::Blkid => "/usr/sbin/blkid",
            Tool::AptCache => "/usr/bin/apt-cache",
            Tool::Dpkg => "/usr/bin/dpkg",
            Tool::DpkgDeb => "/usr/bin/dpkg-deb",
            Tool::Ip => "/usr/bin/ip",
            Tool::Iw => "/usr/sbin/iw",
            Tool::Locale => "/usr/bin/locale",
            Tool::LocaleGen => "/usr/sbin/locale-gen",
            Tool::LocaleDef => "/usr/bin/localedef",
            Tool::Findmnt => "/usr/bin/findmnt",
            Tool::GpuSmi => "/usr/bin/nvidia-smi",
            Tool::PackageData => "/usr/lib/update-notifier/package-data-downloader",
            Tool::FcCache => "/usr/bin/fc-cache",
            Tool::UpdateInitramfs => "/usr/sbin/update-initramfs",
            Tool::Lsinitramfs => "/usr/bin/lsinitramfs",
            Tool::Loginctl => "/usr/bin/loginctl",
            Tool::SystemdRun => "/usr/bin/systemd-run",
            Tool::Conntrack => "/usr/sbin/conntrack",
            Tool::GpuBoot => "/usr/local/sbin/nfua-gpu-boot",
        }
    }

    fn timeout(self) -> Duration {
        Duration::from_secs(match self {
            // The first restore point is a full copy of the system.
            Tool::Rsync => 24 * 3600,
            Tool::Du => 3600,
            Tool::AptGet | Tool::LocaleGen => 1800,
            Tool::Flatpak | Tool::PackageData => 900,
            Tool::Cp => 3600,
            Tool::UpdateGrub | Tool::OsProber | Tool::FcCache | Tool::UpdateInitramfs => 300,
            Tool::Lsinitramfs => 60,
            Tool::Systemctl | Tool::Journalctl | Tool::Snap | Tool::Btrfs | Tool::DpkgQuery => 120,
            Tool::SystemdRun | Tool::Curl | Tool::DebconfSetSelections => 30,
            Tool::Nft
            | Tool::Conntrack
            | Tool::Ufw
            | Tool::GroupAdd
            | Tool::GroupDel
            | Tool::GroupMod
            | Tool::Gpasswd
            | Tool::Chage
            | Tool::SmbPasswd
            | Tool::PdbEdit
            | Tool::SmbControl
            | Tool::TestParm
            | Tool::AptCache
            | Tool::Dpkg
            | Tool::DpkgDeb
            | Tool::LocaleDef => 60,
            Tool::Umount | Tool::UdevReload | Tool::Mount | Tool::SmbStatus | Tool::Blkid => 30,
            Tool::Locale | Tool::Findmnt | Tool::GpuSmi | Tool::Loginctl | Tool::GpuBoot => 30,
            Tool::Ip | Tool::Iw => 10,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Output {
    pub ok: bool,
    /// Exit code; `None` when a signal ended the program.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// The text worth showing when the program failed.
    pub fn why(&self) -> String {
        let t = if self.stderr.trim().is_empty() { &self.stdout } else { &self.stderr };
        t.trim().chars().take(600).collect()
    }
}

/// Gets each piece of standard output (split at line ends and carriage returns), and `None` about
/// once a second. `true` stops the program.
pub type Watch<'a> = &'a mut dyn FnMut(Option<&str>) -> bool;

/// What a program gets besides its arguments.
#[derive(Default)]
pub struct Io<'a> {
    /// Standard input: the only way a secret may travel.
    pub stdin: Option<&'a str>,
    /// Open files the program may use as `/proc/self/fd/N`.
    pub fds: &'a [RawFd],
    /// With a watcher the output is not collected.
    pub watch: Option<Watch<'a>>,
    /// Added to the fixed environment.
    pub env: &'a [(&'a str, &'a str)],
    /// Folder to run in (`/` without one).
    pub dir: Option<&'a Path>,
    /// A package job: no time limit, error output in line with the rest, its own session. A stop asks
    /// with SIGINT first, then SIGTERM if a maintainer script ignores the interrupt.
    /// Never force-kill dpkg while it may be writing its database.
    pub package_job: bool,
    /// A download worker: its own session, low CPU and idle disk priority, dies with the helper, no time
    /// limit (the caller watches for stalls), the watcher is asked ten times a second. A stop sends
    /// SIGTERM to the whole group and SIGKILL 3 s later: a download never touches dpkg state.
    pub download_job: bool,
}

pub trait Runner: Send + Sync {
    /// Run a tool to its end. `Err` = it could not be started or ran out of time.
    fn run_io(&self, tool: Tool, args: &[&str], io: Io<'_>) -> Result<Output, String>;

    fn run(&self, tool: Tool, args: &[&str]) -> Result<Output, String> {
        self.run_io(tool, args, Io::default())
    }
}

/// Runs the real programs: absolute path, empty environment, time limit.
#[derive(Debug, Default)]
pub struct SystemRunner;

fn spawn(tool: Tool, args: &[&str], io: &Io<'_>) -> std::io::Result<Child> {
    let mut cmd = Command::new(tool.path());
    cmd.args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C.UTF-8")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .envs(io.env.iter().copied())
        .current_dir(io.dir.unwrap_or(Path::new("/")))
        .stdin(if io.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if io.download_job {
        // The parent as the child must see it after the death signal is armed (else the parent died
        // before `prctl` and the signal would never come).
        // SAFETY: `getpid` has no preconditions.
        let parent = unsafe { libc::getpid() };
        // SAFETY: only async-signal-safe system calls run between fork and exec, and only in the
        // child; nothing is allocated and no lock is taken.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                // IOPRIO_WHO_PROCESS = 1, class IDLE (3) << 13.
                libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
    if !io.fds.is_empty() || io.package_job {
        let (fds, job) = (io.fds.to_vec(), io.package_job);
        // SAFETY: only plain system calls run between fork and exec, and only in the child: no other
        // program started at the same time ever inherits these files.
        unsafe {
            cmd.pre_exec(move || {
                if job && (libc::setsid() < 0 || libc::dup2(1, 2) < 0) {
                    return Err(std::io::Error::last_os_error());
                }
                for fd in &fds {
                    if libc::fcntl(*fd, libc::F_SETFD, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    cmd.spawn()
}

fn set_nonblocking(fd: RawFd) {
    // SAFETY: `fd` is an open descriptor of this process for the call.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 {
        // SAFETY: `fd` is an open descriptor of this process for the call.
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
}

/// Shared absolute drain deadline: `None` while child is alive, `Some(deadline)` once it exits or
/// is killed so background pipe threads never block or leak indefinitely.
type DrainLimit = Arc<Mutex<Option<Instant>>>;

fn set_drain_limit(limit: &DrainLimit, deadline: Instant) {
    let mut g = limit.lock().unwrap_or_else(PoisonError::into_inner);
    if g.is_none() {
        *g = Some(deadline);
    }
}

fn poll_fd(fd: RawFd, events: libc::c_short, limit: &DrainLimit) -> Option<bool> {
    let timeout_ms = {
        let g = limit.lock().unwrap_or_else(PoisonError::into_inner);
        match *g {
            Some(deadline) => {
                let rem = deadline.checked_duration_since(Instant::now())?;
                rem.min(Duration::from_millis(50)).as_millis().max(1) as libc::c_int
            }
            None => 50,
        }
    };
    let mut pfd = libc::pollfd { fd, events, revents: 0 };
    // SAFETY: one valid `pollfd` that lives for the call.
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if rc > 0 {
        Some(true)
    } else if rc == 0 || std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
        Some(false)
    } else {
        None
    }
}

/// Read to the end (or drain deadline) on a thread using non-blocking poll-bounded reads so
/// lingering descendants cannot block collection or leak reader threads.
fn collect<S: Read + AsRawFd + Send + 'static>(mut s: S, limit: DrainLimit) -> Receiver<String> {
    let (tx, rx) = channel();
    set_nonblocking(s.as_raw_fd());
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 16384];
        let fd = s.as_raw_fd();
        'outer: loop {
            match poll_fd(fd, libc::POLLIN, &limit) {
                None => break,
                Some(false) => continue,
                Some(true) => loop {
                    match s.read(&mut chunk) {
                        Ok(0) => break 'outer,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => break 'outer,
                    }
                },
            }
        }
        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    rx
}

/// How long the rest of the output may take once the program itself has ended. A process it left
/// behind (a daemon started by a package script) can hold the pipe open for ever; its text is lost
/// then, but the request still ends.
const DRAIN: Duration = Duration::from_secs(5);

/// The longest pause between two looks at a running program.
const MAX_NAP: Duration = Duration::from_millis(100);

/// Pieces of a stream, split at `\n` and `\r`, bounded by the shared drain deadline.
fn pieces<S: Read + AsRawFd + Send + 'static>(mut s: S, limit: DrainLimit) -> Receiver<String> {
    let (tx, rx) = channel();
    set_nonblocking(s.as_raw_fd());
    std::thread::spawn(move || {
        let (mut buf, mut rest) = ([0u8; 16384], Vec::new());
        let fd = s.as_raw_fd();
        'outer: loop {
            match poll_fd(fd, libc::POLLIN, &limit) {
                None => break,
                Some(false) => continue,
                Some(true) => loop {
                    match s.read(&mut buf) {
                        Ok(0) => break 'outer,
                        Ok(n) => {
                            for b in &buf[..n] {
                                if matches!(b, b'\n' | b'\r') {
                                    if tx.send(String::from_utf8_lossy(&std::mem::take(&mut rest)).into_owned()).is_err() {
                                        return;
                                    }
                                } else {
                                    rest.push(*b);
                                }
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => break 'outer,
                    }
                },
            }
        }
        let _ = tx.send(String::from_utf8_lossy(&rest).into_owned());
    });
    rx
}

fn write_stdin<S: Write + AsRawFd + Send + 'static>(
    mut pipe: S,
    bytes: Vec<u8>,
    limit: DrainLimit,
) -> Receiver<std::io::Result<()>> {
    let (tx, rx) = channel();
    set_nonblocking(pipe.as_raw_fd());
    std::thread::spawn(move || {
        let fd = pipe.as_raw_fd();
        let mut written = 0usize;
        let res = loop {
            if written >= bytes.len() {
                break Ok(());
            }
            match poll_fd(fd, libc::POLLOUT, &limit) {
                None => break Err(std::io::Error::new(ErrorKind::TimedOut, "stdin drain timed out")),
                Some(false) => continue,
                Some(true) => match pipe.write(&bytes[written..]) {
                    Ok(0) => break Err(std::io::Error::new(ErrorKind::WriteZero, "stdin closed")),
                    Ok(n) => written += n,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => break Err(e),
                },
            }
        };
        drop(pipe);
        let _ = tx.send(res);
    });
    rx
}

fn pid_state_and_pgrp(pid: libc::pid_t) -> Option<(char, libc::pid_t)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = stat.rsplit_once(')')?.1;
    let mut fields = after.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    let pgrp: libc::pid_t = fields.next()?.parse().ok()?;
    Some((state, pgrp))
}

/// Whether process group `pgid` still has a non-zombie member.
/// A killed orphan reparented to a busy subreaper stays `<defunct>` (`Z`/`X`) until reaped, so
/// `kill(-pgid, 0)` still returns 0 even though the process is dead.
fn group_alive(pgid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks; a negative pid names the group.
    if unsafe { libc::kill(-pgid, 0) } != 0 {
        return false;
    }
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    let mut saw_proc = false;
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(pid) = fname.to_str().and_then(|s| s.parse::<libc::pid_t>().ok()) else {
            continue;
        };
        saw_proc = true;
        if let Some((state, pgrp)) = pid_state_and_pgrp(pid) {
            if pgrp == pgid && !matches!(state, 'Z' | 'X') {
                return true;
            }
        }
    }
    !saw_proc
}

/// End every process of group `pgid` (its leader already reaped): `SIGTERM`, up to `grace` to go,
/// then `SIGKILL`, then a short wait until the group is empty. The kernel keeps a group id from
/// being reused while any member lives, so this never reaches an unrelated group.
pub(crate) fn end_group(pgid: libc::pid_t, grace: Duration) {
    if pgid <= 1 || !group_alive(pgid) {
        return;
    }
    // SAFETY: a negative pid names the group; nothing else is touched.
    unsafe { libc::kill(-pgid, libc::SIGTERM) };
    let until = Instant::now() + grace;
    while group_alive(pgid) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    if group_alive(pgid) {
        // SAFETY: as above.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        let until = Instant::now() + Duration::from_secs(2);
        while group_alive(pgid) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Runner for SystemRunner {
    fn run_io(&self, tool: Tool, args: &[&str], mut io: Io<'_>) -> Result<Output, String> {
        let name = tool.path();
        let mut child =
            spawn(tool, args, &io).map_err(|e| format!("{name} could not be started: {e}"))?;
        // Start the deadline BEFORE writing stdin so a stalled pipe write never hangs past timeout.
        let end = Instant::now() + tool.timeout();
        let drain_limit: DrainLimit = Arc::new(Mutex::new(None));
        // The readers start first: a program that writes much before it reads its input would
        // otherwise fill a pipe nobody empties, and the write below would wait for ever.
        let err = child.stderr.take().map(|s| collect(s, drain_limit.clone()));
        let stdout = child.stdout.take();
        let (out, lines) = match (&io.watch, stdout) {
            (Some(_), Some(s)) => (None, Some(pieces(s, drain_limit.clone()))),
            (None, Some(s)) => (Some(collect(s, drain_limit.clone())), None),
            _ => (None, None),
        };
        let stdin_rx: Option<Receiver<std::io::Result<()>>> = match (io.stdin, child.stdin.take()) {
            (Some(text), Some(pipe)) => Some(write_stdin(pipe, text.as_bytes().to_vec(), drain_limit.clone())),
            _ => None,
        };
        // Short pauses at first (most tools end at once), then at most `MAX_NAP`: a long copy
        // does not wake the helper fifty times a second.
        let mut nap = Duration::from_millis(5);
        let mut tick = Instant::now();
        let every = if io.download_job { Duration::from_millis(100) } else { Duration::from_secs(1) };
        let mut kill_at: Option<Instant> = None;
        let mut terminated = false;
        let mut drain_deadline: Option<Instant> = None;
        let status = loop {
            let done = child.try_wait().map_err(|e| e.to_string())?;
            if done.is_some() && drain_deadline.is_none() {
                let dl = Instant::now() + DRAIN;
                drain_deadline = Some(dl);
                set_drain_limit(&drain_limit, dl);
            }
            if let (Some(w), Some(rx)) = (io.watch.as_mut(), &lines) {
                let mut stop = false;
                if let Some(dl) = drain_deadline {
                    // Absolute drain deadline (never reset per line).
                    while let Some(rem) = dl.checked_duration_since(Instant::now()) {
                        match rx.recv_timeout(rem) {
                            Ok(l) => {
                                w(Some(&l));
                            }
                            Err(_) => break,
                        }
                    }
                } else {
                    while let Ok(l) = rx.try_recv() {
                        stop |= w(Some(&l));
                    }
                    if tick.elapsed() >= every {
                        tick = Instant::now();
                        stop |= w(None);
                    }
                }
                if stop && kill_at.is_none() {
                    let pid = child.id() as libc::pid_t;
                    // The child has not been waited for, so the pid (and its session) is still its own.
                    let (to, signal) = if io.package_job { (-pid, libc::SIGINT) } else if io.download_job { (-pid, libc::SIGTERM) } else { (pid, libc::SIGTERM) };
                    // SAFETY: the pid (or negative group id) of our own child that was not reaped yet; only a signal is sent.
                    unsafe { libc::kill(to, signal) };
                    let grace = if io.download_job { 3 } else { 10 };
                    kill_at = Some(Instant::now() + Duration::from_secs(grace));
                }
            }
            if let Some(s) = done {
                break s;
            }
            if io.package_job && !terminated && kill_at.is_some_and(|t| Instant::now() >= t) {
                // SAFETY: the unreaped child leads the private session created in spawn.
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGTERM) };
                terminated = true;
            }
            if !io.package_job && kill_at.is_some_and(|t| Instant::now() >= t) {
                if io.download_job {
                    // The whole group: apt's download methods run as children of the worker.
                    // SAFETY: a negative pid names the group of our own child, not reaped yet; only a signal is sent.
                    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
                }
                let _ = child.kill();
            }
            if !io.package_job && !io.download_job && Instant::now() >= end {
                set_drain_limit(&drain_limit, Instant::now());
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{name} did not finish in time"));
            }
            std::thread::sleep(nap);
            nap = (nap * 2).min(MAX_NAP);
        };
        if io.package_job && kill_at.is_some() {
            // apt can exit before dpkg and its scripts. Keep the job slot until the group drains.
            let group = child.id() as libc::pid_t;
            if group_alive(group) {
                // SAFETY: the process group still exists after its leader exited.
                unsafe { libc::kill(-group, libc::SIGTERM) };
                let until = Instant::now() + Duration::from_secs(10);
                while group_alive(group) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        if io.download_job {
            // apt's download methods are children of the worker and may outlive it (an early exit,
            // a cancel): the whole group ends before the caller releases the folder they write to.
            end_group(child.id() as libc::pid_t, Duration::from_secs(3));
        }
        let dl = drain_deadline.unwrap_or_else(|| {
            let d = Instant::now() + DRAIN;
            set_drain_limit(&drain_limit, d);
            d
        });
        if let Some(rx) = stdin_rx {
            let rem = dl.saturating_duration_since(Instant::now());
            match rx.recv_timeout(rem) {
                Ok(Ok(())) => {}
                // A child that exits early closes stdin; let its exit status and stderr explain why.
                Ok(Err(e)) if e.kind() == ErrorKind::BrokenPipe => {}
                Ok(Err(e)) => return Err(format!("{name} failed while writing stdin: {e}")),
                Err(_) => return Err(format!("{name} did not drain stdin in time")),
            }
        }
        let drained = |rx: Option<Receiver<String>>| {
            let rem = dl.saturating_duration_since(Instant::now());
            rx.and_then(|r| r.recv_timeout(rem).ok()).unwrap_or_default()
        };
        Ok(Output { ok: status.success(), code: status.code(), stdout: drained(out), stderr: drained(err) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read-only tools that every test machine has; skipped where one is missing.
    fn have(tool: Tool) -> bool {
        Path::new(tool.path()).is_file()
    }

    #[test]
    fn a_real_tool_runs_with_its_output_collected() {
        if !have(Tool::Du) {
            return;
        }
        let dir = std::env::temp_dir();
        let out = SystemRunner.run(Tool::Du, &["-s", "--", dir.to_str().unwrap_or("/tmp")]).unwrap();
        assert!(out.code.is_some());
        let bad = SystemRunner.run(Tool::Du, &["--no-such-option"]).unwrap();
        assert!(!bad.ok && !bad.why().is_empty());
    }

    #[test]
    fn a_watcher_sees_lines_and_can_stop_the_program() {
        if !have(Tool::Locale) {
            return;
        }
        let mut seen = Vec::new();
        let mut watch = |l: Option<&str>| {
            if let Some(l) = l {
                seen.push(l.to_string());
            }
            false
        };
        let io = Io { watch: Some(&mut watch), ..Io::default() };
        let out = SystemRunner.run_io(Tool::Locale, &[], io).unwrap();
        assert!(out.ok && out.stdout.is_empty());
        assert!(seen.iter().any(|l| l.starts_with("LANG") || l.starts_with("LC_")));
    }

    /// A group whose leader is gone but whose member keeps running (a download method left behind)
    /// is ended completely, even one that ignores SIGTERM.
    #[test]
    fn a_left_over_process_group_is_ended() {
        use std::os::unix::process::CommandExt;
        if !Path::new("/bin/sh").is_file() {
            return;
        }
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "trap '' TERM; sleep 30 </dev/null >/dev/null 2>&1 & echo $!; exit 0"]).stdout(Stdio::piped());
        // SAFETY: only `setsid` runs between fork and exec.
        unsafe {
            cmd.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
        }
        let child = cmd.spawn().unwrap();
        let pgid = child.id() as libc::pid_t;
        let out = child.wait_with_output().unwrap();
        let member: libc::pid_t = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        assert!(group_alive(pgid), "the member outlived its leader");
        let t0 = Instant::now();
        end_group(pgid, Duration::from_millis(200));
        assert!(!group_alive(pgid));
        // SAFETY: signal 0 only checks.
        let member_gone = unsafe { libc::kill(member, 0) != 0 }
            || pid_state_and_pgrp(member).is_some_and(|(s, p)| p != pgid || matches!(s, 'Z' | 'X'));
        assert!(member_gone, "the member is gone");
        assert!(t0.elapsed() < Duration::from_secs(5));
        // An empty group (or nonsense) is a no-op.
        end_group(pgid, Duration::from_millis(10));
        end_group(0, Duration::from_millis(10));
        end_group(1, Duration::from_millis(10));
    }

    #[test]
    fn a_missing_program_is_an_error_not_a_panic() {
        if have(Tool::GpuSmi) {
            return;
        }
        assert!(SystemRunner.run(Tool::GpuSmi, &[]).unwrap_err().contains("could not be started"));
    }
}
