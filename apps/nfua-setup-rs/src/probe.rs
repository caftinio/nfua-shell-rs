//! Disk and environment discovery (read-only).
//!
//! Everything that looks at the machine lives in [`probe_system`]; the parsing is done by pure
//! functions ([`parse_lsblk_json`], [`parse_meminfo_gb`], [`parse_os_prober`], ...) so it can be
//! unit-tested without touching any disk.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

/// GPT partition type of an EFI System Partition.
pub const ESP_PARTTYPE: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
/// GPT partition type of a BIOS boot partition (GRUB's core image on GPT + BIOS).
pub const BIOS_GRUB_PARTTYPE: &str = "21686148-6449-6e6f-744e-656564454649";
/// GPT partition type "Linux filesystem data".
pub const LINUX_PARTTYPE: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";
/// GPT partition type "basic data" (NTFS / exFAT / FAT data partitions).
pub const BASIC_DATA_PARTTYPE: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";
/// GPT partition type "reserved" (MSR, made next to NTFS systems).
pub const MSR_PARTTYPE: &str = "e3c9e316-0b5c-4db8-817d-f92df00215ae";
/// GPT partition type of a vendor recovery environment.
pub const RECOVERY_PARTTYPE: &str = "de94bba4-06d1-4d40-a16a-bfd50179d6ac";
/// GPT partition type "Linux swap".
pub const SWAP_PARTTYPE: &str = "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f";

/// The `lsblk` columns [`probe_system`] asks for (the parser also accepts output without the
/// optional ones).
pub const LSBLK_COLUMNS: &str =
    "NAME,PATH,SIZE,TYPE,FSTYPE,LABEL,PARTLABEL,MOUNTPOINT,UUID,PARTUUID,START,MODEL,SERIAL,WWN,TRAN,RM,PARTTYPE,PTTYPE,FSUSED";

/// Parsed output of `lsblk -J`: `(disks, live_disk, active_root_disk)`.
pub type LsblkParsed = (Vec<DiskInfo>, Option<String>, Option<String>);

/// Where a casper live medium keeps the system image, in the order they are tried.
/// `NFUA_SETUP_SQUASHFS` overrides the list.
pub const SQUASHFS_CANDIDATES: &[&str] = &[
    "/cdrom/casper/filesystem.squashfs",
    "/run/live/medium/casper/filesystem.squashfs",
    "/run/live/medium/live/filesystem.squashfs",
    "/run/initramfs/live/casper/filesystem.squashfs",
];

/// Mount points that mark the disk holding them as the live medium.
pub const LIVE_MOUNTPOINTS: &[&str] = &["/cdrom", "/run/live/medium", "/run/initramfs/live", "/isodevice"];

/// Mount points that mark the disk holding them as the running system's disk.
pub const ACTIVE_ROOT_MOUNTPOINTS: &[&str] = &["/", "/boot", "/boot/efi", "/usr", "/home", "/var"];

/// Everything the wizard and the validator need to know about this machine.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SystemProbe {
    /// Booted in UEFI mode (`/sys/firmware/efi` exists).
    pub uefi: bool,
    /// The live system image, when found.
    pub squashfs_path: Option<PathBuf>,
    /// Size of the squashfs file itself.
    pub squashfs_bytes: u64,
    /// Unpacked size of the image (casper's `filesystem.size` next to it; 0 = unknown).
    #[serde(default)]
    pub squashfs_unpacked_bytes: u64,
    /// Whole disks (type `disk`), live medium included (flagged).
    pub disks: Vec<DiskInfo>,
    /// Disk holding the live medium (`/dev/sdb`), never a target.
    pub live_disk: Option<String>,
    /// Disk holding the running system's `/` (`/boot`, ...), never a target.
    pub active_root_disk: Option<String>,
    /// `nvidia`, `amd`, `intel`, `virtual`, `other` or `unknown` (the first display controller).
    pub gpu_vendor: String,
    /// Physical memory in GiB.
    pub ram_gb: f64,
    /// Preferred mode of the first connected display (from DRM sysfs, no display server needed).
    pub screen_res: Option<(u32, u32)>,
    /// Kernel command line has `nomodeset` (Safe Graphics).
    #[serde(default)]
    pub safe_graphics: bool,
    /// Whether the live session has an active default network route (online extras available).
    #[serde(default)]
    pub online: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DiskInfo {
    /// `/dev/nvme0n1`
    pub path: String,
    /// `nvme0n1`
    pub name: String,
    pub model: String,
    pub size_bytes: u64,
    /// `nvme`, `sata`, `usb`, `virtio`, ... (empty when unknown)
    pub transport: String,
    pub removable: bool,
    pub is_live_media: bool,
    pub is_active_root: bool,
    /// Partition table: `gpt`, `dos` or empty (none / unknown).
    #[serde(default)]
    pub pttype: String,
    /// Stable World Wide Name when reported by `lsblk` (`WWN`).
    #[serde(default)]
    pub wwn: String,
    /// Stable hardware serial number when reported by `lsblk` (`SERIAL`).
    #[serde(default)]
    pub serial: String,
    /// Mount point on the whole disk itself or a non-partition stacked child (e.g. unpartitioned FS/LUKS).
    #[serde(default)]
    pub mountpoint: Option<String>,
    /// Active stacked device-mapper / RAID holders directly on the whole disk (not via a partition).
    #[serde(default)]
    pub active_holders: Vec<String>,
    pub partitions: Vec<PartInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PartInfo {
    /// `/dev/nvme0n1p2`
    pub path: String,
    /// `nvme0n1p2`
    pub name: String,
    pub size_bytes: u64,
    pub fstype: String,
    pub label: String,
    pub partlabel: String,
    /// The mount point of this partition or of anything stacked on it (LUKS, LVM).
    pub mountpoint: Option<String>,
    pub uuid: String,
    /// Partition GUID / MBR partition UUID (`PARTUUID`) when reported.
    #[serde(default)]
    pub partuuid: String,
    /// Partition starting sector in 512-byte sectors (`START`) when reported.
    #[serde(default)]
    pub start_sector: Option<u64>,
    /// Partition type (GPT GUID lower case, or MBR id such as `0xef`).
    #[serde(default)]
    pub parttype: String,
    pub is_esp: bool,
    /// What the partition seems to hold: os-prober's name when known, else a generic kind.
    pub os_hint: Option<String>,
    /// Used bytes on the file system when known (`lsblk FSUSED`, `ntfsresize`, or `dumpe2fs`).
    #[serde(default)]
    pub used_bytes: Option<u64>,
    /// Active stacked device-mapper / RAID children (`dm-crypt`, `lvm`, `md`) on this partition,
    /// even when unmounted (e.g. an unlocked LUKS container or active LVM LV).
    #[serde(default)]
    pub active_holders: Vec<String>,
}

impl PartInfo {
    /// The name to show for this partition: the file-system label, else the GPT partition name
    /// (`NFUA_ARENA` on an unlabelled ext4) unless that is just a tool's generic default.
    pub fn display_name(&self) -> &str {
        const GENERIC: [&str; 8] = [
            "basic data partition",
            "microsoft basic data",
            "microsoft reserved partition",
            "linux filesystem",
            "linux filesystem data",
            "linux swap",
            "primary",
            "logical",
        ];
        let label = self.label.trim();
        if !label.is_empty() {
            return label;
        }
        let pl = self.partlabel.trim();
        if GENERIC.iter().any(|g| pl.eq_ignore_ascii_case(g)) {
            return "";
        }
        pl
    }
}

impl SystemProbe {
    /// The disk with this path.
    pub fn disk(&self, path: &str) -> Option<&DiskInfo> {
        self.disks.iter().find(|d| d.path == path)
    }

    /// The partition with this path and the disk it is on.
    pub fn partition(&self, path: &str) -> Option<(&DiskInfo, &PartInfo)> {
        self.disks
            .iter()
            .find_map(|d| d.partitions.iter().find(|p| p.path == path).map(|p| (d, p)))
    }

    /// Disks a system may be installed on (not the live medium, not the running system).
    pub fn target_disks(&self) -> impl Iterator<Item = &DiskInfo> {
        self.disks.iter().filter(|d| !d.is_live_media && !d.is_active_root)
    }

    /// Every EFI System Partition on a disk that may be used.
    pub fn esp_candidates(&self) -> Vec<&PartInfo> {
        self.target_disks().flat_map(|d| d.partitions.iter().filter(|p| p.is_esp)).collect()
    }
}

/// Strip ANSI CSI/OSC escapes, ASCII/Unicode control characters, and bidi directional overrides
/// from untrusted device strings (disk models, partition labels, OS names).
pub fn sanitize_probed_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut it = raw.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            match it.peek().copied() {
                Some('[') => {
                    it.next();
                    for nc in it.by_ref() {
                        if ('@'..='~').contains(&nc) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    it.next();
                    while let Some(nc) = it.next() {
                        if nc == '\x07' {
                            break;
                        }
                        if nc == '\x1b' && it.peek() == Some(&'\\') {
                            it.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    it.next();
                }
                None => {}
            }
            continue;
        }
        if c.is_control()
            || matches!(
                c,
                '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
        {
            continue;
        }
        out.push(c);
    }
    out.trim().to_string()
}

/// Returns true for transient read-only probe mounts created by `os-prober` that should not
/// falsely flag a target partition as mounted during background enrichment races.
pub fn is_transient_probe_mount(m: &str) -> bool {
    m == "/var/lib/os-prober/mount" || m.starts_with("/var/lib/os-prober/mount/")
}

/// Re-verify every target disk referenced by `mode` against a fresh `live` probe right before
/// partitioning/writing, aborting if any disk disappeared, became live/active-root, changed its
/// size, model, partition table type, or partition layout/UUIDs, or if any target partition became
/// mounted or gained active device-mapper holders since Step 3.
pub fn verify_target_disk_unchanged(
    planned: &SystemProbe,
    live: &SystemProbe,
    mode: &crate::plan::TargetMode,
) -> Result<(), String> {
    use crate::plan::TargetMode;
    let mut disks: Vec<String> = Vec::new();
    let mut target_parts: Vec<String> = Vec::new();
    let mut erase_disks: Vec<String> = Vec::new();
    let mut add_disk = |d: String| {
        if !d.is_empty() && !disks.contains(&d) {
            disks.push(d);
        }
    };
    let mut add_part = |part: &str| {
        if !part.is_empty() && !target_parts.iter().any(|p| p == part) {
            target_parts.push(part.to_string());
        }
        if let Some(d) = planned
            .partition(part)
            .map(|(d, _)| d.path.clone())
            .or_else(|| disk_of_partition(part))
        {
            add_disk(d);
        }
    };
    match mode {
        TargetMode::EraseDisk { disk } => {
            add_disk(disk.clone());
            erase_disks.push(disk.clone());
        }
        TargetMode::ShrinkAndInstallAlong { source_part, efi_part, .. } => {
            add_part(source_part);
            if let Some(e) = efi_part {
                add_part(e);
            }
        }
        TargetMode::ReplacePartition { root_part, efi_part } => {
            add_part(root_part);
            if let Some(e) = efi_part {
                add_part(e);
            }
        }
        TargetMode::Manual { root_part, efi_part, home_part, .. } => {
            add_part(root_part);
            if let Some(e) = efi_part {
                add_part(e);
            }
            if let Some(h) = home_part {
                add_part(h);
            }
        }
    }
    for dpath in &disks {
        let orig = planned
            .disk(dpath)
            .ok_or_else(|| format!("Target disk {dpath} missing from planned disk layout"))?;
        let cur = live
            .disk(dpath)
            .ok_or_else(|| format!("Target disk {dpath} disappeared before install; aborting"))?;
        if cur.is_live_media
            || cur.is_active_root
            || live.live_disk.as_deref() == Some(dpath.as_str())
            || live.active_root_disk.as_deref() == Some(dpath.as_str())
        {
            return Err(format!("Target disk {dpath} is now the live medium or active system disk; aborting"));
        }
        if orig.size_bytes != cur.size_bytes
            || orig.model != cur.model
            || orig.pttype != cur.pttype
            || orig.wwn != cur.wwn
            || orig.serial != cur.serial
        {
            return Err(format!(
                "Target disk {dpath} changed before install (planned size={} model={:?} wwn={:?} serial={:?} table={:?}, live size={} model={:?} wwn={:?} serial={:?} table={:?}); aborting",
                orig.size_bytes, orig.model, orig.wwn, orig.serial, orig.pttype,
                cur.size_bytes, cur.model, cur.wwn, cur.serial, cur.pttype
            ));
        }
        let check_all_parts = erase_disks.iter().any(|ed| ed == dpath);
        if check_all_parts {
            if let Some(m) = cur.mountpoint.as_deref().filter(|m| !is_transient_probe_mount(m)) {
                return Err(format!(
                    "Target disk {dpath} is mounted at {m}; unmount it before installing"
                ));
            }
            if !cur.active_holders.is_empty() {
                return Err(format!(
                    "Target disk {dpath} is in use by active device mapping(s) ({}); close them before installing",
                    cur.active_holders.join(", ")
                ));
            }
        }
        if orig.partitions.len() != cur.partitions.len() {
            return Err(format!(
                "Partition layout on target disk {dpath} changed before install ({} -> {} partitions); aborting",
                orig.partitions.len(),
                cur.partitions.len()
            ));
        }
        for (op, cp) in orig.partitions.iter().zip(&cur.partitions) {
            if op.path != cp.path
                || op.size_bytes != cp.size_bytes
                || op.uuid != cp.uuid
                || op.partuuid != cp.partuuid
                || op.start_sector != cp.start_sector
                || op.parttype != cp.parttype
                || op.fstype != cp.fstype
            {
                return Err(format!(
                    "Partition {} on target disk {dpath} changed before install; aborting",
                    op.path
                ));
            }
            if check_all_parts || target_parts.iter().any(|tp| tp == &cp.path) {
                if let Some(m) = cp.mountpoint.as_deref().filter(|m| !is_transient_probe_mount(m)) {
                    return Err(format!(
                        "Target partition {} on {dpath} is now mounted at {m}; unmount it before installing",
                        cp.path
                    ));
                }
                if !cp.active_holders.is_empty() {
                    return Err(format!(
                        "Target partition {} on {dpath} is in use by active device mapping(s) ({}); close them before installing",
                        cp.path,
                        cp.active_holders.join(", ")
                    ));
                }
            }
        }
    }
    Ok(())
}

/// `/dev/<disk>` + partition `num`: `nvme0n1` -> `nvme0n1p1`, `mmcblk0` -> `mmcblk0p1`,
/// `loop0` -> `loop0p1`, `sda` -> `sda1`, `vda` -> `vda1`. Works with or without `/dev/`.
pub fn partition_path(disk: &str, num: u32) -> String {
    let last_is_digit = disk.chars().last().is_some_and(|c| c.is_ascii_digit());
    if last_is_digit {
        format!("{disk}p{num}")
    } else {
        format!("{disk}{num}")
    }
}

/// The disk a partition path belongs to, by name alone (`/dev/nvme0n1p3` -> `/dev/nvme0n1`,
/// `/dev/sda12` -> `/dev/sda`). `None` when the path does not look like a partition.
pub fn disk_of_partition(part: &str) -> Option<String> {
    let trimmed = part.trim_end_matches(|c: char| c.is_ascii_digit());
    if trimmed.len() == part.len() {
        return None;
    }
    let base = trimmed.strip_suffix('p').filter(|b| b.ends_with(|c: char| c.is_ascii_digit()));
    Some(base.unwrap_or(trimmed).to_string())
}

/// The partition number at the end of a partition path (`/dev/nvme0n1p3` -> 3).
pub fn partition_number(part: &str) -> Option<u32> {
    let digits: String = part.chars().rev().take_while(|c| c.is_ascii_digit()).collect();
    let digits: String = digits.chars().rev().collect();
    if digits.is_empty() || disk_of_partition(part).is_none() {
        return None;
    }
    digits.parse().ok()
}

fn s(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(x)) => sanitize_probed_text(x),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn u(v: &Value, key: &str) -> u64 {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(x)) => x.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn u_opt(v: &Value, key: &str) -> Option<u64> {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(x)) => x.trim().parse().ok(),
        _ => None,
    }
}

fn b(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(x)) => *x,
        Some(Value::Number(n)) => n.as_u64() == Some(1),
        Some(Value::String(x)) => matches!(x.trim(), "1" | "true"),
        _ => false,
    }
}

/// Mount points of one lsblk node (`mountpoint` or the newer `mountpoints` array), ignoring
/// transient `os-prober` read-only mounts.
fn own_mounts(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(Value::String(m)) = v.get("mountpoint") {
        let m = sanitize_probed_text(m);
        if !m.is_empty() && !is_transient_probe_mount(&m) {
            out.push(m);
        }
    }
    if let Some(Value::Array(ms)) = v.get("mountpoints") {
        for m in ms {
            if let Value::String(m) = m {
                let m = sanitize_probed_text(m);
                if !m.is_empty() && !is_transient_probe_mount(&m) && !out.contains(&m) {
                    out.push(m);
                }
            }
        }
    }
    out
}

/// Active stacked device-mapper / RAID children (`crypt`, `lvm`, `dm`, `md`, `raid*`) beneath a
/// partition node, even when those children are unmounted.
fn active_child_holders(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(node: &Value, out: &mut Vec<String>) {
        if let Some(Value::Array(children)) = node.get("children") {
            for c in children {
                let ty = s(c, "type").to_ascii_lowercase();
                if matches!(ty.as_str(), "crypt" | "lvm" | "dm" | "md" | "mpath" | "linear") || ty.starts_with("raid") {
                    let p = s(c, "path");
                    let label = if !p.is_empty() { p } else { s(c, "name") };
                    if !label.is_empty() && !out.contains(&label) {
                        out.push(label);
                    }
                }
                walk(c, out);
            }
        }
    }
    walk(v, &mut out);
    out
}

/// Active stacked device-mapper / RAID holders directly on a whole disk (excluding `part` children,
/// whose holders are tracked per-partition).
fn active_disk_non_part_holders(d: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for c in child_iter(d) {
        if s(c, "type").eq_ignore_ascii_case("part") {
            continue;
        }
        let ty = s(c, "type").to_ascii_lowercase();
        if matches!(ty.as_str(), "crypt" | "lvm" | "dm" | "md" | "mpath" | "linear") || ty.starts_with("raid") {
            let p = s(c, "path");
            let label = if !p.is_empty() { p } else { s(c, "name") };
            if !label.is_empty() && !out.contains(&label) {
                out.push(label);
            }
        }
        for sub in active_child_holders(c) {
            if !out.contains(&sub) {
                out.push(sub);
            }
        }
    }
    out
}

/// Mount points directly on a whole disk or on its non-partition stacked children (unpartitioned FS,
/// whole-disk LUKS/LVM/RAID).
fn whole_disk_mounts(d: &Value) -> Vec<String> {
    let mut out = own_mounts(d);
    for c in child_iter(d) {
        if s(c, "type").eq_ignore_ascii_case("part") {
            continue;
        }
        for m in subtree_mounts(c) {
            if !out.contains(&m) {
                out.push(m);
            }
        }
    }
    out
}

/// Mount points of a node and everything stacked on it (crypt, lvm children).
fn subtree_mounts(v: &Value) -> Vec<String> {
    let mut out = own_mounts(v);
    if let Some(Value::Array(children)) = v.get("children") {
        for c in children {
            out.extend(subtree_mounts(c));
        }
    }
    out
}

fn is_esp(parttype: &str, fstype: &str, label: &str, partlabel: &str, mounts: &[String]) -> bool {
    let pt = parttype.to_ascii_lowercase();
    if pt == ESP_PARTTYPE || pt == "0xef" {
        return true;
    }
    let vfat = fstype == "vfat";
    // `EFI`, `EFI_ARENA`, `EFI_NVME`, `EFI System Partition` … but never Ventoy's own `VTOYEFI`
    // (which doesn't start with "efi" anyway; the explicit check guards future prefix tweaks).
    let efi_named = |s: &str| {
        let l = s.to_ascii_lowercase();
        l.starts_with("efi") && !l.contains("vtoy")
    };
    vfat && (efi_named(label)
        || label.eq_ignore_ascii_case("ESP")
        || efi_named(partlabel)
        || partlabel.to_ascii_lowercase().contains("efi system")
        || mounts.iter().any(|m| m == "/boot/efi" || m == "/efi"))
}

/// A generic guess of what a partition holds (no mounting): os-prober's names replace it when
/// available.
fn generic_hint(parttype: &str, fstype: &str, is_esp: bool) -> Option<String> {
    let pt = parttype.to_ascii_lowercase();
    let hint = if is_esp {
        "EFI system"
    } else if pt == MSR_PARTTYPE || pt == "0x0c01" {
        "Reserved (other system)"
    } else if pt == RECOVERY_PARTTYPE || pt == "0x27" {
        "Recovery"
    } else if pt == BIOS_GRUB_PARTTYPE {
        "BIOS boot"
    } else {
        match fstype {
            "ntfs" | "ntfs3" => "NTFS data / other system",
            "exfat" => "exFAT data",
            "vfat" => "FAT data",
            "ext4" | "ext3" | "ext2" | "btrfs" | "xfs" | "f2fs" => "Linux file system",
            "swap" => "Linux swap",
            "crypto_LUKS" => "Encrypted (LUKS)",
            "LVM2_member" => "LVM volume",
            "iso9660" => "Live medium",
            "" => return None,
            _ => return Some(fstype.to_string()),
        }
    };
    Some(hint.to_string())
}

/// Parse `lsblk -J -b -o` [`LSBLK_COLUMNS`] output into disks with their partitions, flagging
/// the live medium and the running system's disk. Loop, ROM, RAM and zram devices are not
/// listed as disks (a ROM holding the live medium still sets the returned live disk).
///
/// Returns `(disks, live_disk, active_root_disk)`.
pub fn parse_lsblk_json(json: &str) -> Result<LsblkParsed, String> {
    let root: Value = serde_json::from_str(json).map_err(|e| format!("lsblk JSON: {e}"))?;
    let devs = root
        .get("blockdevices")
        .and_then(Value::as_array)
        .ok_or_else(|| "lsblk JSON: no \"blockdevices\" array".to_string())?;
    let mut disks = Vec::new();
    let mut live_disk = None;
    let mut active_root = None;
    for d in devs {
        let ty = s(d, "type");
        let name = s(d, "name");
        let mut path = s(d, "path");
        if path.is_empty() {
            path = format!("/dev/{name}");
        }
        let mounts = subtree_mounts(d);
        let live = mounts.iter().any(|m| LIVE_MOUNTPOINTS.contains(&m.as_str()))
            || (ty == "rom" && s(d, "fstype") == "iso9660")
            || child_iter(d).any(|c| s(c, "fstype") == "iso9660" && !own_mounts(c).is_empty());
        let active = mounts.iter().any(|m| ACTIVE_ROOT_MOUNTPOINTS.contains(&m.as_str()));
        if live && live_disk.is_none() {
            live_disk = Some(path.clone());
        }
        if active && active_root.is_none() && !live {
            active_root = Some(path.clone());
        }
        if ty != "disk" || name.starts_with("zram") {
            continue;
        }
        let mut parts = Vec::new();
        for c in child_iter(d) {
            if s(c, "type") != "part" {
                continue;
            }
            let fstype = s(c, "fstype");
            let label = s(c, "label");
            let partlabel = s(c, "partlabel");
            let parttype = s(c, "parttype").to_ascii_lowercase();
            let cm = subtree_mounts(c);
            let esp = is_esp(&parttype, &fstype, &label, &partlabel, &cm);
            let cname = s(c, "name");
            let mut cpath = s(c, "path");
            if cpath.is_empty() {
                cpath = format!("/dev/{cname}");
            }
            parts.push(PartInfo {
                path: cpath,
                name: cname,
                size_bytes: u(c, "size"),
                os_hint: generic_hint(&parttype, &fstype, esp),
                fstype,
                label,
                partlabel,
                mountpoint: cm.first().cloned(),
                uuid: s(c, "uuid"),
                partuuid: s(c, "partuuid"),
                start_sector: u_opt(c, "start"),
                parttype,
                is_esp: esp,
                used_bytes: u_opt(c, "fsused"),
                active_holders: active_child_holders(c),
            });
        }
        let disk_mounts = whole_disk_mounts(d);
        let disk_holders = active_disk_non_part_holders(d);
        disks.push(DiskInfo {
            path,
            name,
            model: s(d, "model"),
            size_bytes: u(d, "size"),
            transport: s(d, "tran"),
            removable: b(d, "rm"),
            is_live_media: live,
            is_active_root: active && !live,
            pttype: s(d, "pttype"),
            wwn: s(d, "wwn"),
            serial: s(d, "serial"),
            mountpoint: disk_mounts.first().cloned(),
            active_holders: disk_holders,
            partitions: parts,
        });
    }
    Ok((disks, live_disk, active_root))
}

fn child_iter(v: &Value) -> impl Iterator<Item = &Value> {
    v.get("children").and_then(Value::as_array).into_iter().flatten()
}

/// One os-prober line: `DEVICE[@LOADER]:LONG NAME:SHORT NAME:TYPE`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OsProberEntry {
    pub device: String,
    pub long_name: String,
    pub short_name: String,
    /// `chain` / `efi` (own boot manager), `linux`, `macosx`, `hurd`
    pub kind: String,
}

/// Parse os-prober's output (malformed lines are skipped).
pub fn parse_os_prober(out: &str) -> Vec<OsProberEntry> {
    out.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.trim().split(':').collect();
            if f.len() < 4 {
                return None;
            }
            let device = sanitize_probed_text(f[0].split('@').next().unwrap_or(""));
            if device.is_empty() {
                return None;
            }
            Some(OsProberEntry {
                device,
                long_name: sanitize_probed_text(f[1]),
                short_name: sanitize_probed_text(f[2]),
                kind: sanitize_probed_text(f[f.len() - 1]),
            })
        })
        .collect()
}

/// Put os-prober's names onto the partitions they were found on.
pub fn apply_os_prober(disks: &mut [DiskInfo], entries: &[OsProberEntry]) {
    for e in entries {
        for d in disks.iter_mut() {
            for p in d.partitions.iter_mut() {
                if p.path == e.device && !e.long_name.is_empty() {
                    p.os_hint = Some(e.long_name.clone());
                }
            }
        }
    }
}

/// `MemTotal` of `/proc/meminfo` in GiB.
pub fn parse_meminfo_gb(meminfo: &str) -> f64 {
    meminfo
        .lines()
        .find_map(|l| {
            let mut it = l.split_whitespace();
            (it.next() == Some("MemTotal:")).then(|| it.next()?.parse::<f64>().ok()).flatten()
        })
        .map(|kib| kib / 1024.0 / 1024.0)
        .unwrap_or(0.0)
}

/// `1920x1080` (DRM `modes` first line) -> (1920, 1080).
pub fn parse_mode(line: &str) -> Option<(u32, u32)> {
    let line = line.trim();
    let (w, h) = line.split_once('x')?;
    let h: String = h.chars().take_while(|c| c.is_ascii_digit()).collect();
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// PCI vendor id -> vendor key.
pub fn gpu_vendor_name(vendor_id: &str) -> &'static str {
    match vendor_id.trim().to_ascii_lowercase().as_str() {
        "0x10de" => "nvidia",
        "0x1002" | "0x1022" => "amd",
        "0x8086" => "intel",
        "0x1af4" | "0x1234" | "0x15ad" | "0x80ee" | "0x1b36" => "virtual",
        "" => "unknown",
        _ => "other",
    }
}

fn read_trim(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

/// The first display controller's vendor (discrete NVIDIA / AMD preferred over the integrated one).
pub fn detect_gpu_vendor(sys: &Path) -> String {
    let mut found: Vec<&'static str> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(sys.join("bus/pci/devices")) {
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for d in entries {
            let class = read_trim(&d.join("class")).unwrap_or_default();
            if !class.starts_with("0x03") {
                continue;
            }
            found.push(gpu_vendor_name(&read_trim(&d.join("vendor")).unwrap_or_default()));
        }
    }
    for pref in ["nvidia", "amd"] {
        if found.contains(&pref) {
            return pref.to_string();
        }
    }
    found.first().map(|v| v.to_string()).unwrap_or_else(|| "unknown".into())
}

/// Preferred mode of the first connected DRM connector.
pub fn detect_screen(sys: &Path) -> Option<(u32, u32)> {
    let mut cons: Vec<PathBuf> = std::fs::read_dir(sys.join("class/drm"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.contains('-')))
        .collect();
    cons.sort();
    cons.into_iter().find_map(|c| {
        (read_trim(&c.join("status")).as_deref() == Some("connected"))
            .then(|| std::fs::read_to_string(c.join("modes")).ok()?.lines().next().and_then(parse_mode))
            .flatten()
    })
}

/// The live system image and its sizes: (path, file bytes, unpacked bytes).
pub fn find_squashfs() -> (Option<PathBuf>, u64, u64) {
    let over = std::env::var_os("NFUA_SETUP_SQUASHFS").map(PathBuf::from);
    let cands: Vec<PathBuf> = match over {
        Some(p) => vec![p],
        None => SQUASHFS_CANDIDATES.iter().map(PathBuf::from).collect(),
    };
    for c in cands {
        if let Ok(md) = std::fs::metadata(&c) {
            let unpacked = c
                .parent()
                .and_then(|d| read_trim(&d.join("filesystem.size")))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            return (Some(c), md.len(), unpacked);
        }
    }
    (None, 0, 0)
}

/// Parse `ntfsresize --info` output to obtain the used/minimum footprint in bytes.
pub fn parse_ntfsresize_info_bytes(out: &str) -> Option<u64> {
    for line in out.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("You might resize at ") {
            if let Some(num) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                return Some(num);
            }
        }
    }
    for line in out.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Space in use") {
            let after_colon = rest.split_once(':').map(|x| x.1.trim()).unwrap_or("");
            if let Some(mb) = after_colon.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                return mb.checked_mul(1_000_000);
            }
        }
    }
    None
}

/// Parse `dumpe2fs -h` output to compute used bytes: `(Block count - Free blocks) * Block size`.
pub fn parse_dumpe2fs_used_bytes(out: &str) -> Option<u64> {
    let mut blocks: Option<u64> = None;
    let mut free: Option<u64> = None;
    let mut block_size: Option<u64> = None;
    for line in out.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let val = v.trim().parse::<u64>().ok();
        match k.trim() {
            "Block count" => blocks = val,
            "Free blocks" => free = val,
            "Block size" => block_size = val,
            _ => {}
        }
    }
    let used_blocks = blocks?.checked_sub(free?)?;
    used_blocks.checked_mul(block_size?)
}

/// Partition identity captured when slow enrichment started, so stale background results are
/// never stamped onto a different partition after hotplug or disk changes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PartIdentity {
    pub uuid: String,
    pub partuuid: String,
    pub start_sector: Option<u64>,
    pub size_bytes: u64,
    pub fstype: String,
}

/// Read-only slow metadata collected off the UI thread (`os-prober` names and unmounted filesystem
/// usage estimates for the shrink slider).
#[derive(Debug, Clone, Default)]
pub struct ProbeEnrichment {
    pub os_entries: Vec<OsProberEntry>,
    pub used_bytes: Vec<(String, u64)>,
    /// Snapshotted `(uuid, size_bytes, fstype)` per partition path for identity verification.
    pub part_identities: std::collections::HashMap<String, PartIdentity>,
}

/// Collect `used_bytes` for unmounted >= 40 GiB NTFS/ext4 partitions in parallel threads so a
/// multi-SSD machine does not stall sequentially on `ntfsresize --info`.
fn collect_unmounted_used_bytes(disks: &[DiskInfo]) -> Vec<(String, u64)> {
    const MIN_RESIZE_PROBE: u64 = 40 * 1024 * 1024 * 1024;
    let mut jobs: Vec<(String, String)> = Vec::new();
    for d in disks {
        if d.is_live_media || d.is_active_root {
            continue;
        }
        for p in &d.partitions {
            if p.used_bytes.is_some() || p.is_esp || p.mountpoint.is_some() || p.size_bytes < MIN_RESIZE_PROBE {
                continue;
            }
            if matches!(p.fstype.as_str(), "ntfs" | "ntfs3" | "ext4") {
                jobs.push((p.path.clone(), p.fstype.clone()));
            }
        }
    }
    if jobs.is_empty() {
        return Vec::new();
    }
    std::thread::scope(|s| {
        let handles: Vec<_> = jobs
            .into_iter()
            .map(|(path, fstype)| {
                s.spawn(move || {
                    let used = match fstype.as_str() {
                        "ntfs" | "ntfs3" => Command::new("ntfsresize")
                            .args(["--info", "--no-action", "--force", "--no-progress-bar", &path])
                            .env("LC_ALL", "C")
                            .output()
                            .ok()
                            .filter(|o| o.status.success())
                            .and_then(|o| parse_ntfsresize_info_bytes(&String::from_utf8_lossy(&o.stdout))),
                        "ext4" => Command::new("dumpe2fs")
                            .args(["-h", &path])
                            .env("LC_ALL", "C")
                            .output()
                            .ok()
                            .filter(|o| o.status.success())
                            .and_then(|o| parse_dumpe2fs_used_bytes(&String::from_utf8_lossy(&o.stdout))),
                        _ => None,
                    };
                    used.map(|b| (path, b))
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok().flatten()).collect()
    })
}

/// Whether os-prober / slow disk inspection may run here (needs root, never under automation).
pub fn may_run_os_prober() -> bool {
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() == 0 };
    root && !crate::runner::automation_env()
}

/// Run the slow read-only enrichment (`os-prober` + parallel unmounted `used_bytes`) off the UI
/// thread. Safe to call in a background worker immediately after [`probe_system_fast`].
pub fn probe_enrich_slow(disks: &[DiskInfo]) -> ProbeEnrichment {
    if !may_run_os_prober() {
        return ProbeEnrichment::default();
    }
    let mut part_identities = std::collections::HashMap::new();
    for d in disks {
        for p in &d.partitions {
            part_identities.insert(
                p.path.clone(),
                PartIdentity {
                    uuid: p.uuid.clone(),
                    partuuid: p.partuuid.clone(),
                    start_sector: p.start_sector,
                    size_bytes: p.size_bytes,
                    fstype: p.fstype.clone(),
                },
            );
        }
    }
    let (os_entries, used_bytes) = std::thread::scope(|s| {
        let os_h = s.spawn(|| {
            Command::new("os-prober")
                .output()
                .ok()
                .map(|o| parse_os_prober(&String::from_utf8_lossy(&o.stdout)))
                .unwrap_or_default()
        });
        let used_h = s.spawn(|| collect_unmounted_used_bytes(disks));
        (os_h.join().unwrap_or_default(), used_h.join().unwrap_or_default())
    });
    ProbeEnrichment { os_entries, used_bytes, part_identities }
}

/// Merge background [`ProbeEnrichment`] (`os_hint` labels and `used_bytes`) into an existing probe
/// without disturbing disk/partition layout or user selections. Verifies `(uuid, size_bytes, fstype)`
/// for each partition before stamping metadata so stale results are safely ignored.
pub fn apply_enrichment(probe: &mut SystemProbe, enrichment: &ProbeEnrichment) {
    let matches_identity = |p: &PartInfo| -> bool {
        let Some(id) = enrichment.part_identities.get(&p.path) else {
            return false;
        };
        p.uuid == id.uuid
            && p.partuuid == id.partuuid
            && p.start_sector == id.start_sector
            && p.size_bytes == id.size_bytes
            && p.fstype == id.fstype
    };
    for e in &enrichment.os_entries {
        if e.long_name.is_empty() {
            continue;
        }
        for d in &mut probe.disks {
            for p in &mut d.partitions {
                if p.path == e.device && matches_identity(p) {
                    p.os_hint = Some(e.long_name.clone());
                }
            }
        }
    }
    for (path, bytes) in &enrichment.used_bytes {
        for d in &mut probe.disks {
            for p in &mut d.partitions {
                if p.path == *path && p.used_bytes.is_none() && matches_identity(p) {
                    p.used_bytes = Some(*bytes);
                }
            }
        }
    }
}

/// Resolve a `(major, minor)` block device number in `sys` (`/sys`) to ALL underlying physical
/// parent whole-disk paths (`/dev/<name>`), recursively walking every entry in `slaves/` with
/// cycle detection (handling multi-disk MD RAID, LVM, dm-stripe, and Ventoy stacked devices).
pub fn dev_to_parent_disks(sys: &Path, major: u32, minor: u32) -> Vec<String> {
    fn walk(
        sys: &Path,
        major: u32,
        minor: u32,
        depth: u8,
        visited: &mut std::collections::HashSet<(u32, u32)>,
        out: &mut Vec<String>,
    ) {
        if major == 0 || depth > 16 || !visited.insert((major, minor)) {
            return;
        }
        let dev_link = sys.join(format!("dev/block/{major}:{minor}"));
        let dev_dir = std::fs::canonicalize(&dev_link).unwrap_or(dev_link);
        if !dev_dir.exists() {
            return;
        }
        // Follow ALL stacked device-mapper / RAID slaves (e.g. Ventoy, LVM, MD RAID across disks).
        let mut had_slaves = false;
        if let Ok(rd) = std::fs::read_dir(dev_dir.join("slaves")) {
            let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            entries.sort();
            for slave in entries {
                if let Some(majmin) = read_trim(&slave.join("dev")) {
                    if let Some((mj, mn)) = majmin.split_once(':') {
                        if let (Ok(mj), Ok(mn)) = (mj.parse::<u32>(), mn.parse::<u32>()) {
                            had_slaves = true;
                            walk(sys, mj, mn, depth + 1, visited, out);
                        }
                    }
                }
            }
        }
        if had_slaves {
            return;
        }
        let Some(name) = dev_dir.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        if name.starts_with("loop")
            || name.starts_with("zram")
            || name.starts_with("dm-")
            || name.starts_with("md")
        {
            return;
        }
        let disk = if dev_dir.join("partition").exists() {
            if let Some(parent_name) = dev_dir.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) {
                if !parent_name.is_empty() && parent_name != "block" {
                    Some(format!("/dev/{parent_name}"))
                } else {
                    disk_of_partition(&format!("/dev/{name}"))
                }
            } else {
                disk_of_partition(&format!("/dev/{name}"))
            }
        } else {
            Some(format!("/dev/{name}"))
        };
        if let Some(d) = disk {
            if !out.contains(&d) {
                out.push(d);
            }
        }
    }
    let mut visited = std::collections::HashSet::new();
    let mut out = Vec::new();
    walk(sys, major, minor, 0, &mut visited, &mut out);
    out
}

/// Resolve a `(major, minor)` block device number in `sys` (`/sys`) back to its first parent
/// whole-disk `/dev/<name>`. Prefer [`dev_to_parent_disks`] when multi-slave arrays may be present.
pub fn dev_to_parent_disk(sys: &Path, major: u32, minor: u32) -> Option<String> {
    dev_to_parent_disks(sys, major, minor).into_iter().next()
}

/// Detect ALL parent disks backing live-session loop devices via `/sys/block/loop*/loop/backing_file`
/// and `stat().st_dev`, so `toram` / loop-mounted / multi-slave live media are always flagged `is_live_media`.
fn detect_live_loop_backing_disks(sys: &Path, squashfs_path: Option<&Path>) -> Vec<String> {
    use std::os::unix::fs::MetadataExt as _;
    let mut disks = Vec::new();
    let mut check_path = |p: &Path| {
        if let Ok(md) = std::fs::metadata(p) {
            let dev = md.dev();
            let major = libc::major(dev) as u32;
            let minor = libc::minor(dev) as u32;
            for d in dev_to_parent_disks(sys, major, minor) {
                if !disks.contains(&d) {
                    disks.push(d);
                }
            }
        }
    };
    if let Some(sq) = squashfs_path {
        check_path(sq);
    }
    if let Ok(rd) = std::fs::read_dir(sys.join("block")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("loop") {
                continue;
            }
            let Some(raw) = read_trim(&e.path().join("loop/backing_file")) else {
                continue;
            };
            let backing = raw.strip_suffix(" (deleted)").unwrap_or(&raw);
            let is_live_backing = backing.contains("filesystem.squashfs")
                || LIVE_MOUNTPOINTS.iter().any(|mp| backing.starts_with(mp))
                || backing.ends_with(".iso");
            if is_live_backing {
                check_path(Path::new(backing));
            }
        }
    }
    disks
}

/// Parse `/proc/net/route` and return `true` when any non-loopback interface has an active default gateway (`00000000`).
pub fn parse_proc_net_route_has_default_gw(route_table: &str) -> bool {
    for line in route_table.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let iface = cols[0];
        let dest = cols[1];
        let flags = u32::from_str_radix(cols[3], 16).unwrap_or(0);
        if iface != "lo" && dest == "00000000" && (flags & 0x1) != 0 {
            return true;
        }
    }
    false
}

/// Fast, read-only connectivity check using `/proc/net/route` (no network I/O or stalls).
pub fn detect_online() -> bool {
    std::fs::read_to_string("/proc/net/route")
        .map(|s| parse_proc_net_route_has_default_gw(&s))
        .unwrap_or(false)
}

/// Fast read-only machine probe (~25 ms): `lsblk`, firmware mode, live image, GPU, RAM, screen.
/// Skips `os-prober` and `ntfsresize --info` so the GUI window opens and starts installs instantly
/// without 10-second multi-SSD stalls.
pub fn probe_system_fast() -> Result<SystemProbe, String> {
    let sys = Path::new("/sys");
    let out = Command::new("lsblk")
        .args(["-J", "-b", "-o", LSBLK_COLUMNS])
        .output()
        .map_err(|e| format!("lsblk: {e}"))?;
    if !out.status.success() {
        return Err(format!("lsblk failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let (mut disks, mut live_disk, mut active_root_disk) = parse_lsblk_json(&String::from_utf8_lossy(&out.stdout))?;
    let (squashfs_path, squashfs_bytes, squashfs_unpacked_bytes) = find_squashfs();
    for live_backing in detect_live_loop_backing_disks(sys, squashfs_path.as_deref()) {
        if let Some(d) = disks.iter_mut().find(|d| d.path == live_backing) {
            d.is_live_media = true;
            d.is_active_root = false;
        }
        if active_root_disk.as_deref() == Some(live_backing.as_str()) {
            active_root_disk = None;
        }
        if live_disk.is_none() {
            live_disk = Some(live_backing);
        }
    }
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    Ok(SystemProbe {
        uefi: sys.join("firmware/efi").is_dir(),
        squashfs_path,
        squashfs_bytes,
        squashfs_unpacked_bytes,
        disks,
        live_disk,
        active_root_disk,
        gpu_vendor: detect_gpu_vendor(sys),
        ram_gb: parse_meminfo_gb(&std::fs::read_to_string("/proc/meminfo").unwrap_or_default()),
        screen_res: detect_screen(sys),
        safe_graphics: cmdline.split_whitespace().any(|w| w == "nomodeset"),
        online: detect_online(),
    })
}

/// Full read-only machine probe including `os-prober` and unmounted `used_bytes` enrichment
/// (used by CLI `--probe-json` and unattended installs).
pub fn probe_system() -> Result<SystemProbe, String> {
    let mut probe = probe_system_fast()?;
    if may_run_os_prober() {
        let enr = probe_enrich_slow(&probe.disks);
        apply_enrichment(&mut probe, &enr);
    }
    Ok(probe)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const GIB: u64 = 1024 * 1024 * 1024;

    /// NVMe with a shared ESP, another system's NTFS partitions and a free Linux partition, a SATA
    /// data disk, and the live USB stick mounted at /cdrom.
    pub const LSBLK_ARENA: &str = r#"{
   "blockdevices": [
      {"name":"loop0","path":"/dev/loop0","size":3221225472,"type":"loop","fstype":"squashfs","label":null,"partlabel":null,"mountpoint":"/rofs","uuid":null,"model":null,"tran":null,"rm":false,"parttype":null,"pttype":null},
      {"name":"sda","path":"/dev/sda","size":1000204886016,"type":"disk","fstype":null,"label":null,"partlabel":null,"mountpoint":null,"uuid":null,"model":"Data HDD 1TB","tran":"sata","rm":false,"parttype":null,"pttype":"gpt",
         "children": [
            {"name":"sda1","path":"/dev/sda1","size":1000203837440,"type":"part","fstype":"ext4","label":"data","partlabel":"","mountpoint":null,"uuid":"aaaa-1111","model":null,"tran":null,"rm":false,"parttype":"0fc63daf-8483-4772-8e79-3d69d8477de4","pttype":"gpt"}
         ]
      },
      {"name":"sdb","path":"/dev/sdb","size":15376318464,"type":"disk","fstype":"iso9660","label":"NFUA OS 26.04","partlabel":null,"mountpoint":null,"uuid":"2026-12-01-10-00-00-00","model":"USB Stick","tran":"usb","rm":"1","parttype":null,"pttype":"dos",
         "children": [
            {"name":"sdb1","path":"/dev/sdb1","size":4294967296,"type":"part","fstype":"iso9660","label":"NFUA OS 26.04","partlabel":null,"mountpoint":"/cdrom","uuid":"2026-12-01-10-00-00-00","model":null,"tran":null,"rm":"1","parttype":"0x0","pttype":"dos"},
            {"name":"sdb2","path":"/dev/sdb2","size":5242880,"type":"part","fstype":"vfat","label":"ESP","partlabel":null,"mountpoint":null,"uuid":"ABCD-0001","model":null,"tran":null,"rm":"1","parttype":"0xef","pttype":"dos"}
         ]
      },
      {"name":"nvme0n1","path":"/dev/nvme0n1","size":1024209543168,"type":"disk","fstype":null,"label":null,"partlabel":null,"mountpoint":null,"uuid":null,"model":"Fast NVMe 1TB","tran":"nvme","rm":false,"parttype":null,"pttype":"gpt",
         "children": [
            {"name":"nvme0n1p1","path":"/dev/nvme0n1p1","size":272629760,"type":"part","fstype":"vfat","label":"SYSTEM","partlabel":"EFI system partition","mountpoint":null,"uuid":"1234-ABCD","model":null,"tran":null,"rm":false,"parttype":"C12A7328-F81F-11D2-BA4B-00A0C93EC93B","pttype":"gpt"},
            {"name":"nvme0n1p2","path":"/dev/nvme0n1p2","size":16777216,"type":"part","fstype":null,"label":null,"partlabel":"Reserved partition","mountpoint":null,"uuid":null,"model":null,"tran":null,"rm":false,"parttype":"e3c9e316-0b5c-4db8-817d-f92df00215ae","pttype":"gpt"},
            {"name":"nvme0n1p3","path":"/dev/nvme0n1p3","size":536870912000,"type":"part","fstype":"ntfs","label":"OS","partlabel":"Basic data partition","mountpoint":null,"uuid":"01D9AAAA","model":null,"tran":null,"rm":false,"parttype":"ebd0a0a2-b9e5-4433-87c0-68b6b72699c7","pttype":"gpt"},
            {"name":"nvme0n1p4","path":"/dev/nvme0n1p4","size":107374182400,"type":"part","fstype":"ext4","label":"arena","partlabel":"","mountpoint":null,"uuid":"bbbb-2222","model":null,"tran":null,"rm":false,"parttype":"0fc63daf-8483-4772-8e79-3d69d8477de4","pttype":"gpt"},
            {"name":"nvme0n1p5","path":"/dev/nvme0n1p5","size":10737418240,"type":"part","fstype":"ext4","label":"small","partlabel":"","mountpoint":null,"uuid":"cccc-3333","model":null,"tran":null,"rm":false,"parttype":"0fc63daf-8483-4772-8e79-3d69d8477de4","pttype":"gpt"}
         ]
      },
      {"name":"zram0","path":"/dev/zram0","size":4294967296,"type":"disk","fstype":null,"label":null,"partlabel":null,"mountpoint":"[SWAP]","uuid":null,"model":null,"tran":null,"rm":false,"parttype":null,"pttype":null}
   ]
}"#;

    /// An installed machine (not live): the system runs from sda (LUKS + `/` on a crypt child),
    /// a tiny virtio disk and an mmc card. Old lsblk style (numbers as strings, `mountpoints`).
    pub const LSBLK_INSTALLED: &str = r#"{
   "blockdevices": [
      {"name":"sda","path":"/dev/sda","size":"256060514304","type":"disk","fstype":null,"label":null,"partlabel":null,"mountpoints":[null],"uuid":null,"model":"SATA SSD","tran":"sata","rm":"0","parttype":null,"pttype":"gpt",
         "children": [
            {"name":"sda1","path":"/dev/sda1","size":"536870912","type":"part","fstype":"vfat","label":"","partlabel":"","mountpoints":["/boot/efi"],"uuid":"EEEE-0001","model":null,"tran":null,"rm":"0","parttype":"c12a7328-f81f-11d2-ba4b-00a0c93ec93b","pttype":"gpt"},
            {"name":"sda2","path":"/dev/sda2","size":"255522586624","type":"part","fstype":"crypto_LUKS","label":null,"partlabel":"","mountpoints":[null],"uuid":"luks-1","model":null,"tran":null,"rm":"0","parttype":"0fc63daf-8483-4772-8e79-3d69d8477de4","pttype":"gpt",
               "children": [
                  {"name":"cryptroot","path":"/dev/mapper/cryptroot","size":"255505809408","type":"crypt","fstype":"btrfs","label":null,"partlabel":null,"mountpoints":["/home","/"],"uuid":"r00t","model":null,"tran":null,"rm":"0","parttype":null,"pttype":null}
               ]
            }
         ]
      },
      {"name":"vda","path":"/dev/vda","size":"8589934592","type":"disk","fstype":null,"label":null,"partlabel":null,"mountpoints":[null],"uuid":null,"model":"","tran":"virtio","rm":"0","parttype":null,"pttype":null},
      {"name":"mmcblk0","path":"/dev/mmcblk0","size":"63864569856","type":"disk","fstype":null,"label":null,"partlabel":null,"mountpoints":[null],"uuid":null,"model":null,"tran":"","rm":"1","parttype":null,"pttype":"dos",
         "children": [
            {"name":"mmcblk0p1","path":"/dev/mmcblk0p1","size":"63863521280","type":"part","fstype":"exfat","label":"CARD","partlabel":null,"mountpoints":[null],"uuid":"CA-RD","model":null,"tran":null,"rm":"1","parttype":"0x7","pttype":"dos"}
         ]
      }
   ]
}"#;

    #[test]
    fn partition_paths() {
        assert_eq!(partition_path("/dev/nvme0n1", 1), "/dev/nvme0n1p1");
        assert_eq!(partition_path("/dev/mmcblk0", 2), "/dev/mmcblk0p2");
        assert_eq!(partition_path("/dev/loop7", 3), "/dev/loop7p3");
        assert_eq!(partition_path("/dev/sda", 1), "/dev/sda1");
        assert_eq!(partition_path("/dev/vda", 2), "/dev/vda2");
        assert_eq!(partition_path("/dev/xvdb", 10), "/dev/xvdb10");
        assert_eq!(partition_path("sdc", 4), "sdc4");
        assert_eq!(partition_path("nvme1n1", 4), "nvme1n1p4");
    }

    #[test]
    fn disk_and_number_of_partition() {
        assert_eq!(disk_of_partition("/dev/nvme0n1p3").as_deref(), Some("/dev/nvme0n1"));
        assert_eq!(disk_of_partition("/dev/mmcblk0p1").as_deref(), Some("/dev/mmcblk0"));
        assert_eq!(disk_of_partition("/dev/sda12").as_deref(), Some("/dev/sda"));
        assert_eq!(disk_of_partition("/dev/vdb1").as_deref(), Some("/dev/vdb"));
        assert_eq!(disk_of_partition("/dev/sda"), None);
        assert_eq!(partition_number("/dev/nvme0n1p3"), Some(3));
        assert_eq!(partition_number("/dev/sda12"), Some(12));
        assert_eq!(partition_number("/dev/sda"), None);
        for (d, n) in [("/dev/nvme0n1", 7), ("/dev/sda", 2), ("/dev/loop3", 1), ("/dev/vda", 15)] {
            let p = partition_path(d, n);
            assert_eq!(disk_of_partition(&p).as_deref(), Some(d));
            assert_eq!(partition_number(&p), Some(n));
        }
    }

    #[test]
    fn lsblk_arena_live_usb() {
        let (disks, live, active) = parse_lsblk_json(LSBLK_ARENA).unwrap();
        // loop and zram are not disks
        let names: Vec<&str> = disks.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["sda", "sdb", "nvme0n1"]);
        assert_eq!(live.as_deref(), Some("/dev/sdb"));
        assert_eq!(active, None, "a live session has no active root disk");
        let usb = &disks[1];
        assert!(usb.is_live_media && usb.removable && !usb.is_active_root);
        assert_eq!(usb.transport, "usb");
        let nv = &disks[2];
        assert_eq!(nv.model, "Fast NVMe 1TB");
        assert_eq!(nv.size_bytes, 1024209543168);
        assert_eq!(nv.pttype, "gpt");
        assert_eq!(nv.partitions.len(), 5);
        let esp = &nv.partitions[0];
        assert!(esp.is_esp, "upper-case GPT ESP type detected");
        assert_eq!(esp.parttype, ESP_PARTTYPE);
        assert_eq!(esp.os_hint.as_deref(), Some("EFI system"));
        assert!(!nv.partitions[1].is_esp);
        assert_eq!(nv.partitions[1].os_hint.as_deref(), Some("Reserved (other system)"));
        assert_eq!(nv.partitions[2].fstype, "ntfs");
        assert_eq!(nv.partitions[2].os_hint.as_deref(), Some("NTFS data / other system"));
        let arena = &nv.partitions[3];
        assert_eq!(arena.path, "/dev/nvme0n1p4");
        assert_eq!(arena.label, "arena");
        assert_eq!(arena.uuid, "bbbb-2222");
        assert_eq!(arena.size_bytes, 100 * GIB);
        assert_eq!(arena.mountpoint, None);
        assert!(!disks[0].removable && !disks[0].is_live_media);
        assert_eq!(disks[0].partitions[0].os_hint.as_deref(), Some("Linux file system"));
    }

    #[test]
    fn lsblk_installed_system_and_old_format() {
        let (disks, live, active) = parse_lsblk_json(LSBLK_INSTALLED).unwrap();
        assert_eq!(live, None);
        assert_eq!(active.as_deref(), Some("/dev/sda"), "`/` on a crypt child marks its disk");
        let sda = &disks[0];
        assert!(sda.is_active_root);
        assert_eq!(sda.size_bytes, 256060514304, "sizes given as strings parse");
        assert!(sda.partitions[0].is_esp);
        assert_eq!(sda.partitions[0].mountpoint.as_deref(), Some("/boot/efi"));
        assert_eq!(sda.partitions[1].mountpoint.as_deref(), Some("/home"), "crypt child's mount is reported");
        assert_eq!(sda.partitions[1].os_hint.as_deref(), Some("Encrypted (LUKS)"));
        let vda = &disks[1];
        assert!(vda.partitions.is_empty() && !vda.removable);
        assert_eq!(vda.transport, "virtio");
        let mmc = &disks[2];
        assert!(mmc.removable);
        assert_eq!(mmc.partitions[0].path, partition_path("/dev/mmcblk0", 1));
    }

    #[test]
    fn lsblk_minimal_columns_and_errors() {
        let j = r#"{"blockdevices":[{"name":"sdz","size":20000000000,"type":"disk","children":[{"name":"sdz1","size":1000,"type":"part","fstype":"vfat","label":"EFI"}]}]}"#;
        let (d, _, _) = parse_lsblk_json(j).unwrap();
        assert_eq!(d[0].path, "/dev/sdz");
        assert_eq!(d[0].partitions[0].path, "/dev/sdz1");
        assert!(d[0].partitions[0].is_esp, "vfat labelled EFI counts as ESP");
        assert!(parse_lsblk_json("{}").is_err());
        assert!(parse_lsblk_json("not json").is_err());
    }

    #[test]
    fn esp_detection_real_ventoy_layout() {
        // Real hardware: Ventoy stick + GPT disk with custom-labelled ESP.
        let j = r#"{"blockdevices":[
          {"name":"sdb","path":"/dev/sdb","size":500107862016,"type":"disk","pttype":"gpt","children":[
            {"name":"sdb2","path":"/dev/sdb2","size":536870912,"type":"part","fstype":"vfat","label":"EFI_ARENA","partlabel":"EFI_ARENA","parttype":"c12a7328-f81f-11d2-ba4b-00a0c93ec93b"},
            {"name":"sdb3","path":"/dev/sdb3","size":161061273600,"type":"part","fstype":"ext4","label":"","partlabel":"NFUA_ARENA","parttype":"0fc63daf-8483-4772-8e79-3d69d8477de4"},
            {"name":"sdb5","path":"/dev/sdb5","size":536870912,"type":"part","fstype":"vfat","label":"EFI_QVO","partlabel":"","parttype":"ebd0a0a2-b9e5-4433-87c0-68b6b72699c7"}]},
          {"name":"sdc","path":"/dev/sdc","size":64023257088,"type":"disk","pttype":"gpt","children":[
            {"name":"sdc2","path":"/dev/sdc2","size":33554432,"type":"part","fstype":"vfat","label":"VTOYEFI","partlabel":"VTOYEFI","parttype":"ebd0a0a2-b9e5-4433-87c0-68b6b72699c7"}]}]}"#;
        let (d, _, _) = parse_lsblk_json(j).unwrap();
        assert!(d[0].partitions[0].is_esp, "EFI_ARENA with the real ESP GUID");
        assert!(!d[0].partitions[1].is_esp);
        assert!(d[0].partitions[2].is_esp, "vfat labelled EFI_* counts as ESP");
        assert!(!d[1].partitions[0].is_esp, "Ventoy's VTOYEFI is not an ESP");
        // pinned to the UEFI spec (both once had a 1-digit typo that reached sfdisk)
        assert_eq!(ESP_PARTTYPE, "c12a7328-f81f-11d2-ba4b-00a0c93ec93b");
        assert_eq!(LINUX_PARTTYPE, "0fc63daf-8483-4772-8e79-3d69d8477de4");
        assert!(is_esp("", "vfat", "", "EFI System Partition", &[]));
        assert!(!is_esp("", "ext4", "EFI_X", "", &[]), "non-vfat never by name");
        assert_eq!(d[0].partitions[0].display_name(), "EFI_ARENA");
        assert_eq!(d[0].partitions[1].display_name(), "NFUA_ARENA", "partlabel when the label is empty");
        let generic = PartInfo { partlabel: "Basic data partition".into(), ..Default::default() };
        assert_eq!(generic.display_name(), "");
    }

    #[test]
    fn probe_lookups() {
        let (disks, live_disk, active_root_disk) = parse_lsblk_json(LSBLK_ARENA).unwrap();
        let p = SystemProbe { disks, live_disk, active_root_disk, ..Default::default() };
        assert!(p.disk("/dev/sda").is_some());
        let (d, part) = p.partition("/dev/nvme0n1p4").unwrap();
        assert_eq!((d.name.as_str(), part.label.as_str()), ("nvme0n1", "arena"));
        let targets: Vec<&str> = p.target_disks().map(|d| d.name.as_str()).collect();
        assert_eq!(targets, ["sda", "nvme0n1"]);
        let esps: Vec<&str> = p.esp_candidates().iter().map(|p| p.path.as_str()).collect();
        assert_eq!(esps, ["/dev/nvme0n1p1"], "the live stick's ESP is not offered");
    }

    #[test]
    fn os_prober_parse_and_apply() {
        let out = "/dev/nvme0n1p1@/efi/Boot/bootmgfw.efi:Other System Boot Manager:Other:efi\n\
                   /dev/sda1:Some Linux 1.0 (1.0):Linux:linux\nbroken line\n";
        let e = parse_os_prober(out);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].device, "/dev/nvme0n1p1");
        assert_eq!(e[0].kind, "efi");
        assert_eq!(e[1].short_name, "Linux");
        let (mut disks, _, _) = parse_lsblk_json(LSBLK_ARENA).unwrap();
        apply_os_prober(&mut disks, &e);
        assert_eq!(disks[0].partitions[0].os_hint.as_deref(), Some("Some Linux 1.0 (1.0)"));
    }

    #[test]
    fn small_parsers() {
        assert!((parse_meminfo_gb("MemTotal:       16303324 kB\nMemFree: 1 kB\n") - 15.548).abs() < 0.01);
        assert_eq!(parse_meminfo_gb(""), 0.0);
        assert_eq!(parse_mode("2560x1440\n"), Some((2560, 1440)));
        assert_eq!(parse_mode("1920x1080i"), Some((1920, 1080)));
        assert_eq!(parse_mode("junk"), None);
        assert_eq!(gpu_vendor_name("0x10de"), "nvidia");
        assert_eq!(gpu_vendor_name("0x1002"), "amd");
        assert_eq!(gpu_vendor_name("0x8086"), "intel");
        assert_eq!(gpu_vendor_name("0x1234"), "virtual");
        assert_eq!(gpu_vendor_name("0xabcd"), "other");
    }

    #[test]
    fn fake_sysfs_gpu_and_screen() {
        let t = crate::testutil::TempDir::new("probe-sys");
        let pci = t.path().join("bus/pci/devices");
        for (dev, class, vendor) in [("0000:00:02.0", "0x030000", "0x8086"), ("0000:01:00.0", "0x030200", "0x10de"), ("0000:00:1f.3", "0x040300", "0x8086")] {
            std::fs::create_dir_all(pci.join(dev)).unwrap();
            std::fs::write(pci.join(dev).join("class"), class).unwrap();
            std::fs::write(pci.join(dev).join("vendor"), vendor).unwrap();
        }
        assert_eq!(detect_gpu_vendor(t.path()), "nvidia", "the discrete card wins");
        let drm = t.path().join("class/drm");
        for (c, st, modes) in [("card0-eDP-1", "disconnected", ""), ("card0-HDMI-A-1", "connected", "3840x2160\n1920x1080\n")] {
            std::fs::create_dir_all(drm.join(c)).unwrap();
            std::fs::write(drm.join(c).join("status"), st).unwrap();
            std::fs::write(drm.join(c).join("modes"), modes).unwrap();
        }
        std::fs::create_dir_all(drm.join("card0")).unwrap();
        assert_eq!(detect_screen(t.path()), Some((3840, 2160)));
        assert_eq!(detect_gpu_vendor(&t.path().join("none")), "unknown");
    }

    #[test]
    fn used_space_parsers_and_lsblk_fsused() {
        let ntfs_out = "\
ntfsresize v2022.10.3 (libntfs-3g)\n\
Current volume size: 536870912000 bytes (536871 MB)\n\
Space in use       : 180000 MB (33.5%)\n\
Collecting resizing constraints ...\n\
You might resize at 184320000000 bytes or 184320 MB (freeing 352551 MB).\n";
        assert_eq!(parse_ntfsresize_info_bytes(ntfs_out), Some(184_320_000_000));
        assert_eq!(parse_ntfsresize_info_bytes("Space in use       : 45000 MB (22,1%)\n"), Some(45_000_000_000));
        assert_eq!(parse_ntfsresize_info_bytes("nothing useful\n"), None);

        let ext4_out = "\
dumpe2fs 1.47.2\n\
Block count:              26214400\n\
Free blocks:              19660800\n\
Block size:               4096\n";
        assert_eq!(parse_dumpe2fs_used_bytes(ext4_out), Some(6_553_600 * 4096));
        assert_eq!(parse_dumpe2fs_used_bytes("Block count: 10\nFree blocks: 20\nBlock size: 4096\n"), None);

        let lsblk = r#"{"blockdevices":[{"name":"nvme0n1","size":500107862016,"type":"disk","pttype":"gpt","children":[
            {"name":"nvme0n1p1","size":536870912,"type":"part","fstype":"vfat","parttype":"c12a7328-f81f-11d2-ba4b-00a0c93ec93b","fsused":null},
            {"name":"nvme0n1p2","size":499570000000,"type":"part","fstype":"ext4","fsused":85899345920}
        ]}]}"#;
        let (disks, _, _) = parse_lsblk_json(lsblk).unwrap();
        assert_eq!(disks[0].partitions[0].used_bytes, None);
        assert_eq!(disks[0].partitions[1].used_bytes, Some(85_899_345_920));
    }

    #[test]
    fn route_table_online_detection() {
        let up = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
                  wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
                  wlan0\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0\n";
        assert!(parse_proc_net_route_has_default_gw(up));

        let lan_only = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
                        eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
        assert!(!parse_proc_net_route_has_default_gw(lan_only));
        assert!(!parse_proc_net_route_has_default_gw(""));
    }

    #[test]
    fn sanitize_strips_ansi_control_and_bidi_and_verify_target_catches_changes() {
        assert_eq!(
            sanitize_probed_text("  Samsung\x1b[31m\u{202E} SSD\x1b]0;title\x07\n\r\t "),
            "Samsung SSD"
        );
        let j = r#"{"blockdevices":[{"name":"sda","size":100000000000,"type":"disk","model":"Bad\u001b[31mDisk\u202e","pttype":"gpt","children":[
            {"name":"sda1","size":500000000,"type":"part","fstype":"ext4","label":"Lbl\u202aX\nY","uuid":"u1"}
        ]}]}"#;
        let (disks, _, _) = parse_lsblk_json(j).unwrap();
        assert_eq!(disks[0].model, "BadDisk");
        assert_eq!(disks[0].partitions[0].label, "LblXY");
        let e = parse_os_prober("/dev/sda1:Fake\x1b[1mOS\u{202E}:OS\x07:linux\n");
        assert_eq!((e[0].long_name.as_str(), e[0].short_name.as_str()), ("FakeOS", "OS"));

        let (base_disks, live_disk, active_root_disk) = parse_lsblk_json(LSBLK_ARENA).unwrap();
        let planned = SystemProbe { disks: base_disks, live_disk, active_root_disk, ..Default::default() };
        let mode = crate::plan::TargetMode::EraseDisk { disk: "/dev/sda".into() };
        assert!(verify_target_disk_unchanged(&planned, &planned, &mode).is_ok());

        let mut changed_uuid = planned.clone();
        changed_uuid.disks[0].partitions[0].uuid = "different-uuid".into();
        assert!(verify_target_disk_unchanged(&planned, &changed_uuid, &mode).unwrap_err().contains("changed before install"));

        let mut swapped_model = planned.clone();
        swapped_model.disks[0].model = "Completely Different Disk".into();
        assert!(verify_target_disk_unchanged(&planned, &swapped_model, &mode).unwrap_err().contains("changed before install"));
    }

    #[test]
    fn apply_enrichment_merges_os_hints_and_used_bytes() {
        let (disks, live_disk, active_root_disk) = parse_lsblk_json(LSBLK_ARENA).unwrap();
        let mut probe = SystemProbe { disks, live_disk, active_root_disk, ..Default::default() };
        let mut ids = std::collections::HashMap::new();
        for d in &probe.disks {
            for p in &d.partitions {
                ids.insert(
                    p.path.clone(),
                    PartIdentity {
                        uuid: p.uuid.clone(),
                        partuuid: p.partuuid.clone(),
                        start_sector: p.start_sector,
                        size_bytes: p.size_bytes,
                        fstype: p.fstype.clone(),
                    },
                );
            }
        }
        let enr = ProbeEnrichment {
            os_entries: parse_os_prober("/dev/nvme0n1p3:CachyOS Linux:CachyOS:linux\n"),
            used_bytes: vec![("/dev/nvme0n1p3".into(), 90 * GIB), ("/dev/nvme0n1p4".into(), 12 * GIB)],
            part_identities: ids,
        };
        apply_enrichment(&mut probe, &enr);
        let (_, p3) = probe.partition("/dev/nvme0n1p3").unwrap();
        assert_eq!(p3.os_hint.as_deref(), Some("CachyOS Linux"));
        assert_eq!(p3.used_bytes, Some(90 * GIB));
        let (_, p4) = probe.partition("/dev/nvme0n1p4").unwrap();
        assert_eq!(p4.used_bytes, Some(12 * GIB));
    }

    #[test]
    fn apply_enrichment_rejects_identity_mismatch() {
        let (disks, live_disk, active_root_disk) = parse_lsblk_json(LSBLK_ARENA).unwrap();
        let mut probe = SystemProbe { disks, live_disk, active_root_disk, ..Default::default() };
        let orig_hint = probe.partition("/dev/nvme0n1p3").unwrap().1.os_hint.clone();

        // Stale UUID mismatch -> must NOT stamp os_hint or used_bytes
        let mut bad_ids = std::collections::HashMap::new();
        bad_ids.insert(
            "/dev/nvme0n1p3".into(),
            PartIdentity { uuid: "WRONG-UUID".into(), size_bytes: 536870912000, fstype: "ntfs".into(), ..Default::default() },
        );
        // Stale size mismatch -> must NOT stamp used_bytes
        bad_ids.insert(
            "/dev/nvme0n1p4".into(),
            PartIdentity { uuid: "bbbb-2222".into(), size_bytes: 999, fstype: "ext4".into(), ..Default::default() },
        );
        let stale = ProbeEnrichment {
            os_entries: parse_os_prober("/dev/nvme0n1p3:Wrong OS:Wrong:linux\n"),
            used_bytes: vec![("/dev/nvme0n1p3".into(), 10 * GIB), ("/dev/nvme0n1p4".into(), 5 * GIB)],
            part_identities: bad_ids,
        };
        apply_enrichment(&mut probe, &stale);
        let (_, p3) = probe.partition("/dev/nvme0n1p3").unwrap();
        assert_eq!(p3.os_hint, orig_hint);
        assert_eq!(p3.used_bytes, None);
        let (_, p4) = probe.partition("/dev/nvme0n1p4").unwrap();
        assert_eq!(p4.used_bytes, None);

        // Missing identity entry (fail-closed) -> must NOT stamp
        let empty_ids = ProbeEnrichment {
            os_entries: parse_os_prober("/dev/nvme0n1p3:Ghost OS:Ghost:linux\n"),
            used_bytes: vec![("/dev/nvme0n1p3".into(), 10 * GIB)],
            part_identities: std::collections::HashMap::new(),
        };
        apply_enrichment(&mut probe, &empty_ids);
        let (_, p3) = probe.partition("/dev/nvme0n1p3").unwrap();
        assert_eq!(p3.os_hint, orig_hint);
        assert_eq!(p3.used_bytes, None);
    }

    #[test]
    fn verify_target_disk_unchanged_rejects_newly_mounted_and_active_holders_and_ignores_os_prober_mount() {
        let (base_disks, live_disk, active_root_disk) = parse_lsblk_json(LSBLK_ARENA).unwrap();
        let planned = SystemProbe { disks: base_disks, live_disk, active_root_disk, ..Default::default() };

        // EraseDisk: newly mounted partition on target disk -> rejected
        let mut newly_mounted = planned.clone();
        newly_mounted.disks[0].partitions[0].mountpoint = Some("/mnt/usb".into());
        let erase = crate::plan::TargetMode::EraseDisk { disk: "/dev/sda".into() };
        assert!(
            verify_target_disk_unchanged(&planned, &newly_mounted, &erase)
                .unwrap_err()
                .contains("is now mounted at /mnt/usb")
        );

        // ReplacePartition: newly mounted target root -> rejected
        let mut mounted_root = planned.clone();
        mounted_root.disks[2].partitions[3].mountpoint = Some("/media/arena".into());
        let repl = crate::plan::TargetMode::ReplacePartition {
            root_part: "/dev/nvme0n1p4".into(),
            efi_part: Some("/dev/nvme0n1p1".into()),
        };
        assert!(
            verify_target_disk_unchanged(&planned, &mounted_root, &repl)
                .unwrap_err()
                .contains("is now mounted at /media/arena")
        );

        // Active unmounted dm-crypt holder -> rejected
        let mut with_holder = planned.clone();
        with_holder.disks[2].partitions[3].active_holders = vec!["/dev/mapper/cryptroot".into()];
        assert!(
            verify_target_disk_unchanged(&planned, &with_holder, &repl)
                .unwrap_err()
                .contains("active device mapping(s)")
        );

        // Transient /var/lib/os-prober/mount is stripped by parse_lsblk_json & ignored by verify_target_disk_unchanged
        let j_osprober = r#"{"blockdevices":[{"name":"sda","size":100000000000,"type":"disk","pttype":"gpt","children":[
            {"name":"sda1","size":500000000,"type":"part","fstype":"ext4","mountpoint":"/var/lib/os-prober/mount","uuid":"u1"},
            {"name":"sda2","size":500000000,"type":"part","fstype":"crypto_LUKS","mountpoint":null,"uuid":"u2",
             "children":[{"name":"crypttest","path":"/dev/mapper/crypttest","type":"crypt","fstype":"btrfs","mountpoint":null}]}
        ]}]}"#;
        let (parsed, _, _) = parse_lsblk_json(j_osprober).unwrap();
        assert_eq!(parsed[0].partitions[0].mountpoint, None, "transient os-prober mount ignored");
        assert_eq!(parsed[0].partitions[1].mountpoint, None);
        assert_eq!(parsed[0].partitions[1].active_holders, vec!["/dev/mapper/crypttest"]);

        let mut os_prober_live = planned.clone();
        os_prober_live.disks[0].partitions[0].mountpoint = Some("/var/lib/os-prober/mount".into());
        assert!(verify_target_disk_unchanged(&planned, &os_prober_live, &erase).is_ok());
    }

    #[test]
    fn dev_to_parent_disk_resolves_partition_and_dm_slave() {
        let t = crate::testutil::TempDir::new("sys-dev-parent");
        let sys = t.path();
        // Regular partition: 8:17 -> devices/block/sdb/sdb1 (has `partition` file)
        let sdb1 = sys.join("devices/pci0/block/sdb/sdb1");
        std::fs::create_dir_all(&sdb1).unwrap();
        std::fs::write(sdb1.join("partition"), "1\n").unwrap();
        std::fs::write(sdb1.join("dev"), "8:17\n").unwrap();
        std::fs::create_dir_all(sys.join("dev/block")).unwrap();
        std::os::unix::fs::symlink(&sdb1, sys.join("dev/block/8:17")).unwrap();
        assert_eq!(dev_to_parent_disk(sys, 8, 17).as_deref(), Some("/dev/sdb"));

        // Stacked Ventoy dm-0: 253:0 -> slaves/sdb1 -> /dev/sdb
        let dm0 = sys.join("devices/virtual/block/dm-0");
        std::fs::create_dir_all(dm0.join("slaves")).unwrap();
        std::os::unix::fs::symlink(&sdb1, dm0.join("slaves/sdb1")).unwrap();
        std::os::unix::fs::symlink(&dm0, sys.join("dev/block/253:0")).unwrap();
        assert_eq!(dev_to_parent_disk(sys, 253, 0).as_deref(), Some("/dev/sdb"));

        // Anonymous tmpfs major 0 -> None
        assert_eq!(dev_to_parent_disk(sys, 0, 42), None);
        assert!(dev_to_parent_disks(sys, 0, 42).is_empty());
    }

    #[test]
    fn dev_to_parent_disks_collects_all_multi_slaves_and_breaks_cycles() {
        let t = crate::testutil::TempDir::new("sys-dev-multislave");
        let sys = t.path();
        std::fs::create_dir_all(sys.join("dev/block")).unwrap();

        let sdb1 = sys.join("devices/pci0/block/sdb/sdb1");
        std::fs::create_dir_all(&sdb1).unwrap();
        std::fs::write(sdb1.join("partition"), "1\n").unwrap();
        std::fs::write(sdb1.join("dev"), "8:17\n").unwrap();
        std::os::unix::fs::symlink(&sdb1, sys.join("dev/block/8:17")).unwrap();

        let sdc1 = sys.join("devices/pci0/block/sdc/sdc1");
        std::fs::create_dir_all(&sdc1).unwrap();
        std::fs::write(sdc1.join("partition"), "1\n").unwrap();
        std::fs::write(sdc1.join("dev"), "8:33\n").unwrap();
        std::os::unix::fs::symlink(&sdc1, sys.join("dev/block/8:33")).unwrap();

        // Multi-slave RAID/LVM device md0 backed by BOTH sdb1 and sdc1
        let md0 = sys.join("devices/virtual/block/md0");
        std::fs::create_dir_all(md0.join("slaves")).unwrap();
        std::fs::write(md0.join("dev"), "9:0\n").unwrap();
        std::os::unix::fs::symlink(&sdb1, md0.join("slaves/sdb1")).unwrap();
        std::os::unix::fs::symlink(&sdc1, md0.join("slaves/sdc1")).unwrap();
        std::os::unix::fs::symlink(&md0, sys.join("dev/block/9:0")).unwrap();
        assert_eq!(dev_to_parent_disks(sys, 9, 0), vec!["/dev/sdb", "/dev/sdc"]);

        // Cyclic slave graph: dm-0 -> dm-1 -> dm-0 + sdb1 (must terminate cleanly and collect /dev/sdb)
        let dm0 = sys.join("devices/virtual/block/dm-0");
        let dm1 = sys.join("devices/virtual/block/dm-1");
        std::fs::create_dir_all(dm0.join("slaves")).unwrap();
        std::fs::create_dir_all(dm1.join("slaves")).unwrap();
        std::fs::write(dm0.join("dev"), "253:0\n").unwrap();
        std::fs::write(dm1.join("dev"), "253:1\n").unwrap();
        std::os::unix::fs::symlink(&dm1, dm0.join("slaves/dm-1")).unwrap();
        std::os::unix::fs::symlink(&dm0, dm1.join("slaves/dm-0")).unwrap();
        std::os::unix::fs::symlink(&sdb1, dm1.join("slaves/sdb1")).unwrap();
        std::os::unix::fs::symlink(&dm0, sys.join("dev/block/253:0")).unwrap();
        std::os::unix::fs::symlink(&dm1, sys.join("dev/block/253:1")).unwrap();
        assert_eq!(dev_to_parent_disks(sys, 253, 0), vec!["/dev/sdb"]);
    }

    #[test]
    fn whole_disk_mounts_holders_and_stable_identity_are_retained_and_checked() {
        let j = r#"{"blockdevices":[
          {"name":"sda","path":"/dev/sda","size":100000000000,"type":"disk","fstype":"ext4","mountpoint":"/mnt/rawdisk","model":"Blank SSD","serial":"SER-111","wwn":"0x5000000000000001","pttype":""},
          {"name":"sdb","path":"/dev/sdb","size":100000000000,"type":"disk","fstype":"crypto_LUKS","mountpoint":null,"model":"Blank SSD","serial":"SER-222","wwn":"0x5000000000000002","pttype":"",
           "children":[
             {"name":"cryptraw","path":"/dev/mapper/cryptraw","type":"crypt","fstype":"btrfs","mountpoint":null}
           ]},
          {"name":"sdc","path":"/dev/sdc","size":100000000000,"type":"disk","model":"Blank SSD","serial":"SER-333","wwn":"0x5000000000000003","pttype":"gpt",
           "children":[
             {"name":"sdc1","path":"/dev/sdc1","size":50000000000,"type":"part","fstype":"ext4","uuid":"u1","partuuid":"pu-1111","start":2048}
           ]}
        ]}"#;
        let (disks, _, _) = parse_lsblk_json(j).unwrap();
        assert_eq!(disks[0].mountpoint.as_deref(), Some("/mnt/rawdisk"));
        assert!(disks[0].active_holders.is_empty());
        assert_eq!(disks[0].serial, "SER-111");
        assert_eq!(disks[0].wwn, "0x5000000000000001");
        assert_eq!(disks[1].mountpoint, None);
        assert_eq!(disks[1].active_holders, vec!["/dev/mapper/cryptraw"]);
        assert_eq!(disks[2].partitions[0].partuuid, "pu-1111");
        assert_eq!(disks[2].partitions[0].start_sector, Some(2048));

        let planned = SystemProbe { disks: disks.clone(), ..Default::default() };
        let erase_c = crate::plan::TargetMode::EraseDisk { disk: "/dev/sdc".into() };
        assert!(verify_target_disk_unchanged(&planned, &planned, &erase_c).is_ok());

        // Identical size/model blank disk swapped (different WWN or serial) -> rejected!
        let mut swapped_wwn = planned.clone();
        swapped_wwn.disks[2].wwn = "0x5000000000009999".into();
        assert!(verify_target_disk_unchanged(&planned, &swapped_wwn, &erase_c).unwrap_err().contains("changed before install"));

        let mut swapped_serial = planned.clone();
        swapped_serial.disks[2].serial = "SER-999".into();
        assert!(verify_target_disk_unchanged(&planned, &swapped_serial, &erase_c).unwrap_err().contains("changed before install"));

        // Partition PARTUUID or start_sector changed -> rejected!
        let mut moved_start = planned.clone();
        moved_start.disks[2].partitions[0].start_sector = Some(4096);
        assert!(verify_target_disk_unchanged(&planned, &moved_start, &erase_c).unwrap_err().contains("changed before install"));

        let mut changed_partuuid = planned.clone();
        changed_partuuid.disks[2].partitions[0].partuuid = "pu-9999".into();
        assert!(verify_target_disk_unchanged(&planned, &changed_partuuid, &erase_c).unwrap_err().contains("changed before install"));

        // Whole-disk mount or holder appearing before erase -> rejected!
        let mut raw_mounted = planned.clone();
        raw_mounted.disks[2].mountpoint = Some("/mnt/whole".into());
        assert!(verify_target_disk_unchanged(&planned, &raw_mounted, &erase_c).unwrap_err().contains("mounted at /mnt/whole"));

        let mut raw_holder = planned.clone();
        raw_holder.disks[2].active_holders = vec!["/dev/mapper/cryptraw".into()];
        assert!(verify_target_disk_unchanged(&planned, &raw_holder, &erase_c).unwrap_err().contains("active device mapping(s)"));
    }
}
