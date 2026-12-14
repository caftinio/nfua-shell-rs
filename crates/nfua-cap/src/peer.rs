//! Race-free Unix domain socket peer credentials using `SO_PEERPIDFD` (Linux 6.5+)
//! with automatic fallback to `SO_PEERCRED`.

use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use crate::CapError;

/// Linux `SO_PEERPIDFD` socket option (`asm-generic/socket.h`).
pub const SO_PEERPIDFD: libc::c_int = 77;

/// Peer credentials resolved from a connected `AF_UNIX` socket.
#[derive(Debug)]
pub struct PeerCred {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
    /// Race-free PID file descriptor from `SO_PEERPIDFD` (when supported by kernel).
    pub pidfd: Option<OwnedFd>,
}

/// Extended peer provenance metadata verified against the peer's `pidfd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
    pub has_pidfd: bool,
    pub exe_dev_ino: Option<(u64, u64)>,
    pub cgroup: Option<String>,
    pub is_automation_session: bool,
}

impl PeerCred {
    /// Returns `true` if the peer process is still alive (no PID reuse).
    /// When `pidfd` is present, checks `poll(pidfd, POLLIN)` — a pidfd becomes
    /// readable only once the target process has exited.
    pub fn is_alive(&self) -> bool {
        let Some(ref fd) = self.pidfd else {
            return self.pid > 0 && unsafe { libc::kill(self.pid as libc::pid_t, 0) } == 0;
        };
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        rc == 0
    }

    /// Resolve race-free provenance metadata (`exe (dev, ino)`, `cgroup`, and
    /// automation/agent-session flag). Fails closed with `Err` if `pidfd` shows
    /// the peer exited during `/proc` inspection (eliminating PID-reuse races).
    pub fn resolve_identity(&self) -> Result<PeerIdentity, CapError> {
        if self.pid == 0 {
            return Err(CapError::Peer("invalid peer PID 0".into()));
        }
        let proc_dir = PathBuf::from(format!("/proc/{}", self.pid));
        let exe_dev_ino = fs::metadata(proc_dir.join("exe"))
            .ok()
            .map(|m| (m.dev(), m.ino()));
        let cgroup = fs::read_to_string(proc_dir.join("cgroup"))
            .ok()
            .map(|s| s.trim().to_string());
        let is_automation_session = detect_automation_env(&proc_dir);

        if self.pidfd.is_some() && !self.is_alive() {
            return Err(CapError::Peer(format!(
                "peer PID {} exited during provenance check (PID-reuse guard)",
                self.pid
            )));
        }

        Ok(PeerIdentity {
            pid: self.pid,
            uid: self.uid,
            gid: self.gid,
            has_pidfd: self.pidfd.is_some(),
            exe_dev_ino,
            cgroup,
            is_automation_session,
        })
    }
}

/// Extract `(pid, uid, gid)` and `SO_PEERPIDFD` from a connected `AF_UNIX` socket.
pub fn peer_cred(sock_fd: RawFd) -> Result<PeerCred, CapError> {
    let mut ucred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut ucred_len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            sock_fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut ucred as *mut libc::ucred).cast::<libc::c_void>(),
            &mut ucred_len,
        )
    };
    if rc != 0 {
        return Err(CapError::Peer(format!(
            "getsockopt(SO_PEERCRED) failed: {}",
            io::Error::last_os_error()
        )));
    }
    if ucred.pid <= 0 {
        return Err(CapError::Peer("SO_PEERCRED returned non-positive PID".into()));
    }

    let mut raw_pidfd: libc::c_int = -1;
    let mut pidfd_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let pidfd_rc = unsafe {
        libc::getsockopt(
            sock_fd,
            libc::SOL_SOCKET,
            SO_PEERPIDFD,
            (&mut raw_pidfd as *mut libc::c_int).cast::<libc::c_void>(),
            &mut pidfd_len,
        )
    };
    let pidfd = if pidfd_rc == 0 && raw_pidfd >= 0 {
        // Ensure CLOEXEC on the returned pidfd.
        unsafe {
            libc::fcntl(raw_pidfd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        Some(unsafe { OwnedFd::from_raw_fd(raw_pidfd) })
    } else {
        None
    };

    Ok(PeerCred {
        pid: ucred.pid as u32,
        uid: ucred.uid,
        gid: ucred.gid,
        pidfd,
    })
}

/// Probe whether the running kernel supports `SO_PEERPIDFD`.
pub fn peerpidfd_supported() -> bool {
    let Ok((s1, _s2)) = std::os::unix::net::UnixStream::pair() else {
        return false;
    };
    peer_cred(s1.as_raw_fd())
        .map(|c| c.pidfd.is_some())
        .unwrap_or(false)
}

fn detect_automation_env(proc_dir: &std::path::Path) -> bool {
    let Ok(bytes) = fs::read(proc_dir.join("environ")) else {
        return false;
    };
    bytes.split(|&b| b == 0).any(|entry| {
        entry.starts_with(b"CLAUDE")
            || entry.starts_with(b"ANTIGRAVITY")
            || entry.starts_with(b"AGY_")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn unix_socketpair_returns_peer_cred_and_identity() {
        let (a, _b) = UnixStream::pair().expect("socketpair");
        let cred = peer_cred(a.as_raw_fd()).expect("peer_cred");
        assert_eq!(cred.pid, std::process::id());
        assert_eq!(cred.uid, unsafe { libc::geteuid() });
        assert_eq!(cred.gid, unsafe { libc::getegid() });
        assert!(cred.is_alive());
        let id = cred.resolve_identity().expect("resolve_identity");
        assert_eq!(id.pid, std::process::id());
        assert!(id.exe_dev_ino.is_some());
    }
}
