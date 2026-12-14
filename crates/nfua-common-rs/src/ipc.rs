//! Single-instance `flock` + Unix domain socket line server & client
//! mirroring `nfua_common.instance`.
//!
//! Wire protocol: UTF-8 one line in (`\n`-terminated), one line out.
//! Every `LineServer` automatically answers `PING` with `PONG` unless the custom
//! handler overrides it. Socket paths longer than Linux's 107-byte `sun_path`
//! limit are reached transparently via `/proc/self/fd/<dirfd>/<name>`.

use crate::paths;
use std::env;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Maximum accepted command line size in bytes.
pub const MAX_LINE: usize = 65_536;
/// Default ping verb answered by every server.
pub const PING: &str = "PING";
/// Default pong reply.
pub const PONG: &str = "PONG";
/// Linux `sockaddr_un.sun_path` usable byte limit (excluding NUL).
const SUN_PATH_MAX: usize = 107;
/// Default retry duration when another process briefly holds `flock` without OFD mark.
const LOCK_WAIT: Duration = Duration::from_millis(60);
/// Maximum concurrent incoming Unix socket clients held in memory by `LineServer`.
const MAX_CLIENTS: usize = 64;
/// Maximum connections accepted per `poll_once` tick.
const MAX_ACCEPTS_PER_POLL: usize = 64;

const F_OFD_GETLK: libc::c_int = 36;
const F_OFD_SETLK: libc::c_int = 37;

/// Extract numeric display ID from `DISPLAY` (e.g., `":120.0"` -> `"120"`).
pub fn display_id(display: Option<&str>) -> String {
    let raw = match display {
        Some(s) => s.to_string(),
        None => env::var("DISPLAY").unwrap_or_default(),
    };
    let after_colon = raw.rsplit_once(':').map(|(_, r)| r).unwrap_or("");
    let num = after_colon.split('.').next().unwrap_or("");
    if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
        num.to_string()
    } else {
        "none".to_string()
    }
}

/// Socket path for `app`: `$<APP>_SERVER` when set, else `$XDG_RUNTIME_DIR/<app>-<uid>[.<disp>].sock`.
pub fn socket_path(app: &str, per_display: bool) -> PathBuf {
    if let Ok(over) = env::var(paths::env_name(app, "SERVER")) {
        if !over.is_empty() {
            let p = PathBuf::from(&over);
            if p.is_absolute() {
                return p;
            }
            return paths::runtime_dir().join(format!("{over}.sock"));
        }
    }
    let uid = paths::real_uid();
    let name = if per_display {
        format!("{app}-{uid}-{}.sock", display_id(None))
    } else {
        format!("{app}-{uid}.sock")
    };
    paths::runtime_dir().join(name)
}

/// Lifetime lock file path for `app`. Follows `$<APP>_SERVER` when overridden.
pub fn lock_path(app: &str) -> PathBuf {
    if let Ok(over) = env::var(paths::env_name(app, "SERVER")) {
        if !over.is_empty() {
            let sp = socket_path(app, false);
            let s = sp.to_string_lossy();
            let stem = s.strip_suffix(".sock").unwrap_or(&s);
            return PathBuf::from(format!("{stem}.lock"));
        }
    }
    paths::runtime_dir().join(format!("{app}-{}.lock", paths::real_uid()))
}

fn ofd_flock_struct(l_type: libc::c_short) -> libc::flock {
    libc::flock {
        l_type,
        l_whence: libc::SEEK_SET as libc::c_short,
        l_start: 0,
        l_len: 1,
        l_pid: 0,
    }
}

fn set_ofd_mark(fd: RawFd) -> bool {
    let fl = ofd_flock_struct(libc::F_WRLCK as libc::c_short);
    // SAFETY: `fd` is open and `fl` is initialized for `F_OFD_SETLK`.
    unsafe { libc::fcntl(fd, F_OFD_SETLK, &fl) == 0 }
}

fn has_ofd_mark(fd: RawFd) -> bool {
    let mut fl = ofd_flock_struct(libc::F_WRLCK as libc::c_short);
    // SAFETY: `fd` is open and `fl` is valid mutable storage for `F_OFD_GETLK`.
    if unsafe { libc::fcntl(fd, F_OFD_GETLK, &mut fl) } != 0 {
        return false;
    }
    fl.l_type != libc::F_UNLCK as libc::c_short
}

fn read_held_pid(fd: RawFd) -> u32 {
    let mut buf = [0u8; 32];
    // SAFETY: `fd` is open and `buf` is valid writable memory.
    let n = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n <= 0 {
        return 0;
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]);
    text.split_whitespace()
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0)
}

/// Lifetime single-instance lock held until dropped.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
    pub path: PathBuf,
}

impl InstanceLock {
    /// Acquire the lifetime lock for `app`. Returns `Ok(None)` if another instance holds it.
    pub fn acquire_app(app: &str) -> io::Result<Option<Self>> {
        Self::acquire_at(&lock_path(app), LOCK_WAIT)
    }

    /// Acquire the lifetime lock at `path`. Returns `Ok(None)` if already held.
    pub fn acquire_at(path: &Path, wait: Duration) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            paths::create_dir_0700(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "instance lock path is not a regular file",
            ));
        }
        if meta.uid() != paths::effective_uid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "instance lock owned by unexpected uid",
            ));
        }
        if (meta.permissions().mode() & 0o777) != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        let fd = file.as_raw_fd();

        let mut deadline: Option<Instant> = None;
        let mut pause = Duration::from_millis(1);
        loop {
            // SAFETY: `fd` is a valid open file descriptor.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                break;
            }
            let now = Instant::now();
            let end = *deadline.get_or_insert_with(|| now + wait);
            if has_ofd_mark(fd) || now >= end {
                return Ok(None);
            }
            std::thread::sleep(pause.min(end.saturating_duration_since(now)));
            pause = (pause * 2).min(Duration::from_millis(16));
        }

        let _ = set_ofd_mark(fd);
        let pid_str = format!("{}\n", std::process::id());
        // SAFETY: `fd` is exclusively locked and open read/write.
        if unsafe { libc::ftruncate(fd, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let bytes = pid_str.as_bytes();
        let mut written = 0usize;
        while written < bytes.len() {
            // SAFETY: `fd` is valid and slice `[written..]` is in bounds.
            let n = unsafe {
                libc::pwrite(
                    fd,
                    bytes[written..].as_ptr().cast(),
                    bytes.len() - written,
                    written as libc::off_t,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            written += n as usize;
        }

        Ok(Some(Self {
            _file: file,
            path: path.to_path_buf(),
        }))
    }
}

/// Non-intrusive probe returning the PID holding `app`'s lock, or `None` if unlocked.
pub fn lock_pid(app: &str) -> Option<u32> {
    lock_pid_at(&lock_path(app))
}

/// Non-intrusive probe returning the PID holding the lock file at `path`, or `None`.
pub fn lock_pid_at(path: &Path) -> Option<u32> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.uid() != paths::effective_uid() {
        return None;
    }
    let fd = file.as_raw_fd();
    if has_ofd_mark(fd) {
        return Some(read_held_pid(fd));
    }
    // SAFETY: `fd` is open. Shared non-blocking lock never blocks another probe.
    let rc = unsafe { libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) };
    if rc != 0 {
        return Some(read_held_pid(fd));
    }
    // SAFETY: We just acquired LOCK_SH.
    unsafe {
        libc::flock(fd, libc::LOCK_UN);
    }
    None
}

/// Helper for reaching Unix socket paths longer than 107 bytes via `/proc/self/fd/<dirfd>/<name>`.
struct ReachPath {
    path: PathBuf,
    _dir_fd: Option<OwnedFd>,
}

impl ReachPath {
    fn open(path: &Path) -> io::Result<Self> {
        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing symlink socket path",
            ));
        }
        if path.as_os_str().as_bytes().len() <= SUN_PATH_MAX {
            return Ok(Self {
                path: path.to_path_buf(),
                _dir_fd: None,
            });
        }
        let folder = path.parent().unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "socket path has no file name"))?;
        let c_folder = CString::new(folder.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in folder path"))?;
        // SAFETY: `c_folder` is a valid NUL-terminated path.
        let raw_fd = unsafe {
            libc::open(
                c_folder.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` is a newly opened valid fd.
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let short = PathBuf::from(format!("/proc/self/fd/{raw_fd}")).join(name);
        if short.as_os_str().as_bytes().len() > SUN_PATH_MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "socket file name exceeds sun_path limit",
            ));
        }
        Ok(Self {
            path: short,
            _dir_fd: Some(owned),
        })
    }

    fn as_path(&self) -> &Path {
        &self.path
    }
}

/// Outcome of a single request to a running Unix socket server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskResult {
    /// Server replied with a line (trailing `\n` stripped).
    Reply(String),
    /// No server is listening on the socket.
    NoServer,
    /// Server accepted the connection but closed or timed out before replying.
    NoReply,
}

/// Send one line to `path` and read one reply line back.
pub fn ask(path: &Path, message: &str, timeout: Duration) -> AskResult {
    let Ok(reach) = ReachPath::open(path) else {
        return AskResult::NoServer;
    };
    let Ok(mut stream) = UnixStream::connect(reach.as_path()) else {
        return AskResult::NoServer;
    };
    let my_uid = paths::effective_uid();
    let Ok(cred) = peer_cred(&stream) else {
        return AskResult::NoServer;
    };
    if cred.uid != my_uid {
        return AskResult::NoServer;
    }
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let line = format!("{}\n", message.trim_end_matches('\n'));
    if stream.write_all(line.as_bytes()).is_err() {
        return AskResult::NoReply;
    }

    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    buf.truncate(pos);
                    return AskResult::Reply(String::from_utf8_lossy(&buf).into_owned());
                }
                if buf.len() > MAX_LINE * 4 {
                    break;
                }
            }
            Err(_) => return AskResult::NoReply,
        }
    }

    if buf.is_empty() {
        AskResult::NoReply
    } else {
        AskResult::Reply(String::from_utf8_lossy(&buf).into_owned())
    }
}

/// Retry sending `message` to an instance that holds the lock while starting up.
/// Never sends `message` twice once accepted (switches to `PING`).
pub fn hand_over(path: &Path, message: &str, wait: Duration, timeout: Duration) -> Option<String> {
    let end = Instant::now() + wait;
    let mut sent = false;
    loop {
        let query = if sent { PING } else { message };
        match ask(path, query, timeout) {
            AskResult::Reply(r) if !r.is_empty() => return Some(r),
            AskResult::NoReply => sent = true,
            AskResult::NoServer if sent => return None,
            _ => {}
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Query peer credentials via `SO_PEERCRED` on a connected Unix stream.
pub fn peer_cred(stream: &UnixStream) -> io::Result<libc::ucred> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `stream` is a valid AF_UNIX socket fd, `cred` and `len` match `SO_PEERCRED`.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short ucred"));
    }
    Ok(cred)
}

/// Query peer PID via `SO_PEERCRED` on a connected Unix stream.
pub fn peer_pid(stream: &UnixStream) -> u32 {
    match peer_cred(stream) {
        Ok(cred) if cred.pid > 0 => cred.pid as u32,
        _ => 0,
    }
}

fn automation_extra_prefixes() -> Vec<String> {
    let mut extra = Vec::new();
    let mut candidates = Vec::new();
    if let Ok(over) = env::var("NFUA_AUTOMATION_FILE") {
        if !over.is_empty() {
            candidates.push(PathBuf::from(over));
        }
    }
    candidates.push(PathBuf::from("/usr/share/nfua/automation.txt"));
    for cand in candidates {
        if let Ok(f) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&cand)
        {
            if f.metadata()
                .is_ok_and(|m| m.file_type().is_file() && m.len() <= 64 * 1024)
            {
                let mut buf = Vec::new();
                if f.take(64 * 1024 + 1).read_to_end(&mut buf).is_ok() && buf.len() <= 64 * 1024 {
                    if let Ok(text) = String::from_utf8(buf) {
                        for line in text.lines() {
                            let body = line.split('#').next().unwrap_or("").trim();
                            if let Some(rest) = body.strip_prefix("prefix ") {
                                let p = rest.trim();
                                if !p.is_empty() && !extra.iter().any(|x| x == p) {
                                    extra.push(p.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    extra
}

fn env_blob_is_automation(blob: &[u8], extra_prefixes: &[String]) -> bool {
    crate::agent_gate::environ_blob_is_agent_with(blob, extra_prefixes)
}

fn parent_pid_from_stat(stat: &str) -> Option<u32> {
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn real_uid_from_status(proc_dir: &Path) -> Option<u32> {
    let text = fs::read_to_string(proc_dir.join("status")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

/// `true` if `proc_dir` (a `/proc/<pid>` directory) is the per-user service manager,
/// `systemd --user`: `comm` is `systemd`, its parent is init (`PPid` 1), and the command line
/// is exactly the distribution binary with `--user`. Linux marks that process non-dumpable, so
/// its `environ` is unreadable even to its own user; like a root-owned login manager it is the
/// boundary of the session tree, not a sign of an automation session. A process that merely
/// renames itself `systemd` does not match.
pub fn is_user_service_manager_in(proc_dir: &Path) -> bool {
    let Ok(stat) = fs::read_to_string(proc_dir.join("stat")) else {
        return false;
    };
    let comm = stat
        .split_once('(')
        .and_then(|(_, rest)| rest.rsplit_once(')'))
        .map(|(c, _)| c);
    if comm != Some("systemd") || parent_pid_from_stat(&stat) != Some(1) {
        return false;
    }
    let Ok(cmd) = fs::read(proc_dir.join("cmdline")) else {
        return false;
    };
    let mut args = cmd.split(|&b| b == 0);
    matches!(args.next(), Some(b"/usr/lib/systemd/systemd" | b"/lib/systemd/systemd"))
        && args.next() == Some(b"--user")
}

/// Testable implementation of [`peer_is_automation`] against an arbitrary `proc_root`.
pub fn peer_is_automation_in(proc_root: &Path, mut pid: u32, me: u32) -> bool {
    if pid <= 1 {
        return true;
    }
    if pid == me {
        return paths::in_automation();
    }
    let extra = automation_extra_prefixes();
    for step in 0..64 {
        if step > 0 && (pid <= 1 || pid == me) {
            return false;
        }
        let dir = proc_root.join(pid.to_string());
        if step > 0 && is_user_service_manager_in(&dir) {
            return false;
        }
        match fs::read(dir.join("environ")) {
            Ok(env_blob) => {
                if env_blob_is_automation(&env_blob, &extra) {
                    return true;
                }
            }
            Err(_) => {
                // Fail-closed if the peer's own environ is unreadable.
                if step == 0 {
                    return true;
                }
                // For ancestors, reaching a genuinely root-owned display/login manager (e.g.
                // lightdm/login/sshd) marks the boundary of the user session tree.
                if real_uid_from_status(&dir) == Some(0) {
                    return false;
                }
                return true;
            }
        }
        match fs::read_to_string(dir.join("stat"))
            .ok()
            .as_deref()
            .and_then(parent_pid_from_stat)
        {
            Some(parent) => {
                if parent <= 1 || parent == me {
                    return false;
                }
                pid = parent;
            }
            None => return true,
        }
    }
    true
}

/// Fail-closed check for whether IPC peer `pid` (or one of its user-session ancestors)
/// runs inside an automation session.
///
/// Fails closed (`true`) when `pid <= 1` or when the peer's `/proc/<pid>/environ`
/// cannot be inspected.
pub fn peer_is_automation(pid: u32) -> bool {
    peer_is_automation_in(Path::new("/proc"), pid, std::process::id())
}

fn bind_unix_0600(path: &Path) -> io::Result<UnixListener> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.len() > SUN_PATH_MAX {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid socket path length"));
    }
    // SAFETY: Creating a local AF_UNIX non-blocking CLOEXEC stream socket.
    let raw_fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` is newly created and owned exclusively here.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // Apply 0600 on the socket fd before bind so the created socket inode never has a world-accessible mode.
    if unsafe { libc::fchmod(owned.as_raw_fd(), 0o600) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1)
        as libc::socklen_t;
    // SAFETY: `addr` and `addr_len` point to an initialized `sockaddr_un`.
    if unsafe { libc::bind(owned.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), addr_len) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let after = (|| -> io::Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        let sock_meta = fs::symlink_metadata(path)?;
        if !sock_meta.file_type().is_socket()
            || sock_meta.uid() != paths::effective_uid()
            || (sock_meta.permissions().mode() & 0o777) != 0o600
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "socket inode failed 0600 ownership check",
            ));
        }
        if unsafe { libc::listen(owned.as_raw_fd(), 128) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if let Err(e) = after {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(UnixListener::from(owned))
}

struct ClientConn {
    stream: UnixStream,
    buf: Vec<u8>,
    started: Instant,
    pid: u32,
}

/// Non-blocking Unix domain socket line server designed to integrate cleanly into
/// a single-threaded `poll(2)` event loop (zero background threads, zero idle wakeups).
pub struct LineServer {
    listener: UnixListener,
    path: PathBuf,
    clients: Vec<ClientConn>,
}

impl LineServer {
    /// Bind and listen on `path` with `0600` permissions.
    ///
    /// Probes an existing socket file first: if another server accepts connections,
    /// returns `Ok(None)`; if stale, removes it and binds cleanly.
    pub fn bind(path: &Path) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            paths::create_dir_0700(parent)?;
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing symlink socket path",
                ));
            }
            if meta.file_type().is_socket() {
                if let Ok(reach) = ReachPath::open(path) {
                    if let Ok(stream) = UnixStream::connect(reach.as_path()) {
                        if peer_cred(&stream).is_ok_and(|c| c.uid == paths::effective_uid()) {
                            return Ok(None);
                        }
                    }
                }
            }
            fs::remove_file(path)?;
        }

        let reach = ReachPath::open(path)?;
        let listener = bind_unix_0600(reach.as_path())?;
        Ok(Some(Self {
            listener,
            path: path.to_path_buf(),
            clients: Vec::new(),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn listener_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    /// Return all active client fds so the caller can include them in `poll(2)`.
    pub fn client_fds(&self) -> Vec<RawFd> {
        self.client_fds_iter().collect()
    }

    /// [`Self::client_fds`] without allocating (event loops that keep one poll set).
    pub fn client_fds_iter(&self) -> impl Iterator<Item = RawFd> + '_ {
        self.clients.iter().map(|c| c.stream.as_raw_fd())
    }

    /// Accept any queued connections and process ready client lines.
    ///
    /// `handler(line, peer_pid)` returns `Option<String>`:
    /// - `Some(reply)` -> send `<reply>\n`
    /// - `None` -> if `line == "PING"`, replies `"PONG\n"`; otherwise `"ERR unknown\n"`.
    ///
    /// Returns `true` if any command was handled.
    pub fn poll_once<F>(&mut self, mut handler: F) -> bool
    where
        F: FnMut(&str, u32) -> Option<String>,
    {
        let mut handled_any = false;

        // 1. Accept pending incoming connections with peer UID + concurrency cap checks.
        let my_uid = paths::effective_uid();
        for _ in 0..MAX_ACCEPTS_PER_POLL {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let Ok(cred) = peer_cred(&stream) else {
                        drop(stream);
                        continue;
                    };
                    if cred.uid != my_uid {
                        drop(stream);
                        continue;
                    }
                    if self.clients.len() >= MAX_CLIENTS {
                        let cutoff = Instant::now();
                        self.clients
                            .retain(|c| cutoff.duration_since(c.started) <= Duration::from_secs(5));
                    }
                    if self.clients.len() >= MAX_CLIENTS {
                        drop(stream);
                        continue;
                    }
                    if stream.set_nonblocking(true).is_err() {
                        drop(stream);
                        continue;
                    }
                    let pid = if cred.pid > 0 { cred.pid as u32 } else { 0 };
                    self.clients.push(ClientConn {
                        stream,
                        buf: Vec::with_capacity(256),
                        started: Instant::now(),
                        pid,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EMFILE | libc::ENFILE)
                    ) =>
                {
                    if !self.clients.is_empty() {
                        self.clients.remove(0);
                    }
                    break;
                }
                Err(_) => break,
            }
        }

        // 2. Service readable clients; drop finished, oversized, or idle clients.
        let now = Instant::now();
        let mut i = 0;
        while i < self.clients.len() {
            let mut drop_client = false;
            let mut line_ready: Option<String> = None;

            {
                let c = &mut self.clients[i];
                let mut tmp = [0u8; 4096];
                loop {
                    match c.stream.read(&mut tmp) {
                        Ok(0) => {
                            if !c.buf.is_empty() {
                                line_ready =
                                    Some(String::from_utf8_lossy(&c.buf).trim_end_matches('\r').to_string());
                            }
                            drop_client = true;
                            break;
                        }
                        Ok(n) => {
                            c.buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = c.buf.iter().position(|&b| b == b'\n') {
                                let raw = &c.buf[..pos];
                                line_ready = Some(
                                    String::from_utf8_lossy(raw)
                                        .trim_end_matches('\r')
                                        .to_string(),
                                );
                                drop_client = true;
                                break;
                            }
                            if c.buf.len() > MAX_LINE {
                                let _ = c.stream.write_all(b"ERR line too long\n");
                                drop_client = true;
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            drop_client = true;
                            break;
                        }
                    }
                }
                if !drop_client && now.duration_since(c.started) > Duration::from_secs(5) {
                    drop_client = true;
                }
            }

            if let Some(line) = line_ready {
                handled_any = true;
                let pid = self.clients[i].pid;
                let reply = match handler(&line, pid) {
                    Some(r) => r,
                    None if line == PING => PONG.to_string(),
                    None => "ERR unknown command".to_string(),
                };
                let wire = format!("{}\n", reply.trim_end_matches('\n'));
                let _ = self.clients[i].stream.write_all(wire.as_bytes());
                let _ = self.clients[i].stream.flush();
            }

            if drop_client {
                self.clients.swap_remove(i);
            } else {
                i += 1;
            }
        }

        handled_any
    }
}

impl Drop for LineServer {
    fn drop(&mut self) {
        self.clients.clear();
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-ipc-{}-{}-{}",
            name,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_instance_lock_and_lock_pid() {
        let dir = temp_dir("lock");
        let lp = dir.join("app.lock");

        assert_eq!(lock_pid_at(&lp), None);
        let guard = InstanceLock::acquire_at(&lp, Duration::from_millis(20))
            .unwrap()
            .expect("first lock succeeds");
        assert_eq!(lock_pid_at(&lp), Some(std::process::id()));

        // Second acquisition while held returns None immediately (OFD mark set).
        let second = InstanceLock::acquire_at(&lp, Duration::from_millis(20)).unwrap();
        assert!(second.is_none());

        drop(guard);
        assert_eq!(lock_pid_at(&lp), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_line_server_ping_custom_and_long_path() {
        // Create a deep directory path > 115 bytes to verify ReachPath works.
        let base = temp_dir("sock");
        let deep = base
            .join("aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .join("bbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .join("cccccccccccccccccccccccccccc");
        fs::create_dir_all(&deep).unwrap();
        let sock = deep.join("srv.sock");
        assert!(sock.as_os_str().as_bytes().len() > SUN_PATH_MAX);

        let mut server = LineServer::bind(&sock).unwrap().expect("bound");

        let sock_clone = sock.clone();
        let client = std::thread::spawn(move || {
            let r1 = ask(&sock_clone, PING, Duration::from_secs(2));
            let r2 = ask(&sock_clone, "ECHO hello", Duration::from_secs(2));
            (r1, r2)
        });

        let start = Instant::now();
        let mut count = 0;
        while count < 2 && start.elapsed() < Duration::from_secs(2) {
            if server.poll_once(|line, pid| {
                assert_eq!(pid, std::process::id());
                line.strip_prefix("ECHO ").map(|rest| format!("OK {rest}"))
            }) {
                count += 1;
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        let (r1, r2) = client.join().unwrap();
        assert_eq!(r1, AskResult::Reply(PONG.to_string()));
        assert_eq!(r2, AskResult::Reply("OK hello".to_string()));

        drop(server);
        assert!(!sock.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_ipc_security_lock_nofollow_socket_0600_and_max_clients() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("sec");
        let real_target = dir.join("real.lock");
        fs::write(&real_target, b"").unwrap();
        let sym_lock = dir.join("sym.lock");
        symlink(&real_target, &sym_lock).unwrap();
        assert!(InstanceLock::acquire_at(&sym_lock, Duration::from_millis(5)).is_err());

        let lp = dir.join("owned.lock");
        let _guard = InstanceLock::acquire_at(&lp, Duration::from_millis(5))
            .unwrap()
            .unwrap();
        let lmode = fs::symlink_metadata(&lp).unwrap().permissions().mode() & 0o777;
        assert_eq!(lmode, 0o600);

        let sock = dir.join("srv.sock");
        let mut server = LineServer::bind(&sock).unwrap().unwrap();
        let smode = fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(smode, 0o600);

        // Hold MAX_CLIENTS + 2 simultaneous connections; server must stay capped at MAX_CLIENTS.
        let mut held = Vec::new();
        for _ in 0..(MAX_CLIENTS + 4) {
            if let Ok(s) = UnixStream::connect(&sock) {
                held.push(s);
            }
        }
        server.poll_once(|_, _| None);
        assert!(server.client_fds().len() <= MAX_CLIENTS);
        drop(held);
        drop(server);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_peer_is_automation_fail_closed() {
        let dir = temp_dir("peer_auto");
        // pid <= 1 fails closed.
        assert!(peer_is_automation_in(&dir, 0, 500));
        assert!(peer_is_automation_in(&dir, 1, 500));
        // Missing / unreadable /proc/<pid>/environ fails closed.
        assert!(peer_is_automation_in(&dir, 100, 500));

        // Clean peer whose parent is daemon (500) -> not automation.
        let p100 = dir.join("100");
        fs::create_dir_all(&p100).unwrap();
        fs::write(p100.join("comm"), "nfua-cli\n").unwrap();
        fs::write(p100.join("environ"), b"HOME=/home/user\0NFUA_AUTOMATION=0\0").unwrap();
        fs::write(p100.join("stat"), "100 (nfua-cli) S 500 100 100 0 -1\n").unwrap();
        assert!(!peer_is_automation_in(&dir, 100, 500));

        // Peer with a built-in agent-session env var -> automation.
        let p101 = dir.join("101");
        fs::create_dir_all(&p101).unwrap();
        fs::write(p101.join("comm"), "cli\n").unwrap();
        fs::write(p101.join("environ"), b"HOME=/home/user\0CLAUDECODE=1\0").unwrap();
        fs::write(p101.join("stat"), "101 (cli) S 500 101 101 0 -1\n").unwrap();
        assert!(peer_is_automation_in(&dir, 101, 500));

        // Clean child of automation parent -> automation.
        let p102 = dir.join("102");
        fs::create_dir_all(&p102).unwrap();
        fs::write(p102.join("comm"), "sub\n").unwrap();
        fs::write(p102.join("environ"), b"HOME=/home/user\0").unwrap();
        fs::write(p102.join("stat"), "102 (sub) S 101 102 102 0 -1\n").unwrap();
        assert!(peer_is_automation_in(&dir, 102, 500));

        // Clean peer whose ancestor is root-owned display manager (unreadable environ) -> not automation.
        let p200 = dir.join("200");
        fs::create_dir_all(&p200).unwrap();
        fs::write(p200.join("comm"), "lightdm\n").unwrap();
        fs::write(p200.join("status"), "Name:\tlightdm\nUid:\t0\t0\t0\t0\n").unwrap();
        fs::write(p200.join("stat"), "200 (lightdm) S 1 200 200 0 -1\n").unwrap();
        let p201 = dir.join("201");
        fs::create_dir_all(&p201).unwrap();
        fs::write(p201.join("comm"), "xterm\n").unwrap();
        fs::write(p201.join("environ"), b"DISPLAY=:0\0").unwrap();
        fs::write(p201.join("stat"), "201 (xterm) S 200 201 201 0 -1\n").unwrap();
        assert!(!peer_is_automation_in(&dir, 201, 500));

        // Clean peer whose same-UID ancestor has missing/unreadable environ -> fails closed.
        let p300 = dir.join("300");
        fs::create_dir_all(&p300).unwrap();
        fs::write(p300.join("comm"), "helper\n").unwrap();
        fs::write(p300.join("status"), "Name:\thelper\nUid:\t1000\t1000\t1000\t1000\n").unwrap();
        fs::write(p300.join("stat"), "300 (helper) S 1 300 300 0 -1\n").unwrap();
        let p301 = dir.join("301");
        fs::create_dir_all(&p301).unwrap();
        fs::write(p301.join("comm"), "child\n").unwrap();
        fs::write(p301.join("environ"), b"DISPLAY=:0\0").unwrap();
        fs::write(p301.join("stat"), "301 (child) S 300 301 301 0 -1\n").unwrap();
        assert!(peer_is_automation_in(&dir, 301, 500));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_service_manager_needs_comm_ppid_and_cmdline() {
        let dir = temp_dir("user_systemd");
        let mk = |pid: u32, comm: &str, ppid: u32, cmdline: &[u8]| {
            let d = dir.join(pid.to_string());
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("stat"), format!("{pid} ({comm}) S {ppid} {pid} {pid} 0 -1\n")).unwrap();
            fs::write(d.join("cmdline"), cmdline).unwrap();
            d
        };
        assert!(is_user_service_manager_in(&mk(10, "systemd", 1, b"/usr/lib/systemd/systemd\0--user\0")));
        assert!(is_user_service_manager_in(&mk(11, "systemd", 1, b"/lib/systemd/systemd\0--user\0")));
        // The system instance, a renamed process, a non-init parent, or a lookalike path: no.
        assert!(!is_user_service_manager_in(&mk(12, "systemd", 1, b"/usr/lib/systemd/systemd\0--system\0")));
        assert!(!is_user_service_manager_in(&mk(13, "systemd", 1, b"/tmp/systemd\0--user\0")));
        assert!(!is_user_service_manager_in(&mk(14, "systemd", 77, b"/usr/lib/systemd/systemd\0--user\0")));
        assert!(!is_user_service_manager_in(&mk(15, "bash", 1, b"/usr/lib/systemd/systemd\0--user\0")));
        assert!(!is_user_service_manager_in(&mk(16, "systemd", 1, b"/usr/lib/systemd/systemd\0")));
        assert!(!is_user_service_manager_in(&dir.join("404")), "missing process");

        // Spoofed `comm == "systemd"` ancestor under an automation parent MUST NOT stop the walk.
        let p400 = dir.join("400");
        fs::create_dir_all(&p400).unwrap();
        fs::write(p400.join("comm"), "agent\n").unwrap();
        fs::write(p400.join("environ"), b"CLAUDECODE=1\0").unwrap();
        fs::write(p400.join("stat"), "400 (agent) S 1 400 400 0 -1\n").unwrap();

        let p401 = dir.join("401");
        fs::create_dir_all(&p401).unwrap();
        fs::write(p401.join("comm"), "systemd\n").unwrap();
        fs::write(p401.join("cmdline"), b"/tmp/spoofed\0").unwrap();
        fs::write(p401.join("environ"), b"HOME=/home/user\0").unwrap();
        fs::write(p401.join("stat"), "401 (systemd) S 400 401 401 0 -1\n").unwrap();

        let p402 = dir.join("402");
        fs::create_dir_all(&p402).unwrap();
        fs::write(p402.join("comm"), "cli\n").unwrap();
        fs::write(p402.join("environ"), b"HOME=/home/user\0").unwrap();
        fs::write(p402.join("stat"), "402 (cli) S 401 402 402 0 -1\n").unwrap();
        assert!(peer_is_automation_in(&dir, 402, 500));

        // Genuine `systemd --user` (ppid 1 + real binary + --user) stops the walk cleanly.
        let p501 = dir.join("501");
        fs::create_dir_all(&p501).unwrap();
        fs::write(p501.join("comm"), "cli\n").unwrap();
        fs::write(p501.join("environ"), b"HOME=/home/user\0").unwrap();
        fs::write(p501.join("stat"), "501 (cli) S 10 501 501 0 -1\n").unwrap();
        assert!(!peer_is_automation_in(&dir, 501, 500));

        let _ = fs::remove_dir_all(&dir);
    }
}
