//! Safety gate, test harness fence, and guarded subprocess runner.
//!
//! Mirrors `nfua_welcome/safety.py`:
//! - In an automation session (`nfua_common_rs::paths::in_automation()` or
//!   `$NFUA_WELCOME_READONLY`), changes are refused and the window opens in preview mode.
//! - Inside a test harness (`NFUA_HARNESS` / `NFUA_HIDDEN_DISPLAY`), writes must land inside
//!   `$NFUA_WELCOME_FENCE` and executed programs must come from `$NFUA_WELCOME_STANDINS`.

use nfua_common_rs::paths;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const APP: &str = "nfua-welcome";
pub const CFG_APP: &str = "welcome";
pub const DISPLAY_NAME: &str = "Welcome";
pub const VERSION: &str = "0.1.0";

pub const AGENT_GATE: &str = "Started from an automation session: Welcome only shows what it would do. Nothing is changed. To set things up, open Welcome yourself.";

#[derive(Debug, Clone)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

pub fn in_harness() -> bool {
    paths::in_test()
}

pub fn test_env(name: &str) -> Option<String> {
    if !in_harness() {
        return None;
    }
    env::var(name).ok().filter(|v| !v.is_empty())
}

pub fn in_automation_env() -> bool {
    paths::in_automation()
}

pub fn clip_str(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn gate() -> Option<String> {
    if in_automation_env() {
        return Some(AGENT_GATE.to_string());
    }
    if env::var("NFUA_WELCOME_READONLY")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
    {
        return Some("Read-only mode ($NFUA_WELCOME_READONLY): nothing is changed.".to_string());
    }
    None
}

pub fn require() -> Result<(), Refused> {
    if let Some(why) = gate() {
        return Err(Refused(why));
    }
    Ok(())
}

fn canonical_best_effort(path: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(path) {
        return c;
    }
    // Walk up until an existing ancestor can be canonicalized, then re-append tail.
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(c) = fs::canonicalize(cur) {
            let mut out = c;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        match cur.parent() {
            Some(p) if p != cur => cur = p,
            _ => return path.to_path_buf(),
        }
    }
}

fn is_inside(path: &Path, folder: &Path) -> bool {
    let real = canonical_best_effort(path);
    let base = canonical_best_effort(folder);
    real == base || real.starts_with(&base)
}

pub fn check_write(path: &Path) -> Result<(), Refused> {
    if !in_harness() {
        return Ok(());
    }
    let Some(fence) = test_env("NFUA_WELCOME_FENCE") else {
        return Err(Refused(
            "test harness without $NFUA_WELCOME_FENCE: nothing is written".to_string(),
        ));
    };
    if !is_inside(path, Path::new(&fence)) {
        return Err(Refused(format!(
            "outside the test fence: {}",
            path.display()
        )));
    }
    Ok(())
}

pub fn check_program(path: &Path) -> Result<(), Refused> {
    if !in_harness() {
        return Ok(());
    }
    let Some(standins) = test_env("NFUA_WELCOME_STANDINS") else {
        return Err(Refused(
            "test harness without $NFUA_WELCOME_STANDINS: no program is started".to_string(),
        ));
    };
    if !is_inside(path, Path::new(&standins)) {
        return Err(Refused(format!(
            "not a stand-in inside a test harness: {}",
            path.display()
        )));
    }
    Ok(())
}

pub fn which(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.is_absolute() {
        return is_executable(p).then(|| p.to_path_buf());
    }
    if in_harness() {
        if let Some(standins) = test_env("NFUA_WELCOME_STANDINS") {
            let cand = Path::new(&standins).join(name);
            if is_executable(&cand) {
                return Some(cand);
            }
        }
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

/// Resolve an NFUA OS shell command (honoring stand-ins inside a test harness).
pub fn app_command(name: &str) -> Option<PathBuf> {
    if in_harness() {
        if let Some(standins) = test_env("NFUA_WELCOME_STANDINS") {
            let cand = Path::new(&standins).join(name);
            if is_executable(&cand) {
                return Some(cand);
            }
        }
        return None;
    }
    which(name)
}

/// Environment for launched child apps (drops `NFUA_WELCOME_*` outside harness).
pub fn child_env() -> HashMap<String, String> {
    let mut map: HashMap<String, String> = env::vars().collect();
    if !in_harness() {
        map.retain(|k, _| !k.starts_with("NFUA_WELCOME_"));
    }
    map
}

pub struct RunResult {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Run a program with timeout, respecting automation gate and test harness stand-in rules.
pub fn run(argv: &[&str], timeout_secs: u64, read_only: bool) -> Result<RunResult, Refused> {
    run_with_input(argv, None, timeout_secs, read_only)
}

/// Like [`run`], but feeds `input` on the child's stdin (then closes it). Secrets such as a
/// Wi-Fi password go this way so they never appear in `/proc/<pid>/cmdline`.
pub fn run_with_input(
    argv: &[&str],
    input: Option<&[u8]>,
    timeout_secs: u64,
    read_only: bool,
) -> Result<RunResult, Refused> {
    if !read_only {
        require()?;
    }
    let Some((&first, rest)) = argv.split_first() else {
        return Ok(RunResult {
            code: 127,
            stdout: String::new(),
            stderr: "empty command".to_string(),
        });
    };
    let Some(prog) = which(first) else {
        return Ok(RunResult {
            code: 127,
            stdout: String::new(),
            stderr: format!("{first}: not found"),
        });
    };
    if let Err(e) = check_program(&prog) {
        return Ok(RunResult {
            code: 126,
            stdout: String::new(),
            stderr: e.0,
        });
    }
    let mut cmd = Command::new(&prog);
    cmd.args(rest)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return Ok(RunResult {
                code: 126,
                stdout: String::new(),
                stderr: format!("{first}: {e}"),
            });
        }
    };

    // Feed stdin from its own thread (a child that never reads must not block us), then
    // drop the pipe so the child sees EOF instead of waiting for more.
    let in_handle = match (child.stdin.take(), input) {
        (Some(mut pipe), Some(data)) => {
            let data = data.to_vec();
            Some(std::thread::spawn(move || {
                use std::io::Write;
                let _ = pipe.write_all(&data);
            }))
        }
        _ => None,
    };
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut p) = stdout_pipe {
            let _ = p.read_to_string(&mut s);
        }
        s
    });
    let err_handle = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut p) = stderr_pipe {
            let _ = p.read_to_string(&mut s);
        }
        s
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    if let Some(h) = in_handle {
        // The child has exited (or was killed), so a blocked write has failed by now.
        let _ = h.join();
    }
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    match status {
        Some(st) => Ok(RunResult {
            code: st.code().unwrap_or(1),
            stdout,
            stderr,
        }),
        None => Ok(RunResult {
            code: 124,
            stdout,
            stderr: format!("{first}: no answer after {timeout_secs} s"),
        }),
    }
}

/// Spawn a detached GUI application (gated & stand-in checked).
pub fn spawn_detached(argv: &[String]) -> Result<(), String> {
    require().map_err(|e| e.0)?;
    let Some((first, rest)) = argv.split_first() else {
        return Err("empty command".to_string());
    };
    let prog = PathBuf::from(first);
    check_program(&prog).map_err(|e| e.0)?;
    let mut cmd = Command::new(&prog);
    cmd.args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .envs(child_env())
        .current_dir(paths::home_dir());
    // SAFETY: `setsid()` is async-signal-safe and detaches the child session.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    // `setsid` detaches the session but the app is still our child: reap it when it exits so
    // every app opened from Welcome does not linger as a zombie until Welcome itself quits.
    // The thread only blocks in `waitpid` (no CPU); a failed thread spawn just skips reaping.
    let _ = std::thread::Builder::new()
        .name("reap-child".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// True when running in a live USB session (`boot=casper` in `/proc/cmdline`).
pub fn is_live_session() -> bool {
    let Ok(cmdline) = fs::read_to_string("/proc/cmdline") else {
        return false;
    };
    cmdline.split_whitespace().any(|tok| tok == "boot=casper")
}
