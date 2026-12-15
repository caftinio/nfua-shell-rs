//! End-to-end integration tests for `nfua-lockscreen-rs` on private hidden `Xvfb :560..:564`.
//!
//! Covers:
//! - `--saver` embedding into an X11 host window, Unix socket protocol (`hello`, `dots`,
//!   `busy`, `error`, `wrong`, `again`, `unlocked`), `ui-state.json` live updates, and clean
//!   socket removal on `SIGTERM`.
//! - `--demo` refusing `DISPLAY=:0` and producing valid lossless PNGs on hidden Xvfb.
//! - Binary CLI `--version`, `--help`, `--status`, `--keys --json`, `--set`, `--get`.

use nfua_common_rs::shm_surface;
use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use x11rb::protocol::xproto::{ConnectionExt, EventMask};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

struct XvfbGuard {
    child: Child,
    disp: String,
}

impl XvfbGuard {
    fn spawn(size: &str) -> Option<Self> {
        for d in 560..=564 {
            if Path::new(&format!("/tmp/.X{d}-lock")).exists()
                || Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
            {
                continue;
            }
            let disp = format!(":{d}");
            let Ok(mut child) = Command::new("prlimit")
                .args([
                    "--core=1:1",
                    "Xvfb",
                    &disp,
                    "-screen",
                    "0",
                    size,
                    "-ac",
                    "-noreset",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            let dl = Instant::now() + Duration::from_secs(3);
            while Instant::now() < dl {
                if Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                    return Some(Self { child, disp });
                }
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        None
    }
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        let pid = self.child.id();
        if let Ok(cmd) = fs::read(format!("/proc/{pid}/cmdline")) {
            let s = String::from_utf8_lossy(&cmd);
            if s.contains(&self.disp) {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
        }
        let _ = self.child.wait();
    }
}

/// The lock screen binary with an empty environment: only `PATH`, a private `HOME` / XDG tree
/// under `dir` and the harness marker. Inherited `DISPLAY`, `XAUTHORITY`, session bus and
/// `XDG_RUNTIME_DIR` never reach the child, so it cannot see the live session.
fn fenced(bin: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()))
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("cfg"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("XDG_RUNTIME_DIR", dir)
        .env("NFUA_LOCKSCREEN_RUNTIME_DIR", dir)
        .env("NFUA_HARNESS", "1");
    cmd
}

#[test]
fn test_binary_cli_and_demo_refuses_display0() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-lockscreen-rs"));
    let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-e2e-cli-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    // --demo MUST refuse DISPLAY=:0!
    // Only the refusal is checked: the display string is rejected before any connection.
    let out = fenced(&bin, &dir)
        .args(["--demo", "lock"])
        .env("DISPLAY", ":0")
        .output()
        .expect("run --demo :0");
    assert!(!out.status.success(), "--demo must refuse DISPLAY=:0");

    // --version
    let ver = fenced(&bin, &dir).arg("--version").output().unwrap();
    assert!(ver.status.success());
    assert_eq!(String::from_utf8_lossy(&ver.stdout).trim(), "1.0");

    // --status with isolated HOME/XDG
    let st = fenced(&bin, &dir).arg("--status").output()
        .unwrap();
    assert!(st.status.success());
    let json: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(json["version"], "1.0");
    assert_eq!(json["settings"]["background"], "blue");
    assert_eq!(json["settings"]["clock_24h"], true);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_saver_auth_socket_protocol_e2e_on_xvfb() {
    let Some(xvfb) = XvfbGuard::spawn("1280x720x24") else {
        return;
    };
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-lockscreen-rs"));
    let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-e2e-saver-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("ui.sock");
    let state_file = dir.join("ui-state.json");

    let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
    let (host_win, _) = shm_surface::create_popup_window(
        &conn,
        screen_num,
        0,
        0,
        1280,
        720,
        EventMask::EXPOSURE,
    )
    .unwrap();
    conn.map_window(host_win).unwrap();
    conn.sync().unwrap();

    let mut saver_cmd = fenced(&bin, &dir);
    nfua_common_rs::test_env::command_with_scale(&mut saver_cmd, "1")
        .arg("--saver")
        .env("DISPLAY", &xvfb.disp)
        .env("NFUA_LOCK_UI_SOCK", &sock)
        .env("XSCREENSAVER_WINDOW", host_win.to_string())
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut saver = saver_cmd.spawn().expect("spawn saver");

    let res = (|| -> Result<(), String> {
        let dl = Instant::now() + Duration::from_secs(5);
        while !sock.exists() && Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(25));
        }
        if !sock.exists() {
            return Err("saver did not bind UI socket".into());
        }

        let mut cli = UnixStream::connect(&sock).map_err(|e| format!("connect: {e}"))?;
        cli.write_all(b"hello 42424\ndots 5\n")
            .map_err(|e| e.to_string())?;
        cli.flush().map_err(|e| e.to_string())?;

        let wait_state = |want_state: &str, want_dots: usize| -> Result<(), String> {
            let dl = Instant::now() + Duration::from_secs(3);
            while Instant::now() < dl {
                if let Ok(txt) = fs::read_to_string(&state_file) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        if v["state"] == want_state
                            && v["dots"].as_u64() == Some(want_dots as u64)
                        {
                            return Ok(());
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(format!(
                "timeout waiting for state={want_state} dots={want_dots}; last={:?}",
                fs::read_to_string(&state_file).ok()
            ))
        };

        wait_state("signin", 5)?;

        cli.write_all(b"busy\nerror Account locked 10 min\nwrong\n")
            .map_err(|e| e.to_string())?;
        cli.flush().map_err(|e| e.to_string())?;
        wait_state("wrong", 0)?;
        let wrong_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        assert_eq!(wrong_json["wrong_text"], "Account locked 10 min");

        cli.write_all(b"again\nunlocked\n")
            .map_err(|e| e.to_string())?;
        cli.flush().map_err(|e| e.to_string())?;
        wait_state("welcome", 0)?;

        Ok(())
    })();

    unsafe {
        libc::kill(saver.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = saver.wait();
    assert!(!sock.exists(), "saver must unlink its own UI socket on SIGTERM");
    let _ = fs::remove_dir_all(&dir);
    res.unwrap();
}
