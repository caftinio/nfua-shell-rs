//! Agent-session guard (M-110 / M-126 UID boundary) and test fencing for System Check.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::CStr;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const MAX_DEPTH: usize = 128;

/// Load extra agent-session environment variable prefixes from the shared `automation.txt` data
/// file. The built-in prefixes are always matched by hash (see `agent_gate`).
pub fn automation_prefixes() -> Vec<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(over) = env::var("NFUA_AUTOMATION_FILE") {
        if !over.is_empty() {
            candidates.push(PathBuf::from(over));
        }
    }
    if let Ok(common) = env::var("NFUA_COMMON") {
        if !common.is_empty() {
            candidates.push(
                PathBuf::from(common)
                    .join("nfua_common")
                    .join("data")
                    .join("automation.txt"),
            );
        }
    }
    candidates.push(PathBuf::from("/usr/share/nfua/automation.txt"));
    candidates.push(PathBuf::from(
        "/usr/lib/python3/dist-packages/nfua_common/data/automation.txt",
    ));
    candidates.push(PathBuf::from(
        "/usr/local/lib/python3/dist-packages/nfua_common/data/automation.txt",
    ));

    let mut prefixes = Vec::new();
    for cand in candidates {
        if let Ok(text) = fs::read_to_string(&cand) {
            for line in text.lines() {
                let body = line.split('#').next().unwrap_or("").trim();
                if let Some(rest) = body.strip_prefix("prefix ") {
                    let p = rest.trim();
                    if !p.is_empty() && !prefixes.iter().any(|x| x == p) {
                        prefixes.push(p.to_string());
                    }
                }
            }
            if !prefixes.is_empty() {
                return prefixes;
            }
        }
    }
    Vec::new()
}

pub fn is_marker_key(name: &str, prefixes: &[String]) -> bool {
    if name == "NFUA_AUTOMATION"
        || name == nfua_common_rs::agent_gate::READONLY_VAR
        || nfua_common_rs::agent_gate::is_agent_env_key(name.as_bytes())
    {
        return true;
    }
    prefixes.iter().any(|p| name.starts_with(p.as_str()))
}

pub fn marker_keys_from_map(env_map: &HashMap<String, String>) -> Vec<String> {
    let prefixes = automation_prefixes();
    let mut out: Vec<String> = env_map
        .iter()
        .filter(|(k, v)| {
            if k.as_str() == "NFUA_AUTOMATION" || k.as_str() == nfua_common_rs::agent_gate::READONLY_VAR {
                !v.is_empty() && v.as_str() != "0"
            } else {
                is_marker_key(k, &prefixes)
            }
        })
        .map(|(k, _)| k.clone())
        .collect();
    out.sort();
    out
}

pub fn marker_keys_now() -> Vec<String> {
    let map: HashMap<String, String> = env::vars().collect();
    marker_keys_from_map(&map)
}

pub fn env_bytes_keys(raw: &[u8]) -> Vec<String> {
    let prefixes = automation_prefixes();
    let mut out = Vec::new();
    for item in raw.split(|&b| b == 0) {
        if item.is_empty() {
            continue;
        }
        let mut parts = item.splitn(2, |&b| b == b'=');
        let k_bytes = parts.next().unwrap_or(&[]);
        let v_bytes = parts.next().unwrap_or(&[]);
        let k = String::from_utf8_lossy(k_bytes);
        if k == "NFUA_AUTOMATION" || k == nfua_common_rs::agent_gate::READONLY_VAR {
            if !v_bytes.is_empty() && v_bytes != b"0" {
                out.push(k.into_owned());
            }
        } else if is_marker_key(&k, &prefixes) {
            out.push(k.into_owned());
        }
    }
    out
}

#[allow(dead_code)]
pub fn agent_session(env_map: Option<&HashMap<String, String>>) -> bool {
    match env_map {
        Some(m) => !marker_keys_from_map(m).is_empty(),
        None => !marker_keys_now().is_empty(),
    }
}

pub fn in_harness(env_map: Option<&HashMap<String, String>>) -> bool {
    let check = |k: &str| -> bool {
        match env_map {
            Some(m) => m.get(k).map(|v| !v.is_empty()).unwrap_or(false),
            None => env::var(k).map(|v| !v.is_empty()).unwrap_or(false),
        }
    };
    check("NFUA_TEST_NO_ROOT") || check("NFUA_TEST_SUDO_SHIM")
}

fn parse_stat_comm_ppid(raw: &[u8]) -> Option<(Vec<u8>, i32)> {
    let lp = raw.iter().position(|&b| b == b'(')?;
    let rp = raw.iter().rposition(|&b| b == b')')?;
    if rp < lp {
        return None;
    }
    let comm = raw[lp + 1..rp].to_vec();
    let tail = String::from_utf8_lossy(&raw[rp + 1..]);
    let ppid = tail.split_whitespace().nth(1)?.parse::<i32>().ok()?;
    Some((comm, ppid))
}

fn is_user_systemd(base: &Path) -> bool {
    let Ok(stat) = fs::read(base.join("stat")) else {
        return false;
    };
    let Some((comm, ppid)) = parse_stat_comm_ppid(&stat) else {
        return false;
    };
    if ppid != 1 || comm != b"systemd" {
        return false;
    }
    let Ok(cmd) = fs::read(base.join("cmdline")) else {
        return false;
    };
    let args: Vec<&[u8]> = cmd.split(|&b| b == 0).collect();
    args.len() >= 2
        && (args[0] == b"/usr/lib/systemd/systemd" || args[0] == b"/lib/systemd/systemd")
        && args[1] == b"--user"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeCheck {
    Clean,
    Marked(i32),
    Unreadable,
}

/// Fail-closed `/proc` ancestor walk mirroring `nfua_common.automation.in_tree` (including M-126 UID boundary).
pub fn in_tree(start_pid: i32, stop_pid: i32, proc_root: &Path, euid: u32) -> TreeCheck {
    if start_pid <= 0 {
        return TreeCheck::Unreadable;
    }
    let mut pid = start_pid;
    let mut seen = 0usize;
    while pid > 1 && pid != stop_pid {
        if seen >= MAX_DEPTH {
            return TreeCheck::Unreadable;
        }
        seen += 1;
        let base = proc_root.join(pid.to_string());
        match fs::read(base.join("environ")) {
            Ok(env_bytes) => {
                let Ok(stat_bytes) = fs::read(base.join("stat")) else {
                    return TreeCheck::Unreadable;
                };
                let Some((_comm, ppid)) = parse_stat_comm_ppid(&stat_bytes) else {
                    return TreeCheck::Unreadable;
                };
                if !env_bytes_keys(&env_bytes).is_empty() {
                    return TreeCheck::Marked(pid);
                }
                if ppid <= 0 {
                    return TreeCheck::Unreadable;
                }
                pid = ppid;
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                if euid != 0 {
                    let Ok(meta) = fs::metadata(&base) else {
                        return TreeCheck::Unreadable;
                    };
                    if meta.uid() != euid || is_user_systemd(&base) {
                        return TreeCheck::Clean;
                    }
                    let Ok(stat_bytes) = fs::read(base.join("stat")) else {
                        return TreeCheck::Unreadable;
                    };
                    let Some((_comm, ppid)) = parse_stat_comm_ppid(&stat_bytes) else {
                        return TreeCheck::Unreadable;
                    };
                    if ppid <= 1 {
                        return TreeCheck::Unreadable;
                    }
                    pid = ppid;
                } else {
                    return TreeCheck::Unreadable;
                }
            }
            Err(_) => return TreeCheck::Unreadable,
        }
    }
    TreeCheck::Clean
}

pub fn gate_with(
    env_map: Option<&HashMap<String, String>>,
    root: bool,
    proc_root: &Path,
) -> Option<String> {
    let keys = match env_map {
        Some(m) => marker_keys_from_map(m),
        None => marker_keys_now(),
    };
    if !keys.is_empty() {
        return Some(format!(
            "Started from an agent session ({}): system fixes, restarts, timer toggles, and boot-test triggers are disabled.",
            keys.join(", ")
        ));
    }
    let readonly = match env_map {
        Some(m) => m
            .get("NFUA_SYSCHECK_READONLY")
            .map(|v| !v.is_empty())
            .unwrap_or(false),
        None => env::var("NFUA_SYSCHECK_READONLY")
            .map(|v| !v.is_empty())
            .unwrap_or(false),
    };
    if readonly {
        return Some("Read-only mode ($NFUA_SYSCHECK_READONLY): nothing is changed.".into());
    }
    if in_harness(env_map) {
        return Some("Test harness mode: system mutations are disabled.".into());
    }
    if root {
        let pid = std::process::id() as i32;
        let euid = unsafe { libc::geteuid() };
        match in_tree(pid, 1, proc_root, euid) {
            TreeCheck::Clean => {}
            TreeCheck::Unreadable => {
                return Some(
                    "Could not verify process ancestor chain (/proc): refusing privileged action (fail closed)."
                        .into(),
                );
            }
            TreeCheck::Marked(hit) => {
                return Some(format!(
                    "Ancestor process {hit} runs inside an agent session: refusing privileged action."
                ));
            }
        }
    }
    None
}

pub fn gate(root: bool) -> Option<String> {
    gate_with(None, root, Path::new("/proc"))
}

pub fn gate_pid_in(pid: u32, proc_root: &Path, euid: u32) -> Option<String> {
    if pid <= 1 || pid > i32::MAX as u32 {
        return Some(format!(
            "Could not verify caller PID {pid}: refusing system change (fail closed)."
        ));
    }
    match in_tree(pid as i32, 1, proc_root, euid) {
        TreeCheck::Clean => None,
        TreeCheck::Marked(hit) => Some(format!(
            "Caller process {pid} (ancestor {hit}) runs inside an agent session: refused."
        )),
        TreeCheck::Unreadable => Some(format!(
            "Could not verify caller process {pid}: refusing system change."
        )),
    }
}

pub fn gate_pid(pid: u32) -> Option<String> {
    let euid = unsafe { libc::geteuid() };
    gate_pid_in(pid, Path::new("/proc"), euid)
}

pub fn real_user_home() -> Option<PathBuf> {
    let uid = unsafe { libc::getuid() };
    let pw = unsafe { libc::getpwuid(uid) };
    if pw.is_null() {
        return None;
    }
    let dir_ptr = unsafe { (*pw).pw_dir };
    if dir_ptr.is_null() {
        return None;
    }
    let dir = unsafe { CStr::from_ptr(dir_ptr) }.to_string_lossy().into_owned();
    if dir.is_empty() {
        return None;
    }
    let pb = PathBuf::from(&dir);
    Some(fs::canonicalize(&pb).unwrap_or(pb))
}

pub fn can_write_config(target_path: &Path) -> bool {
    if gate(false).is_none() {
        return true;
    }
    let Some(real_home) = real_user_home() else {
        return false;
    };
    let abs = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(target_path)
    };
    let tp = fs::canonicalize(&abs).unwrap_or_else(|_| {
        if let Some(par) = abs.parent() {
            if let Ok(cp) = fs::canonicalize(par) {
                if let Some(name) = abs.file_name() {
                    return cp.join(name);
                }
            }
        }
        abs
    });
    if tp != real_home && !tp.starts_with(&real_home) {
        return true;
    }
    let cache = real_home.join(".cache");
    if let Ok(rel) = tp.strip_prefix(&cache) {
        if let Some(first) = rel.components().next() {
            if first
                .as_os_str()
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("test")
            {
                return true;
            }
        }
    }
    false
}

pub fn test_root() -> Option<i32> {
    let raw = env::var("NFUA_SYSCHECK_TEST_ROOT").ok()?;
    let trimmed = raw.trim();
    if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
        trimmed.parse::<i32>().ok()
    } else {
        None
    }
}

pub fn may_signal_pid(pid: i32) -> bool {
    if let Some(tr) = test_root() {
        return descends(pid, tr);
    }
    gate(false).is_none()
}

fn descends(pid: i32, root_pid: i32) -> bool {
    let mut seen = HashSet::new();
    let mut cur = pid;
    while cur > 1 && !seen.contains(&cur) && seen.len() < 512 {
        if cur == root_pid {
            return true;
        }
        seen.insert(cur);
        let Ok(raw) = fs::read(format!("/proc/{cur}/stat")) else {
            return false;
        };
        let Some((_comm, ppid)) = parse_stat_comm_ppid(&raw) else {
            return false;
        };
        cur = ppid;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_pid_fails_closed_on_zero_and_walks_ancestors() {
        let dir = std::env::temp_dir().join(format!("nfua-syscheck-gatepid-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // PID 0 and PID 1 must fail closed.
        assert!(gate_pid(0).is_some(), "gate_pid(0) must fail closed");
        assert!(gate_pid_in(0, &dir, 1000).is_some());
        assert!(gate_pid_in(1, &dir, 1000).is_some());

        // Clean child whose ancestor carries an agent env var must be blocked via ancestor walk.
        let p100 = dir.join("100");
        fs::create_dir_all(&p100).unwrap();
        fs::write(p100.join("environ"), b"CLAUDECODE=1\0").unwrap();
        fs::write(p100.join("stat"), "100 (agent) S 1 100 100 0 -1\n").unwrap();

        let p101 = dir.join("101");
        fs::create_dir_all(&p101).unwrap();
        fs::write(p101.join("environ"), b"HOME=/home/user\0").unwrap();
        fs::write(p101.join("stat"), "101 (child) S 100 101 101 0 -1\n").unwrap();

        let refused = gate_pid_in(101, &dir, 1000).expect("ancestor agent session must refuse");
        assert!(refused.contains("100"));

        // Clean process with clean ancestor up to init passes.
        let p200 = dir.join("200");
        fs::create_dir_all(&p200).unwrap();
        fs::write(p200.join("environ"), b"HOME=/home/user\0").unwrap();
        fs::write(p200.join("stat"), "200 (app) S 1 200 200 0 -1\n").unwrap();
        assert!(gate_pid_in(200, &dir, 1000).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
