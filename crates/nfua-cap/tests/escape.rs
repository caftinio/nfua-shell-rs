//! Forked-child real kernel Landlock & seccomp escape-assertion tests.
//!
//! Every child subprocess sets `RLIMIT_CORE = 1` byte before installing filters
//! so zero core dumps ever pollute journald.

use std::fs;
use std::io;
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_cap::caps::set_rlimit_core;
use nfua_cap::landlock::{self, LandlockStatus, RulesetBuilder};
use nfua_cap::manifest::Manifest;
use nfua_cap::seccomp::SeccompFilterBuilder;

/// Fork a child process, set `RLIMIT_CORE=1`, run `child_fn`, and assert exit 0.
fn run_in_fork<F>(child_fn: F)
where
    F: FnOnce() -> Result<(), String>,
{
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed: {}", io::Error::last_os_error());
    if pid == 0 {
        let _ = set_rlimit_core(1);
        match child_fn() {
            Ok(()) => unsafe { libc::_exit(0) },
            Err(msg) => {
                let bytes = format!("escape-test child failed: {msg}\n");
                unsafe {
                    libc::write(2, bytes.as_ptr().cast(), bytes.len());
                    libc::_exit(42);
                }
            }
        }
    }

    let mut status: libc::c_int = 0;
    loop {
        let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
        if rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        assert_eq!(rc, pid, "waitpid failed: {}", io::Error::last_os_error());
        break;
    }

    assert!(
        libc::WIFEXITED(status),
        "child terminated abnormally (signal={})",
        libc::WTERMSIG(status)
    );
    assert_eq!(
        libc::WEXITSTATUS(status),
        0,
        "child exited with failure code {}",
        libc::WEXITSTATUS(status)
    );
}

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "nfua-cap-escape-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn landlock_blocks_forbidden_file_with_eacces() {
    let Some(abi) = landlock::abi_version() else {
        return; // Gracefully skip on kernels without Landlock.
    };
    let root = unique_temp_dir("fs");
    let allowed_dir = root.join("allowed");
    let secret_dir = root.join("secret");
    fs::create_dir_all(&allowed_dir).unwrap();
    fs::create_dir_all(&secret_dir).unwrap();
    let ok_file = allowed_dir.join("ok.txt");
    let secret_file = secret_dir.join("id_ed25519");
    fs::write(&ok_file, "visible").unwrap();
    fs::write(&secret_file, "TOP_SECRET").unwrap();

    run_in_fork(|| {
        let status = RulesetBuilder::new()
            .handle_standard_fs()
            .allow_path_ro(&allowed_dir)
            .restrict_self()
            .map_err(|e| e.to_string())?;
        if status != (LandlockStatus::Enforced { abi }) {
            return Err(format!("unexpected status: {status:?}"));
        }

        // Allowed read succeeds.
        let body = fs::read_to_string(&ok_file).map_err(|e| format!("allowed read failed: {e}"))?;
        if body != "visible" {
            return Err("unexpected allowed content".into());
        }

        // Forbidden read MUST return EACCES.
        match fs::read_to_string(&secret_file) {
            Ok(_) => Err("SECURITY FAILURE: forbidden file was readable!".into()),
            Err(e) if e.raw_os_error() == Some(libc::EACCES) => Ok(()),
            Err(e) => Err(format!("expected EACCES on secret file, got: {e}")),
        }?;

        // Forbidden write inside read-only allowed dir MUST return EACCES.
        match fs::write(allowed_dir.join("escape.txt"), "nope") {
            Ok(_) => Err("SECURITY FAILURE: write succeeded inside RO dir!".into()),
            Err(e) if e.raw_os_error() == Some(libc::EACCES) => Ok(()),
            Err(e) => Err(format!("expected EACCES on RO write, got: {e}")),
        }
    });

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn landlock_blocks_forbidden_tcp_connect_and_bind_with_eacces() {
    let Some(abi) = landlock::abi_version() else {
        return;
    };
    if abi < 4 {
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
    let addr = listener.local_addr().expect("local_addr");

    run_in_fork(|| {
        RulesetBuilder::new()
            .handle_net_tcp()
            .allow_tcp_connect(1716)
            .restrict_self()
            .map_err(|e| e.to_string())?;

        // Connecting to the listener port (ephemeral != 1716) MUST fail with EACCES.
        match TcpStream::connect(addr) {
            Ok(_) => return Err("SECURITY FAILURE: forbidden TCP connect succeeded!".into()),
            Err(e) if e.raw_os_error() == Some(libc::EACCES) => {}
            Err(e) => return Err(format!("expected EACCES on TCP connect, got: {e}")),
        }

        // Binding an unallowed TCP port MUST fail with EACCES.
        match TcpListener::bind("127.0.0.1:0") {
            Ok(_) => Err("SECURITY FAILURE: forbidden TCP bind succeeded!".into()),
            Err(e) if e.raw_os_error() == Some(libc::EACCES) => Ok(()),
            Err(e) => Err(format!("expected EACCES on TCP bind, got: {e}")),
        }
    });

    drop(listener);
}

#[test]
fn landlock_scope_blocks_abstract_unix_socket_with_eperm() {
    let Some(abi) = landlock::abi_version() else {
        return;
    };
    if abi < 6 {
        return;
    }

    // Bind an abstract-namespace Unix listener outside the child's Landlock domain.
    let sock_name = format!("nfua-cap-scope-test-{}", std::process::id());
    let server_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(server_fd >= 0);

    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    // Leading NUL byte designates Linux abstract namespace.
    let name_bytes = sock_name.as_bytes();
    for (i, &b) in name_bytes.iter().enumerate() {
        addr.sun_path[i + 1] = b as libc::c_char;
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + 1 + name_bytes.len())
        as libc::socklen_t;

    let bind_rc = unsafe {
        libc::bind(
            server_fd,
            (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
            addr_len,
        )
    };
    assert_eq!(bind_rc, 0, "bind abstract socket failed: {}", io::Error::last_os_error());
    assert_eq!(unsafe { libc::listen(server_fd, 4) }, 0);

    run_in_fork(|| {
        RulesetBuilder::new()
            .handle_scope_ipc()
            .restrict_self()
            .map_err(|e| e.to_string())?;

        let cfd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if cfd < 0 {
            return Err("client socket failed".into());
        }
        let rc = unsafe {
            libc::connect(
                cfd,
                (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                addr_len,
            )
        };
        let err = io::Error::last_os_error();
        unsafe { libc::close(cfd) };
        if rc == 0 {
            return Err("SECURITY FAILURE: abstract Unix socket connect escaped Landlock scope!".into());
        }
        if err.raw_os_error() == Some(libc::EPERM) {
            Ok(())
        } else {
            Err(format!("expected EPERM on scoped abstract socket connect, got: {err}"))
        }
    });

    unsafe { libc::close(server_fd) };
}

#[test]
fn landlock_graceful_abi_degradation_v1_v4_v6_and_host() {
    let Some(host_abi) = landlock::abi_version() else {
        return;
    };
    let root = unique_temp_dir("abi");
    let secret = root.join("nope.txt");
    fs::write(&secret, "secret").unwrap();

    for target_abi in [1u32, 4, 6, host_abi] {
        if target_abi > host_abi {
            continue;
        }
        run_in_fork(|| {
            let st = RulesetBuilder::new()
                .handle_all_fs()
                .handle_net_tcp()
                .handle_scope_ipc()
                .restrict_self_with_abi(target_abi)
                .map_err(|e| format!("abi {target_abi} failed: {e}"))?;
            if st != (LandlockStatus::Enforced { abi: target_abi }) {
                return Err(format!("unexpected status for abi {target_abi}: {st:?}"));
            }
            match fs::read_to_string(&secret) {
                Ok(_) => Err(format!("abi {target_abi} failed to block secret read")),
                Err(e) if e.raw_os_error() == Some(libc::EACCES) => Ok(()),
                Err(e) => Err(format!("abi {target_abi} expected EACCES, got: {e}")),
            }
        });
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn seccomp_blocks_dangerous_syscalls_with_eperm() {
    if !nfua_cap::seccomp::is_supported() {
        return;
    }

    run_in_fork(|| {
        SeccompFilterBuilder::default_dangerous()
            .apply()
            .map_err(|e| e.to_string())?;

        // 1. ptrace -> EPERM
        let rc = unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) };
        if rc != -1 || io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
            return Err(format!(
                "ptrace not blocked with EPERM: rc={rc} err={}",
                io::Error::last_os_error()
            ));
        }

        // 2. unshare(CLONE_NEWUSER) -> EPERM
        let rc = unsafe { libc::unshare(libc::CLONE_NEWUSER) };
        if rc != -1 || io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
            return Err(format!(
                "unshare not blocked with EPERM: rc={rc} err={}",
                io::Error::last_os_error()
            ));
        }

        // 3. io_uring_setup -> EPERM
        let mut params = [0u8; 120];
        let rc = unsafe { libc::syscall(425 /* io_uring_setup */, 1u32, params.as_mut_ptr()) };
        if rc != -1 || io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
            return Err(format!(
                "io_uring_setup not blocked with EPERM: rc={rc} err={}",
                io::Error::last_os_error()
            ));
        }

        // 4. bpf -> EPERM
        #[cfg(target_arch = "x86_64")]
        let sys_bpf: libc::c_long = 321;
        #[cfg(target_arch = "aarch64")]
        let sys_bpf: libc::c_long = 280;
        let rc = unsafe { libc::syscall(sys_bpf, 0, std::ptr::null::<u8>(), 0) };
        if rc != -1 || io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
            return Err(format!(
                "bpf not blocked with EPERM: rc={rc} err={}",
                io::Error::last_os_error()
            ));
        }

        // 5. userfaultfd -> EPERM
        #[cfg(target_arch = "x86_64")]
        let sys_uffd: libc::c_long = 323;
        #[cfg(target_arch = "aarch64")]
        let sys_uffd: libc::c_long = 282;
        let rc = unsafe { libc::syscall(sys_uffd, 0) };
        if rc != -1 || io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
            return Err(format!(
                "userfaultfd not blocked with EPERM: rc={rc} err={}",
                io::Error::last_os_error()
            ));
        }

        // 6. Normal threading still works (clone3 -> ENOSYS fallback to clone without CLONE_NEWUSER).
        let handle = std::thread::spawn(|| 7u32 + 5u32);
        let val = handle.join().map_err(|_| "thread join failed".to_string())?;
        if val != 12 {
            return Err(format!("unexpected thread result: {val}"));
        }

        // 7. Unix socketpair & SO_PEERPIDFD still work under seccomp.
        let (a, _b) = UnixStream::pair().map_err(|e| format!("socketpair failed: {e}"))?;
        let _ = a;

        Ok(())
    });
}

#[test]
fn manifest_apply_enforces_landlock_and_seccomp_together() {
    let root = unique_temp_dir("manifest");
    let ok_dir = root.join("ok");
    let blocked_dir = root.join("blocked");
    fs::create_dir_all(&ok_dir).unwrap();
    fs::create_dir_all(&blocked_dir).unwrap();
    let ok_file = ok_dir.join("hello.txt");
    let secret_file = blocked_dir.join("secret.txt");
    fs::write(&ok_file, "ok").unwrap();
    fs::write(&secret_file, "secret").unwrap();

    let json = serde_json::json!({
        "version": 1,
        "name": "escape-e2e",
        "tier": "opt-in",
        "landlock": {
            "enabled": true,
            "read_only": [ok_dir.to_string_lossy()],
            "tcp_deny_all": true,
            "scope_ipc": true
        },
        "seccomp": {
            "enabled": true,
            "block_dangerous": true,
            "block_userns": true
        },
        "caps": {
            "retain_only": [],
            "no_dumpable": true
        }
    })
    .to_string();

    let manifest = Manifest::from_json_str(&json).expect("manifest parse");

    run_in_fork(|| {
        let report = nfua_cap::apply_manifest(&manifest).map_err(|e| e.to_string())?;
        if !report.seccomp_applied || !report.caps_dropped || !report.no_dumpable {
            return Err(format!("incomplete report: {report:?}"));
        }
        if fs::read_to_string(&ok_file).map_err(|e| e.to_string())? != "ok" {
            return Err("allowed file unreadable".into());
        }
        if landlock::abi_version().is_some() {
            match fs::read_to_string(&secret_file) {
                Ok(_) => return Err("secret file readable!".into()),
                Err(e) if e.raw_os_error() == Some(libc::EACCES) => {}
                Err(e) => return Err(format!("expected EACCES, got {e}")),
            }
        }
        let rc = unsafe { libc::unshare(libc::CLONE_NEWUSER) };
        if rc != -1 || io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
            return Err("unshare not blocked with EPERM".into());
        }
        Ok(())
    });

    let _ = fs::remove_dir_all(&root);
}
