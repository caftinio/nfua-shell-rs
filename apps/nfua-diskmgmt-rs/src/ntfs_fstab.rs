//! Client for the `io.github.nfuaos.DiskMgmt1` root helper (NTFS Fast Startup /
//! hibernation safety probing, NTFS driver selection `ntfs3` vs `ntfs-3g`, and
//! `/etc/fstab` automatic startup mounting), plus live block-device hotplug
//! monitoring (`udevadm monitor --udev --subsystem-match=block`).

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::CString;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use serde_json::{json, Value};
use zbus::proxy::MethodFlags;

use crate::actions::{in_harness, mutation_gate, verify_standin_bus_socket};
use crate::model::{Layout, Volume};
use crate::usbwriter;

pub const HELPER_BUS: &str = "io.github.nfuaos.DiskMgmt1";
pub const HELPER_OBJ: &str = "/io/github/nfuaos/DiskMgmt1";
pub const HELPER_IFACE: &str = "io.github.nfuaos.DiskMgmt1";

pub const MOUNT_OPTIONS_DEFAULT: &str = "/etc/udisks2/mount_options.conf";
pub const FSTAB_DEFAULT: &str = "/etc/fstab";
pub const AUTOMOUNT_DIR: &str = "/mnt/nfua-disks";
#[allow(dead_code)]
pub const AUTOMOUNT_OPTS: &str = "nofail,nosuid,nodev,x-systemd.device-timeout=5s,x-gvfs-show";

const CRITICAL_MOUNTS: &[&str] = &[
    "/", "/boot", "/boot/efi", "/efi", "/usr", "/var", "/home", "/opt", "/srv", "/tmp", "/root",
    "/proc", "/sys", "/dev", "/run", "/snap", "/nix",
];

const MOUNTABLE_FS: &[&str] = &[
    "ext4", "ext3", "ext2", "btrfs", "xfs", "f2fs", "ntfs", "ntfs3", "exfat", "vfat", "iso9660",
    "udf", "hfsplus", "apfs",
];

pub const TITLE_FAST: &str = "The other OS didn't fully shut down (Fast Startup)";
pub const MSG_HIBERNATED: &str = "The other OS didn't fully shut down (Fast Startup). Opened read-only, so nothing it still keeps open on this drive gets damaged.";
pub const MSG_UNCLEAN: &str = "The other OS didn't fully shut down (Fast Startup, or it stopped without shutting down). Opened read-only, so the changes it still has to write are not lost.";
pub const MSG_DIRTY: &str = "This drive is marked as needing a check (the other OS was not shut down cleanly, or the drive was unplugged while in use). It opens normally; Check and Repair fixes the usual problems.";
pub const MSG_STILL_RW: &str = "The other OS didn't fully shut down (Fast Startup), but this drive is open with write access. Don't change files on it: unmount it, start that OS and shut it down fully.";
pub const LINK_FAST: &str = "How to turn Fast Startup off";
pub const HOW_TO: &str = "To use this drive normally, the other OS has to shut down fully:\n\
• Once: in that OS, hold Shift while you click Start > Power > Shut down.\n\
• For good: open Power Options > Choose what the power buttons do > Change settings that are currently unavailable, clear \"Turn on fast startup (recommended)\" and click Save changes.\n\
• If you chose Hibernate there: start that OS and shut it down instead.\n\
Then start this system again and open the drive: it opens with write access.";
pub const HOW_TO_DIRTY: &str = "Check and Repair (Disk Management, right-click the volume) runs ntfsfix: it resets the journal and clears the \"needs a check\" mark.";

// ---------------------------------------------------------------------------
// Helper D-Bus Connection & Calls (io.github.nfuaos.DiskMgmt1)
// ---------------------------------------------------------------------------

pub fn helper_bus_address() -> Option<String> {
    env::var("NFUA_DISKMGMT_HELPER_BUS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn open_helper_connection() -> Result<zbus::blocking::Connection, String> {
    if let Some(addr) = helper_bus_address() {
        verify_standin_bus_socket(&addr, "helper")?;
        return zbus::blocking::connection::Builder::address(addr.as_str())
            .map_err(|e| format!("invalid helper bus address: {e}"))?
            .build()
            .map_err(|e| format!("could not connect to stand-in helper bus: {e}"));
    }
    if in_harness() {
        return Err("inside a test harness the real helper is never contacted".into());
    }
    zbus::blocking::Connection::system()
        .map_err(|e| format!("Could not connect to system D-Bus for DiskMgmt1: {e}"))
}

fn format_helper_error(err: &zbus::Error) -> String {
    let raw = err.to_string();
    if raw.contains("ServiceUnknown") || raw.contains("NameHasNoOwner") {
        return "The Disk Management helper is not installed: re-run the NFUA OS system setup.".into();
    }
    if raw.contains("NotAuthorized") && raw.contains("Dismissed") {
        return "Authentication was cancelled.".into();
    }
    if raw.contains("NotAuthorized") || raw.contains("AuthFailed") {
        return "Not authorized to apply this system change.".into();
    }
    if let Some((_, msg)) = raw.split_once(": ") {
        msg.trim().to_string()
    } else {
        raw
    }
}

pub fn helper_call<B>(method: &str, body: &B, interactive: bool) -> Result<Value, String>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    let conn = open_helper_connection()?;
    let json_str: String = if !interactive {
        let reply = conn
            .call_method(Some(HELPER_BUS), HELPER_OBJ, Some(HELPER_IFACE), method, body)
            .map_err(|e| format_helper_error(&e))?;
        reply
            .body()
            .deserialize::<String>()
            .map_err(|e| format!("invalid reply from {method}: {e}"))?
    } else {
        let proxy = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(&conn)
            .destination(HELPER_BUS)
            .map_err(|e| e.to_string())?
            .path(HELPER_OBJ)
            .map_err(|e| e.to_string())?
            .interface(HELPER_IFACE)
            .map_err(|e| e.to_string())?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .map_err(|e| e.to_string())?;
        proxy
            .call_with_flags::<_, _, String>(method, MethodFlags::AllowInteractiveAuth.into(), body)
            .map_err(|e| format_helper_error(&e))?
            .ok_or_else(|| format!("empty reply from {method}"))?
    };
    serde_json::from_str(&json_str)
        .map_err(|e| format!("invalid JSON from DiskMgmt1.{method}: {e}"))
}

// ---------------------------------------------------------------------------
// NTFS Fast Startup / Hibernation Probing
// ---------------------------------------------------------------------------

pub fn is_ntfs(v: &Volume) -> bool {
    matches!(v.fstype.as_str(), "ntfs" | "ntfs3")
}

pub fn hiber_magic_state(magic: &[u8], size: u64) -> bool {
    let is_magic = matches!(magic, b"hibr" | b"HIBR" | b"rstr" | b"RSTR");
    is_magic || (size > 0 && size < 4096)
}

fn unescape_mountinfo(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

pub fn read_mount_options(path_override: Option<&Path>) -> HashMap<String, (HashSet<String>, String)> {
    let env_path = env::var("NFUA_DISKMGMT_MOUNTINFO_FILE")
        .ok()
        .filter(|s| !s.is_empty());
    let path = path_override
        .map(PathBuf::from)
        .or_else(|| env_path.map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/proc/self/mountinfo"));
    let mut out = HashMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return out;
    };
    for line in text.lines() {
        let Some((head, tail)) = line.split_once(" - ") else {
            continue;
        };
        let parts: Vec<&str> = head.split_whitespace().collect();
        if parts.len() < 6 {
            continue;
        }
        let mp = unescape_mountinfo(parts[4]);
        let opts: HashSet<String> = parts[5].split(',').map(str::to_string).collect();
        let fstype = tail.split_whitespace().next().unwrap_or("").to_string();
        out.insert(mp, (opts, fstype));
    }
    out
}

pub fn hiberfil_of_mount(top: &Path) -> (Option<bool>, Option<bool>) {
    let Ok(rd) = fs::read_dir(top) else {
        return (None, None);
    };
    let mut found: Option<PathBuf> = None;
    for entry in rd.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .eq_ignore_ascii_case("hiberfil.sys")
        {
            found = Some(entry.path());
            break;
        }
    }
    let Some(path) = found else {
        return (Some(false), Some(false));
    };
    let Ok(meta) = fs::metadata(&path) else {
        return (Some(true), None);
    };
    let size = meta.len();
    let mut buf = [0u8; 4];
    let Ok(mut f) = fs::File::open(&path) else {
        return (Some(true), None);
    };
    let n = f.read(&mut buf).unwrap_or(0);
    (Some(true), Some(hiber_magic_state(&buf[..n], size)))
}

#[derive(Debug, Clone)]
pub struct NtfsState {
    pub state: String,
    pub mounted: bool,
    pub read_only: bool,
    pub read_only_mount: Option<bool>,
    pub driver: String,
    pub message: String,
    pub how_to: String,
    pub link: String,
    pub repair: bool,
    pub error: String,
}

impl NtfsState {
    pub fn mount_request(&self) -> Vec<Option<Value>> {
        if self.read_only {
            if ntfs3g_installed() {
                vec![
                    Some(json!({"fstype": "ntfs", "options": "ro"})),
                    Some(json!({"options": "ro"})),
                ]
            } else {
                vec![Some(json!({"options": "ro"})), None]
            }
        } else {
            vec![Some(json!({})), None]
        }
    }
}

pub fn probe_ntfs(device: &str) -> Value {
    match helper_call("ProbeNtfs", &(device,), false) {
        Ok(v) => v,
        Err(e) => json!({"state": "unknown", "error": e}),
    }
}

pub fn ntfs_state_for_volume(v: &Volume) -> Option<NtfsState> {
    if !is_ntfs(v) {
        return None;
    }
    if v.mounted() {
        let mp = v.mount_point();
        let mounts = read_mount_options(None);
        let (opts, fstype) = mounts
            .get(mp)
            .cloned()
            .unwrap_or_else(|| (HashSet::new(), String::new()));
        let ro = opts.contains("ro");
        let (_present, hib) = hiberfil_of_mount(Path::new(mp));
        let hibernated = hib.unwrap_or(false);
        let state = if hibernated { "hibernated" } else { "mounted" }.to_string();
        let read_only = state == "hibernated" || state == "unclean";
        let message = if hibernated {
            if ro { MSG_HIBERNATED } else { MSG_STILL_RW }.to_string()
        } else {
            String::new()
        };
        let how_to = if hibernated { HOW_TO.to_string() } else { String::new() };
        let link = if read_only { LINK_FAST.to_string() } else { String::new() };
        return Some(NtfsState {
            state,
            mounted: true,
            read_only,
            read_only_mount: Some(ro),
            driver: fstype,
            message,
            how_to,
            link,
            repair: false,
            error: String::new(),
        });
    }

    let raw = probe_ntfs(&v.path);
    let state = raw
        .get("state")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();
    let read_only = matches!(state.as_str(), "hibernated" | "unclean");
    let message = raw
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| match state.as_str() {
            "hibernated" => MSG_HIBERNATED.into(),
            "unclean" => MSG_UNCLEAN.into(),
            "dirty" => MSG_DIRTY.into(),
            _ => String::new(),
        });
    let how_to = raw
        .get("how_to")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if read_only {
                HOW_TO.into()
            } else if state == "dirty" {
                HOW_TO_DIRTY.into()
            } else {
                String::new()
            }
        });
    let link = if read_only { LINK_FAST.into() } else { String::new() };
    let repair = matches!(state.as_str(), "unclean" | "dirty");
    let error = raw
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some(NtfsState {
        state,
        mounted: false,
        read_only,
        read_only_mount: None,
        driver: String::new(),
        message,
        how_to,
        link,
        repair,
        error,
    })
}

pub fn explorer_hook(lay: &Layout, target: &str) -> Option<Value> {
    let item = lay.find(target).or_else(|| lay.item(target))?;
    let crate::model::ItemRef::Volume(v) = item else {
        return None;
    };
    if !is_ntfs(v) {
        return Some(json!({
            "device": v.path,
            "name": v.name(),
            "fstype": v.fstype,
            "ntfs": false,
            "mounted": v.mounted(),
            "mount_point": v.mount_point(),
            "state": "not-ntfs",
            "read_only": false,
            "message": "",
            "how_to": "",
            "link": "",
            "repair": false,
        }));
    }
    let st = ntfs_state_for_volume(v)?;
    let mount_opts = if v.mounted() {
        Value::Null
    } else {
        json!(st.mount_request())
    };
    Some(json!({
        "device": v.path,
        "name": v.name(),
        "fstype": v.fstype,
        "ntfs": true,
        "mounted": v.mounted(),
        "mount_point": v.mount_point(),
        "state": st.state,
        "mounted": st.mounted,
        "driver": st.driver,
        "read_only": st.read_only,
        "read_only_mount": st.read_only_mount,
        "message": st.message,
        "how_to": st.how_to,
        "link": st.link,
        "repair": st.repair,
        "mount_options": mount_opts,
        "error": st.error,
    }))
}

// ---------------------------------------------------------------------------
// NTFS Driver Selection (`ntfs3` vs `ntfs-3g`)
// ---------------------------------------------------------------------------

pub fn mount_options_path() -> PathBuf {
    env::var("NFUA_DISKMGMT_MOUNT_OPTIONS")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(MOUNT_OPTIONS_DEFAULT))
}

pub fn ntfs3g_installed() -> bool {
    if let Ok(forced) = env::var("NFUA_DISKMGMT_NTFS3G") {
        if !forced.is_empty() {
            return forced == "1";
        }
    }
    ["/sbin/mount.ntfs-3g", "/usr/sbin/mount.ntfs-3g", "/usr/bin/ntfs-3g"]
        .iter()
        .any(|p| Path::new(p).exists())
}

pub fn read_driver_from_text(text: Option<&str>) -> String {
    let Some(raw) = text else {
        return "ntfs3".into();
    };
    let mut section = String::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
            section = trimmed[1..trimmed.len() - 1].trim().to_string();
            continue;
        }
        if section == "defaults" {
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == "ntfs_drivers" {
                    let first = v.split(',').next().unwrap_or("").trim();
                    if matches!(first, "ntfs" | "ntfs-3g" | "fuseblk") {
                        return "ntfs-3g".into();
                    }
                    return "ntfs3".into();
                }
            }
        }
    }
    "ntfs3".into()
}

#[derive(Debug, Clone)]
pub struct NtfsDriverInfo {
    pub driver: String,
    pub file: String,
    pub exists: bool,
    pub base: String,
    pub ntfs3g: bool,
    pub error: Option<String>,
}

impl NtfsDriverInfo {
    pub fn as_json(&self) -> Value {
        let mut obj = json!({
            "driver": self.driver,
            "file": self.file,
            "exists": self.exists,
            "base": self.base,
            "ntfs3g": self.ntfs3g,
        });
        if let Some(ref e) = self.error {
            obj["error"] = json!(e);
        }
        obj
    }
}

pub fn driver_info() -> NtfsDriverInfo {
    let p = mount_options_path();
    let file = p.to_string_lossy().into_owned();
    let ntfs3g = ntfs3g_installed();
    match fs::read(&p) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            NtfsDriverInfo {
                driver: read_driver_from_text(Some(&text)),
                file,
                exists: true,
                base: usbwriter::sha256_bytes(&bytes),
                ntfs3g,
                error: None,
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => NtfsDriverInfo {
            driver: "ntfs3".into(),
            file,
            exists: false,
            base: String::new(),
            ntfs3g,
            error: None,
        },
        Err(e) => NtfsDriverInfo {
            driver: "ntfs3".into(),
            file,
            exists: false,
            base: String::new(),
            ntfs3g,
            error: Some(e.to_string()),
        },
    }
}

pub fn helper_mutation_gate() -> Option<String> {
    if env::var("NFUA_DISKMGMT_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some("Read-only mode ($NFUA_DISKMGMT_READONLY): nothing is changed.".into());
    }
    if helper_bus_address().is_some() {
        return None;
    }
    mutation_gate()
}

pub fn set_ntfs_driver(driver: &str, base: &str) -> Result<String, String> {
    if !matches!(driver, "ntfs3" | "ntfs-3g") {
        return Err(format!("Unknown driver {driver:?}."));
    }
    if driver == "ntfs-3g" && !ntfs3g_installed() {
        return Err("ntfs-3g is not installed (package ntfs-3g).".into());
    }
    if let Some(why) = helper_mutation_gate() {
        return Err(why);
    }
    let res = helper_call("SetNtfsDriver", &(driver, base), true)?;
    let changed = res.get("changed").and_then(Value::as_bool).unwrap_or(true);
    if !changed {
        Ok(format!("Nothing to change: udisks already uses {driver}."))
    } else {
        Ok(format!(
            "NTFS volumes now mount with {driver}. Volumes mounted already keep their driver until they are mounted again."
        ))
    }
}

// ---------------------------------------------------------------------------
// `/etc/fstab` Automatic Startup Mounting
// ---------------------------------------------------------------------------

pub fn fstab_path() -> PathBuf {
    env::var("NFUA_DISKMGMT_FSTAB")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(FSTAB_DEFAULT))
}

fn validate_uuid(uuid: &str) -> Result<(), String> {
    if uuid.is_empty() || uuid.len() > 64 {
        return Err("Invalid file system UUID.".into());
    }
    if !uuid
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!("Invalid characters in UUID {uuid:?}."));
    }
    Ok(())
}

pub fn automount_eligible_why(v: &Volume) -> Option<String> {
    if v.disk_is_rom {
        return Some("Optical drives do not support fixed startup mounts.".into());
    }
    if !v.refuse.is_empty() {
        return Some(format!("System volume: {}.", v.refuse));
    }
    if v.is_efi() {
        return Some("EFI System Partitions are managed by the system.".into());
    }
    if v.swap || v.fstype == "swap" {
        return Some("Swap partitions are managed by the system.".into());
    }
    if v.fstype == "crypto_LUKS" {
        return Some("Encrypted volumes must be unlocked before mounting.".into());
    }
    if !MOUNTABLE_FS.contains(&v.fstype.as_str()) {
        return Some(format!(
            "No mountable file system ({}).",
            if v.fs_name().is_empty() {
                "none".into()
            } else {
                v.fs_name()
            }
        ));
    }
    if v.uuid.is_empty() {
        return Some("This volume has no file system UUID (format it first).".into());
    }
    if let Err(e) = validate_uuid(&v.uuid) {
        return Some(e);
    }
    None
}

pub fn slug_for_volume(v: &Volume, used_mounts: &HashSet<String>) -> String {
    let raw = v.label.trim();
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    slug = slug
        .replace("..", "-")
        .trim_matches(|c| matches!(c, '.' | '-' | '_'))
        .to_string();
    if slug.is_empty() || !slug.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false) {
        slug = if !v.uuid.is_empty() {
            v.uuid.clone()
        } else if !v.kname.is_empty() {
            v.kname.clone()
        } else {
            "disk".into()
        };
    }
    if slug.len() > 110 {
        slug.truncate(110);
    }
    slug = slug
        .trim_matches(|c| matches!(c, '.' | '-' | '_'))
        .to_string();
    if slug.is_empty() {
        slug = "disk".into();
    }

    let mut cand = slug.clone();
    if used_mounts.contains(&format!("{AUTOMOUNT_DIR}/{cand}")) {
        let base_prefix: String = slug.chars().take(96).collect();
        let suf_src = if !v.uuid.is_empty() {
            v.uuid.as_str()
        } else if !v.kname.is_empty() {
            v.kname.as_str()
        } else {
            "1"
        };
        let suffix: String = suf_src.chars().take(8).collect();
        cand = format!("{base_prefix}-{suffix}")
            .trim_matches(|c| matches!(c, '.' | '-' | '_'))
            .to_string();
    }
    let mut idx = 2usize;
    while used_mounts.contains(&format!("{AUTOMOUNT_DIR}/{cand}")) {
        let base_prefix: String = slug.chars().take(96).collect();
        cand = format!("{base_prefix}-{idx}");
        idx += 1;
    }
    cand
}

fn match_uuid_fsname(fsname: &str, uuid: &str) -> bool {
    if uuid.is_empty() {
        return false;
    }
    let Some((k, val)) = fsname.split_once('=') else {
        return false;
    };
    if !k.eq_ignore_ascii_case("UUID") {
        return false;
    }
    val.trim_matches(|c| c == '"' || c == '\'')
        .eq_ignore_ascii_case(uuid)
}

#[derive(Debug, Clone)]
pub struct AutomountStatus {
    pub eligible: bool,
    pub why: String,
    pub enabled: bool,
    pub mountpoint: String,
    pub base: String,
    pub critical: bool,
    pub custom_dir: Option<String>,
}

fn read_local_fstab_state(uuid: &str) -> (bool, String, Option<String>, bool, String, HashMap<String, String>) {
    let p = fstab_path();
    let Ok(bytes) = fs::read(&p) else {
        return (false, String::new(), None, false, String::new(), HashMap::new());
    };
    let base = usbwriter::sha256_bytes(&bytes);
    let text = String::from_utf8_lossy(&bytes);
    let mut enabled = false;
    let mut mp_found = String::new();
    let mut custom_dir: Option<String> = None;
    let mut critical = false;
    let mut used_mounts = HashMap::new();
    let auto_prefix = format!("{AUTOMOUNT_DIR}/");

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let fsname = unescape_mountinfo(parts[0]);
        let dir = unescape_mountinfo(parts[1]);
        let fstype = parts.get(2).copied().unwrap_or("auto");
        used_mounts.insert(dir.clone(), fsname.clone());
        if match_uuid_fsname(&fsname, uuid) {
            if CRITICAL_MOUNTS.contains(&dir.as_str())
                || fstype == "swap"
                || matches!(dir.as_str(), "swap" | "none")
            {
                critical = true;
            }
            if dir.starts_with(&auto_prefix) {
                enabled = true;
                mp_found = dir;
            } else {
                custom_dir = Some(dir);
            }
        }
    }
    (enabled, mp_found, custom_dir, critical, base, used_mounts)
}

pub fn automount_status(v: &Volume, allow_helper: bool) -> AutomountStatus {
    let mut why = automount_eligible_why(v).unwrap_or_default();
    let uuid = v.uuid.as_str();

    let (enabled, configured_mp, custom_dir, critical, base, used_map) =
        if allow_helper && why.is_empty() && helper_bus_address().is_some() {
            if let Ok(raw) = helper_call("GetFstabAutomount", &(uuid,), false) {
                let en = raw.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                let mp = raw
                    .get("mountpoint")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let cust = raw
                    .get("custom")
                    .and_then(|c| c.get("dir"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let crit = raw.get("critical").and_then(Value::as_bool).unwrap_or(false);
                let b = raw
                    .get("base")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let mut um = HashMap::new();
                if let Some(obj) = raw.get("used_mounts").and_then(Value::as_object) {
                    for (k, val) in obj {
                        if let Some(s) = val.as_str() {
                            um.insert(k.clone(), s.to_string());
                        }
                    }
                }
                (en, mp, cust, crit, b, um)
            } else {
                read_local_fstab_state(if why.is_empty() { uuid } else { "" })
            }
        } else {
            read_local_fstab_state(if why.is_empty() { uuid } else { "" })
        };

    let used_others: HashSet<String> = used_map
        .into_iter()
        .filter(|(_, fs)| !match_uuid_fsname(fs, uuid))
        .map(|(mp, _)| mp)
        .collect();
    let proposed = if why.is_empty() {
        format!("{AUTOMOUNT_DIR}/{}", slug_for_volume(v, &used_others))
    } else {
        String::new()
    };
    if let Some(ref cdir) = custom_dir {
        if why.is_empty() {
            why = format!(
                "Already configured in /etc/fstab at {cdir} (manage in Change Drive Letter and Paths...)."
            );
        }
    }
    if critical && why.is_empty() {
        why = "Critical system or swap mount cannot be modified here.".into();
    }
    AutomountStatus {
        eligible: why.is_empty(),
        why,
        enabled,
        mountpoint: if !configured_mp.is_empty() {
            configured_mp
        } else {
            proposed
        },
        base,
        critical,
        custom_dir,
    }
}

pub fn set_fstab_automount(v: &Volume, enabled: bool) -> Result<String, String> {
    if let Some(why) = automount_eligible_why(v) {
        return Err(why);
    }
    if let Some(why) = helper_mutation_gate() {
        return Err(why);
    }
    let st = automount_status(v, true);
    if st.critical {
        return Err("Refused: critical system or swap mount cannot be modified.".into());
    }
    if enabled && st.custom_dir.is_some() {
        return Err(st.why);
    }
    let mp = if enabled { st.mountpoint.as_str() } else { "" };
    let res = helper_call(
        "SetFstabAutomount",
        &(v.uuid.as_str(), mp, enabled, st.base.as_str()),
        true,
    )?;
    let changed = res.get("changed").and_then(Value::as_bool).unwrap_or(true);
    let actual_mp = res
        .get("mountpoint")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(mp);
    if !changed {
        if enabled {
            Ok(format!(
                "{} is already configured to mount automatically at {actual_mp}.",
                v.name()
            ))
        } else {
            Ok(format!(
                "{} was not configured for automatic startup mounting.",
                v.name()
            ))
        }
    } else if enabled {
        Ok(format!(
            "{} will mount automatically at startup under {actual_mp}.",
            v.name()
        ))
    } else {
        Ok(format!("Removed automatic startup mount for {}.", v.name()))
    }
}

// ---------------------------------------------------------------------------
// Pure `/etc/fstab` Parser & Root-Owned Mount Detection (for games & apps)
// ---------------------------------------------------------------------------

pub const AUTOMOUNT_STATUS_ENABLED: &str = "Enabled (fstab)";
pub const AUTOMOUNT_STATUS_NOT_CONFIGURED: &str =
    "Not configured (manual mount — game libraries on this drive won't appear after reboot)";
pub const ROOT_OWNED_MOUNT_TIP: &str =
    "Mount root is root-owned — Steam hides it from auto-detect unless you pick a user-writable subfolder (e.g. Games) or set ownership.";

/// One non-comment entry parsed from `/etc/fstab`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FstabEntry {
    pub spec: String,
    pub mount_point: String,
    pub fstype: String,
    pub options: Vec<String>,
    pub noauto: bool,
}

/// Pure, testable `/etc/fstab` parser: extracts active mount lines, skipping comments and
/// blank lines, unescaping `\040` / `\011` / `\012` / `\134`, and flagging `noauto` entries.
pub fn parse_fstab_mounts(content: &str) -> Vec<FstabEntry> {
    let mut entries = Vec::new();
    for raw in content.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        if cols.len() < 3 {
            continue;
        }
        let spec = unescape_mountinfo(cols[0]);
        let mount_point = unescape_mountinfo(cols[1]);
        let fstype = cols[2].to_string();
        let options: Vec<String> = cols
            .get(3)
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|o| !o.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let noauto = options.iter().any(|o| o == "noauto");
        entries.push(FstabEntry {
            spec,
            mount_point,
            fstype,
            options,
            noauto,
        });
    }
    entries
}

/// Read and parse the active fstab file (`$NFUA_DISKMGMT_FSTAB` or `/etc/fstab`).
pub fn read_fstab_mounts() -> Vec<FstabEntry> {
    let p = fstab_path();
    fs::read_to_string(&p)
        .map(|s| parse_fstab_mounts(&s))
        .unwrap_or_default()
}

/// True for standard internal data partition filesystems that users store games/apps on.
pub fn is_internal_data_fs(fstype: &str) -> bool {
    matches!(
        fstype,
        "ext4" | "ext3" | "ext2" | "btrfs" | "xfs" | "f2fs" | "ntfs" | "ntfs3" | "exfat"
    )
}

fn strip_fstab_quotes(s: &str) -> &str {
    s.trim().trim_matches(|c| c == '"' || c == '\'')
}

/// Match a volume against parsed `/etc/fstab` entries by `UUID=`, `PARTUUID=`, `LABEL=`,
/// `/dev/disk/by-uuid/...`, `/dev/disk/by-label/...`, or direct device path (`/dev/sdXn`).
/// Ignores `noauto` and `swap` entries.
pub fn find_volume_fstab_entry<'a>(v: &Volume, entries: &'a [FstabEntry]) -> Option<&'a FstabEntry> {
    for e in entries {
        if e.noauto || e.fstype == "swap" || matches!(e.mount_point.as_str(), "swap" | "none") {
            continue;
        }
        let spec = e.spec.as_str();
        if let Some((k, raw_val)) = spec.split_once('=') {
            let val = strip_fstab_quotes(raw_val);
            if k.eq_ignore_ascii_case("UUID")
                && !v.uuid.is_empty()
                && val.eq_ignore_ascii_case(&v.uuid)
            {
                return Some(e);
            }
            if k.eq_ignore_ascii_case("PARTUUID")
                && !v.partuuid.is_empty()
                && val.eq_ignore_ascii_case(&v.partuuid)
            {
                return Some(e);
            }
            if k.eq_ignore_ascii_case("LABEL") && !v.label.is_empty() && val == v.label {
                return Some(e);
            }
        } else {
            if !v.path.is_empty() && spec == v.path {
                return Some(e);
            }
            if !v.uuid.is_empty() {
                if let Some(rest) = spec.strip_prefix("/dev/disk/by-uuid/") {
                    if rest.eq_ignore_ascii_case(&v.uuid) {
                        return Some(e);
                    }
                }
            }
            if !v.label.is_empty() {
                if let Some(rest) = spec.strip_prefix("/dev/disk/by-label/") {
                    if rest == v.label {
                        return Some(e);
                    }
                }
            }
        }
    }
    None
}

/// Human-facing status text for the `"Auto-mount at boot"` row in Volume Properties / Details.
pub fn automount_status_line(v: &Volume, entries: &[FstabEntry]) -> String {
    if find_volume_fstab_entry(v, entries).is_some() {
        return AUTOMOUNT_STATUS_ENABLED.to_string();
    }
    if !v.refuse.is_empty() || v.is_efi() || v.swap {
        return "Managed by system".to_string();
    }
    if v.disk_removable || v.disk_is_rom {
        return "Removable media (mounts when plugged in)".to_string();
    }
    if !is_internal_data_fs(&v.fstype) {
        return "Not applicable".to_string();
    }
    AUTOMOUNT_STATUS_NOT_CONFIGURED.to_string()
}

/// Pure predicate for whether a mount root is root-owned and not writable by the current user.
pub fn is_mount_root_owned_and_unwritable_for(
    owner_uid: u32,
    current_uid: u32,
    writable_by_current: bool,
) -> bool {
    owner_uid == 0 && current_uid != 0 && !writable_by_current
}

/// Check live filesystem metadata + `access(W_OK)` for a mounted partition root.
pub fn is_mount_root_owned_and_unwritable(mount_point: &Path) -> bool {
    let Ok(meta) = fs::metadata(mount_point) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    // SAFETY: `geteuid` is always safe and side-effect free.
    let current_uid = unsafe { libc::geteuid() };
    let writable = CString::new(mount_point.as_os_str().as_encoded_bytes())
        .map(|c| {
            // SAFETY: valid NUL-terminated path passed to read-only `access(W_OK)`.
            unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
        })
        .unwrap_or(false);
    is_mount_root_owned_and_unwritable_for(meta.uid(), current_uid, writable)
}

/// Returns the root-owned warning tip when a mounted non-system data partition's root
/// directory is owned by `root` and not user-writable.
pub fn root_owned_warning_for_volume(v: &Volume) -> Option<&'static str> {
    if !v.mounted() || v.protected() || v.is_efi() || v.swap || v.disk_is_rom {
        return None;
    }
    let mp = v.mount_point();
    if mp.is_empty() {
        return None;
    }
    if is_mount_root_owned_and_unwritable(Path::new(mp)) {
        Some(ROOT_OWNED_MOUNT_TIP)
    } else {
        None
    }
}

/// Read-only dry-run preview describing what enabling/disabling auto-mount at boot would do.
pub fn automount_dry_run_preview(v: &Volume, enabled: bool) -> String {
    if let Some(why) = automount_eligible_why(v) {
        return format!("Refused: {why}");
    }
    let st = automount_status(v, false);
    if enabled {
        format!(
            "Dry run — would add /etc/fstab entry:\nUUID={} {} auto {AUTOMOUNT_OPTS} 0 2",
            v.uuid, st.mountpoint
        )
    } else {
        format!(
            "Dry run — would remove /etc/fstab startup mount entry for UUID={} ({}).",
            v.uuid, st.mountpoint
        )
    }
}

// ---------------------------------------------------------------------------
// Live Block-Device Hotplug Monitor (`udevadm monitor --udev --subsystem-match=block`)
// ---------------------------------------------------------------------------

pub struct UdevHotplugMonitor {
    rx: mpsc::Receiver<()>,
    stop: Arc<AtomicBool>,
    child_pid: Arc<AtomicI32>,
}

impl UdevHotplugMonitor {
    /// `waker` (if any) is poked after each hotplug event so the main loop wakes at once.
    pub fn start(waker: Option<crate::Waker>) -> Option<Self> {
        let mut child = Command::new("udevadm")
            .args(["monitor", "--udev", "--subsystem-match=block"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        let pid = child.id() as i32;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let child_pid = Arc::new(AtomicI32::new(pid));
        let child_pid_bg = Arc::clone(&child_pid);
        let (tx, rx) = mpsc::channel::<()>();

        let _ = thread::Builder::new()
            .name("diskmgmt-udev".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                while !stop_bg.load(Ordering::SeqCst) {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let t = line.trim_start();
                            if t.starts_with("UDEV")
                                && (t.contains(" add ")
                                    || t.contains(" remove ")
                                    || t.contains(" change "))
                            {
                                let _ = tx.send(());
                                if let Some(w) = &waker {
                                    w.wake();
                                }
                            }
                        }
                    }
                }
                let _ = child.wait();
                child_pid_bg.store(0, Ordering::SeqCst);
            });

        Some(Self {
            rx,
            stop,
            child_pid,
        })
    }

    /// Drains any pending hotplug events and returns `true` if at least one arrived.
    pub fn drain_triggered(&self) -> bool {
        let mut saw = false;
        while self.rx.try_recv().is_ok() {
            saw = true;
        }
        saw
    }
}

impl Drop for UdevHotplugMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let pid = self.child_pid.swap(0, Ordering::SeqCst);
        if pid > 0 {
            // SAFETY: Terminate only our own spawned `udevadm monitor` child by exact PID.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::VolumeContents;

    fn sample_data_vol(uuid: &str, label: &str, path: &str, fstype: &str) -> Volume {
        Volume {
            id: "sdb1".into(),
            kname: "sdb1".into(),
            path: path.into(),
            disk_id: "sdb".into(),
            disk_number: 1,
            disk_pttype: "gpt".into(),
            disk_removable: false,
            disk_is_rom: false,
            disk_refuse: String::new(),
            disk_model: "Data SSD".into(),
            disk_boots: String::new(),
            size: 2_000_000_000_000,
            start: Some(2048),
            fstype: fstype.into(),
            fsver: String::new(),
            label: label.into(),
            uuid: uuid.into(),
            partuuid: "part-uuid-99".into(),
            parttype: String::new(),
            parttypename: String::new(),
            partflags: String::new(),
            mounts: vec!["/run/media/user/kubuntu_qvo".into()],
            held_mounts: Vec::new(),
            held_paths: Vec::new(),
            held_swap: false,
            fsavail: Some(500_000_000_000),
            fssize: Some(2_000_000_000_000),
            number: 1,
            whole_disk: false,
            letter: String::new(),
            flags: Vec::new(),
            swap: false,
            refuse: String::new(),
            danger: Vec::new(),
            contents: VolumeContents::default(),
            mount_why: String::new(),
            unmount_why: String::new(),
        }
    }

    #[test]
    fn test_parse_fstab_mounts_and_volume_matching() {
        let sample = "\
# /etc/fstab: static file system information.
UUID=aaaa-1111 / ext4 errors=remount-ro 0 1
UUID=bbbb-2222 /mnt/nfua-disks/Games ext4 nofail,nosuid,nodev,x-gvfs-show 0 2
LABEL=Media\\040Drive /mnt/media ntfs3 defaults,nofail 0 0
/dev/sdc1 /mnt/extra xfs defaults 0 2
UUID=cccc-3333 /mnt/manual ext4 noauto,user 0 0
UUID=dddd-4444 none swap sw 0 0
";
        let entries = parse_fstab_mounts(sample);
        assert_eq!(entries.len(), 6);
        assert_eq!(entries[2].spec, "LABEL=Media Drive");
        assert!(entries[4].noauto);

        // Matched by UUID (case-insensitive)
        let v_uuid = sample_data_vol("BBBB-2222", "Games", "/dev/sdb1", "ext4");
        assert!(find_volume_fstab_entry(&v_uuid, &entries).is_some());
        assert_eq!(automount_status_line(&v_uuid, &entries), AUTOMOUNT_STATUS_ENABLED);

        // Matched by LABEL=
        let v_label = sample_data_vol("9999-9999", "Media Drive", "/dev/sdd1", "ntfs3");
        assert!(find_volume_fstab_entry(&v_label, &entries).is_some());
        assert_eq!(automount_status_line(&v_label, &entries), AUTOMOUNT_STATUS_ENABLED);

        // Matched by device path
        let v_dev = sample_data_vol("8888-8888", "", "/dev/sdc1", "xfs");
        assert!(find_volume_fstab_entry(&v_dev, &entries).is_some());
        assert_eq!(automount_status_line(&v_dev, &entries), AUTOMOUNT_STATUS_ENABLED);

        // `noauto` entry does NOT count as auto-mounted at boot!
        let v_noauto = sample_data_vol("cccc-3333", "Manual", "/dev/sde1", "ext4");
        assert!(find_volume_fstab_entry(&v_noauto, &entries).is_none());
        assert_eq!(
            automount_status_line(&v_noauto, &entries),
            AUTOMOUNT_STATUS_NOT_CONFIGURED
        );

        // Unconfigured internal data drive shows clear manual-mount warning
        let v_unconf = sample_data_vol("eeee-5555", "kubuntu_qvo", "/dev/sdf1", "ext4");
        assert_eq!(
            automount_status_line(&v_unconf, &entries),
            AUTOMOUNT_STATUS_NOT_CONFIGURED
        );
        let preview = automount_dry_run_preview(&v_unconf, true);
        assert!(preview.contains("Dry run"));
        assert!(preview.contains("UUID=eeee-5555"));
    }

    #[test]
    fn test_root_owned_mount_warning_predicate_and_tier_a_guard() {
        // Root-owned (uid 0), non-root current user (uid 1000), not writable -> warn!
        assert!(is_mount_root_owned_and_unwritable_for(0, 1000, false));
        // Root-owned but user-writable (e.g. group/ACL/0777) -> no warning
        assert!(!is_mount_root_owned_and_unwritable_for(0, 1000, true));
        // Owned by current user -> no warning
        assert!(!is_mount_root_owned_and_unwritable_for(1000, 1000, false));
        // Running as root -> no warning
        assert!(!is_mount_root_owned_and_unwritable_for(0, 0, false));

        // Verify live filesystem check against a real root-owned unwritable dir (`/`)
        // vs a user-owned temp dir.
        let tmp = std::env::temp_dir().join(format!("nfua-diskmgmt-rw-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);
        assert!(!is_mount_root_owned_and_unwritable(&tmp));
        let _ = fs::remove_dir_all(&tmp);

        if unsafe { libc::geteuid() } != 0 {
            assert!(is_mount_root_owned_and_unwritable(Path::new("/")));
            // Tier A protected volume mounted at `/` must NEVER emit the games tip.
            let mut sys_vol = sample_data_vol("aaaa-1111", "Root", "/dev/nvme0n1p2", "ext4");
            sys_vol.mounts = vec!["/".into()];
            sys_vol.refuse = "holds the running system (/)".into();
            assert!(root_owned_warning_for_volume(&sys_vol).is_none());
            assert!(automount_dry_run_preview(&sys_vol, true).starts_with("Refused:"));

            // Non-protected volume mounted at a root-owned unwritable path emits the exact tip.
            let mut data_ro = sample_data_vol("eeee-5555", "kubuntu_qvo", "/dev/sdf1", "ext4");
            data_ro.mounts = vec!["/".into()];
            assert_eq!(
                root_owned_warning_for_volume(&data_ro),
                Some(ROOT_OWNED_MOUNT_TIP)
            );
        }
    }
}
