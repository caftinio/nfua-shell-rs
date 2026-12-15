//! Small, audited btrfs layer for NFUA OS system snapshots.
//!
//! * [`ioctl`]: raw numbers and structures of the btrfs ioctls used here.
//! * Safe calls: read-only / writable snapshots, read-only flag, subvolume info, delete by tree id,
//!   filesystem info and free-space accounting from `/sys/fs/btrfs`.
//! * [`layout`]: the subvolume layout every install uses (one source of truth for the installer and
//!   the root helper).
//! * [`grubenv`]: the 1024-byte GRUB environment block on the EFI system partition.
//! * [`bootcount`]: the failed-start counter that falls back to the previous working snapshot.
//! * [`pe`]: whether a kernel image carries an Authenticode signature (Secure Boot).
//!
//! Every path a call acts on is a directory the caller already opened, so a swapped name can never
//! redirect a snapshot or a delete.

#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

pub mod bootcount;
pub mod grubenv;
pub mod ioctl;
pub mod layout;
pub mod pe;

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// The root folder of every btrfs subvolume has this inode number.
pub const SUBVOLUME_INODE: u64 = 256;

/// Identity of one subvolume, as recorded next to a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubvolId {
    pub treeid: u64,
    /// Tree id of the subvolume that holds this one's root folder.
    pub parent_id: u64,
    pub uuid: [u8; 16],
    pub parent_uuid: [u8; 16],
    pub generation: u64,
    pub readonly: bool,
}

impl SubvolId {
    pub fn uuid_text(&self) -> String {
        uuid_text(&self.uuid)
    }
}

/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
pub fn uuid_text(u: &[u8; 16]) -> String {
    let h: String = u.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// A name a snapshot may get below its parent folder: 1..=4039 bytes, no `/`, no NUL, not `.`/`..`.
pub fn valid_name(name: &str) -> bool {
    (1..=ioctl::SUBVOL_NAME_MAX).contains(&name.len())
        && !name.bytes().any(|b| b == b'/' || b == 0)
        && name != "."
        && name != ".."
}

fn invalid(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, m.to_string())
}

/// Open a folder for the calls below: never through a final link, closed on exec.
pub fn open_dir(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

/// Open `name` below an already open folder, never through a link.
pub fn open_below(parent: &File, name: &str) -> io::Result<File> {
    if !valid_name(name) {
        return Err(invalid("not a plain folder name"));
    }
    let c = CString::new(name.as_bytes()).map_err(|_| invalid("name with a NUL byte"))?;
    // SAFETY: `parent` is an open descriptor for the whole call and `c` a valid C string.
    let fd = unsafe {
        libc::openat(parent.as_raw_fd(), c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by openat and is owned by nothing else.
    Ok(unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) })
}

/// The folder is on a btrfs filesystem (`fstatfs` magic).
pub fn is_btrfs(dir: &File) -> io::Result<bool> {
    // SAFETY: a zeroed statfs is a valid out-parameter.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `dir` is open and `st` lives for the call.
    if unsafe { libc::fstatfs(dir.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st.f_type as i64 == ioctl::BTRFS_SUPER_MAGIC)
}

/// The open folder is the root of a subvolume (inode 256 on btrfs).
pub fn is_subvolume_root(dir: &File) -> io::Result<bool> {
    Ok(dir.metadata()?.ino() == SUBVOLUME_INODE && is_btrfs(dir)?)
}

/// `INO_LOOKUP` (`treeid = 0, objectid = 256`) returns the subvolume tree id of `dir` directly
/// from `btrfs_root_id(root)` without searching `tree_root` for `BTRFS_ROOT_BACKREF_KEY`.
pub fn ino_lookup_treeid(dir: &File) -> io::Result<u64> {
    if !is_btrfs(dir)? {
        return Err(invalid("not on btrfs"));
    }
    let mut args = ioctl::InoLookupArgs::for_treeid_query(SUBVOLUME_INODE);
    // SAFETY: `args` is a 4096-byte `btrfs_ioctl_ino_lookup_args`; `dir` is open for the call.
    let rc = unsafe { libc::ioctl(dir.as_raw_fd(), ioctl::INO_LOOKUP, &mut *args as *mut ioctl::InoLookupArgs) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(args.treeid)
}

/// Fallback subvolume info via `INO_LOOKUP` + `TREE_SEARCH` (the same path `libbtrfsutil` uses as
/// root), recovering cleanly when `GET_SUBVOL_INFO` returns `ENOENT` (missing/unmatched
/// `BTRFS_ROOT_BACKREF_KEY` or `btrfs_get_fs_root` check).
pub fn subvol_info_via_tree_search(dir: &File) -> io::Result<SubvolId> {
    let treeid = ino_lookup_treeid(dir)?;
    if treeid < SUBVOLUME_INODE && treeid != 5 {
        return Err(io::Error::from_raw_os_error(libc::ENOENT));
    }
    let mut acc = ioctl::TreeSearchRootAccum::default();
    let mut min_type = ioctl::ROOT_ITEM_KEY;
    let mut min_offset = 0u64;
    for _ in 0..8 {
        let key = ioctl::SearchKey {
            tree_id: ioctl::ROOT_TREE_OBJECTID,
            min_objectid: treeid,
            max_objectid: treeid,
            min_offset,
            max_offset: u64::MAX,
            min_transid: 0,
            max_transid: u64::MAX,
            min_type,
            max_type: ioctl::ROOT_BACKREF_KEY,
            nr_items: 16,
            ..Default::default()
        };
        let mut args = ioctl::SearchArgs::zeroed(key);
        // SAFETY: `args` is a 4096-byte `btrfs_ioctl_search_args`; `dir` is open for the call.
        let rc = unsafe { libc::ioctl(dir.as_raw_fd(), ioctl::TREE_SEARCH, &mut *args as *mut ioctl::SearchArgs) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let n = args.key.nr_items;
        if n == 0 {
            break;
        }
        let parsed = ioctl::parse_tree_search_root_page(treeid, n, &args.buf, &mut acc);
        if parsed == 0 || (acc.found_root_item && acc.parent_id != 0) {
            break;
        }
        if acc.last_offset == u64::MAX {
            if acc.last_type >= ioctl::ROOT_BACKREF_KEY {
                break;
            }
            min_type = acc.last_type + 1;
            min_offset = 0;
        } else {
            min_type = acc.last_type;
            min_offset = acc.last_offset + 1;
        }
    }
    if !acc.found_root_item {
        return Err(io::Error::from_raw_os_error(libc::ENOENT));
    }
    let ro_flag = get_flags(dir).ok().is_some_and(|f| f & ioctl::SUBVOL_RDONLY != 0);
    Ok(SubvolId {
        treeid,
        parent_id: acc.parent_id,
        uuid: acc.uuid,
        parent_uuid: acc.parent_uuid,
        generation: acc.generation,
        readonly: root_item_readonly(acc.flags) || ro_flag,
    })
}

/// `GET_SUBVOL_INFO` of the subvolume whose root folder `dir` is, with `INO_LOOKUP` +
/// `TREE_SEARCH` fallback if `GET_SUBVOL_INFO` returns `ENOENT` or `ENOTTY`.
pub fn subvol_info(dir: &File) -> io::Result<SubvolId> {
    if !is_subvolume_root(dir)? {
        return Err(invalid("not the root folder of a btrfs subvolume"));
    }
    let mut info = Box::<ioctl::SubvolInfo>::default();
    // SAFETY: GET_SUBVOL_INFO writes exactly one `SubvolInfo` (504 bytes, size asserted) into the box.
    let rc = unsafe { libc::ioctl(dir.as_raw_fd(), ioctl::GET_SUBVOL_INFO, &mut *info as *mut ioctl::SubvolInfo) };
    if rc == 0 {
        return Ok(SubvolId {
            treeid: info.treeid,
            parent_id: info.parent_id,
            uuid: info.uuid,
            parent_uuid: info.parent_uuid,
            generation: info.generation,
            readonly: root_item_readonly(info.flags),
        });
    }
    let err = io::Error::last_os_error();
    if matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ENOTTY | libc::EOPNOTSUPP)) {
        if let Ok(fb) = subvol_info_via_tree_search(dir) {
            return Ok(fb);
        }
    }
    Err(err)
}

/// Read-only state from the root-item flags `GET_SUBVOL_INFO` returns (`BTRFS_ROOT_SUBVOL_RDONLY`,
/// bit 0), not the ioctl-argument flag `BTRFS_SUBVOL_RDONLY` (bit 1).
pub fn root_item_readonly(root_flags: u64) -> bool {
    root_flags & ioctl::ROOT_SUBVOL_RDONLY != 0
}

/// Tree id of the subvolume that holds `dir` (any folder on btrfs, not only a subvolume root).
/// Uses `INO_LOOKUP` directly (`btrfs_root_id`), falling back to `GET_SUBVOL_INFO` on `ENOTTY`.
pub fn containing_subvol(dir: &File) -> io::Result<u64> {
    match ino_lookup_treeid(dir) {
        Ok(id) => Ok(id),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTTY | libc::EOPNOTSUPP)) => {
            let mut info = Box::<ioctl::SubvolInfo>::default();
            // SAFETY: GET_SUBVOL_INFO writes exactly one `SubvolInfo` (504 bytes, size asserted) into the box;
            // it describes the subvolume of the inode `dir` is open on.
            let rc = unsafe { libc::ioctl(dir.as_raw_fd(), ioctl::GET_SUBVOL_INFO, &mut *info as *mut ioctl::SubvolInfo) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(info.treeid)
        }
        Err(e) => Err(e),
    }
}

/// The filesystem id (`FS_INFO` fsid) of the btrfs that holds `dir`.
pub fn fsid(dir: &File) -> io::Result<[u8; 16]> {
    Ok(fs_info(dir)?.fsid)
}

fn snapshot(src: &File, dst_parent: &File, name: &str, flags: u64) -> io::Result<()> {
    if !valid_name(name) {
        return Err(invalid("not a valid snapshot name"));
    }
    if !is_subvolume_root(src)? {
        return Err(invalid("the source is not the root folder of a btrfs subvolume"));
    }
    if !is_btrfs(dst_parent)? {
        return Err(invalid("the destination is not on btrfs"));
    }
    let mut args = ioctl::VolArgsV2::zeroed();
    args.fd = i64::from(src.as_raw_fd());
    args.flags = flags;
    args.name[..name.len()].copy_from_slice(name.as_bytes());
    // SAFETY: `args` is a 4096-byte `vol_args_v2` with a NUL-terminated name (the buffer is zeroed and the
    // name is at most 4039 bytes); both descriptors are open for the call.
    let rc = unsafe { libc::ioctl(dst_parent.as_raw_fd(), ioctl::SNAP_CREATE_V2, &mut *args as *mut ioctl::VolArgsV2) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A read-only snapshot of `src` (a subvolume root) named `name` inside `dst_parent`. Atomic: btrfs
/// flushes the source and commits; no data is streamed.
pub fn snapshot_ro(src: &File, dst_parent: &File, name: &str) -> io::Result<()> {
    snapshot(src, dst_parent, name, ioctl::SUBVOL_RDONLY)
}

/// A writable snapshot (the staging copy of a promote).
pub fn snapshot_rw(src: &File, dst_parent: &File, name: &str) -> io::Result<()> {
    snapshot(src, dst_parent, name, 0)
}

/// The subvolume flags (`SUBVOL_GETFLAGS`).
pub fn get_flags(dir: &File) -> io::Result<u64> {
    let mut flags: u64 = 0;
    // SAFETY: SUBVOL_GETFLAGS writes one u64 into `flags`, which lives for the call.
    let rc = unsafe { libc::ioctl(dir.as_raw_fd(), ioctl::SUBVOL_GETFLAGS, &mut flags as *mut u64) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags)
}

/// Turn the read-only flag of a subvolume on or off, keeping every other flag.
pub fn set_readonly(dir: &File, ro: bool) -> io::Result<()> {
    if !is_subvolume_root(dir)? {
        return Err(invalid("not the root folder of a btrfs subvolume"));
    }
    let now = get_flags(dir)?;
    let mut want = if ro { now | ioctl::SUBVOL_RDONLY } else { now & !ioctl::SUBVOL_RDONLY };
    if want == now {
        return Ok(());
    }
    // SAFETY: SUBVOL_SETFLAGS reads one u64 from `want`, which lives for the call.
    let rc = unsafe { libc::ioctl(dir.as_raw_fd(), ioctl::SUBVOL_SETFLAGS, &mut want as *mut u64) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Delete a subvolume **by tree id**. The caller first opened the snapshot folder, checked inode 256
/// and that `subvol_info()` matches what it recorded, so a raced rename can never delete another tree.
/// Tree 5 (the top level) and the first user ids below 256 are refused.
pub fn destroy_by_id(any_dir_on_fs: &File, treeid: u64) -> io::Result<()> {
    if treeid < 256 {
        return Err(invalid("refusing to delete a reserved btrfs tree"));
    }
    if !is_btrfs(any_dir_on_fs)? {
        return Err(invalid("not on btrfs"));
    }
    let mut args = ioctl::VolArgsV2::zeroed();
    args.flags = ioctl::SUBVOL_SPEC_BY_ID;
    args.set_subvolid(treeid);
    // SAFETY: `args` is a valid 4096-byte `vol_args_v2` with SPEC_BY_ID and the id in the union.
    let rc = unsafe { libc::ioctl(any_dir_on_fs.as_raw_fd(), ioctl::SNAP_DESTROY_V2, &mut *args as *mut ioctl::VolArgsV2) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Delete a subvolume directly below an open `parent` folder **by plain name** (`SNAP_DESTROY_V2`
/// without `SUBVOL_SPEC_BY_ID`). Used as a safe fallback inside an owned directory when
/// `GET_SUBVOL_INFO` / `destroy_by_id` cannot resolve `ROOT_BACKREF_KEY` (returns `ENOENT`).
pub fn destroy_by_name(parent: &File, name: &str) -> io::Result<()> {
    if !valid_name(name) {
        return Err(invalid("not a valid subvolume name"));
    }
    if !is_btrfs(parent)? {
        return Err(invalid("not on btrfs"));
    }
    let child = open_below(parent, name)?;
    if !is_subvolume_root(&child)? {
        return Err(invalid("not the root folder of a btrfs subvolume"));
    }
    if fsid(parent)? != fsid(&child)? {
        return Err(invalid("not on the same btrfs as its folder"));
    }
    if let (Ok(pt), Ok(ct)) = (containing_subvol(parent), containing_subvol(&child)) {
        if pt == ct {
            return Err(invalid("refusing to delete the parent's own subvolume"));
        }
    }
    drop(child);
    let mut args = ioctl::VolArgsV2::zeroed();
    args.name[..name.len()].copy_from_slice(name.as_bytes());
    // SAFETY: `args` is a zeroed 4096-byte `vol_args_v2` with NUL-terminated plain `name`;
    // `parent` is open for the call.
    let rc = unsafe { libc::ioctl(parent.as_raw_fd(), ioctl::SNAP_DESTROY_V2, &mut *args as *mut ioctl::VolArgsV2) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `FS_INFO` of the filesystem that holds `dir`.
pub fn fs_info(dir: &File) -> io::Result<ioctl::FsInfo> {
    let mut info = Box::<ioctl::FsInfo>::default();
    // SAFETY: FS_INFO writes one `FsInfo` (1024 bytes, size asserted) into the box.
    let rc = unsafe { libc::ioctl(dir.as_raw_fd(), ioctl::FS_INFO, &mut *info as *mut ioctl::FsInfo) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(*info)
}

/// Free space as btrfs accounts it. Plain `statvfs` is not enough: metadata can run out (the classic
/// btrfs ENOSPC) while data still has room, and freed extents come back only after the cleaner ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Space {
    /// Allocated data chunks not yet used.
    pub free_data: u64,
    /// Device space not given to any chunk yet (usable for data or metadata).
    pub unallocated: u64,
    /// Allocated metadata chunks not yet used.
    pub meta_free: u64,
}

impl Space {
    /// What new data can still use.
    pub fn data_available(&self) -> u64 {
        self.free_data.saturating_add(self.unallocated)
    }

    /// What new metadata can still use.
    pub fn meta_available(&self) -> u64 {
        self.meta_free.saturating_add(self.unallocated)
    }
}

fn read_u64(p: &Path) -> io::Result<u64> {
    let t = std::fs::read_to_string(p)?;
    t.trim().parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("{} is not a number", p.display())))
}

/// Read `<sys>/fs/btrfs/<fsid>/` (`sys` = `/sys` in production, a fake tree in tests).
/// `allocation/{data,metadata,system}/{total_bytes,bytes_used,disk_total}` and
/// `devices/*/size` (512-byte sectors).
pub fn space_from_sys(sys: &Path, fsid: &str) -> io::Result<Space> {
    if fsid.len() != 36 || !fsid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err(invalid("not a filesystem id"));
    }
    let base = sys.join("fs/btrfs").join(fsid);
    let alloc = base.join("allocation");
    let kind = |k: &str, f: &str| read_u64(&alloc.join(k).join(f));
    let free_data = kind("data", "total_bytes")?.saturating_sub(kind("data", "bytes_used")?);
    let meta_free = kind("metadata", "total_bytes")?.saturating_sub(kind("metadata", "bytes_used")?);
    // Every allocation figure is needed: a missing one would make unallocated space look larger.
    let mut allocated = 0u64;
    for k in ["data", "metadata", "system"] {
        allocated = allocated.saturating_add(kind(k, "disk_total")?);
    }
    let mut devices = 0u64;
    let mut any = false;
    for e in std::fs::read_dir(base.join("devices"))? {
        let e = e?;
        devices = devices.saturating_add(read_u64(&e.path().join("size"))?.saturating_mul(512));
        any = true;
    }
    if !any {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no devices listed for the filesystem"));
    }
    Ok(Space { free_data, unallocated: devices.saturating_sub(allocated), meta_free })
}

/// Free space of the btrfs filesystem that holds `dir`.
pub fn space(dir: &File, sys: &Path) -> io::Result<Space> {
    let info = fs_info(dir)?;
    space_from_sys(sys, &uuid_text(&info.fsid))
}

/// Path of a folder as text, for messages only.
pub fn shown(p: &Path) -> String {
    String::from_utf8_lossy(p.as_os_str().as_bytes()).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("nfua-btrfs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn names_are_never_paths() {
        assert!(valid_name("snapshot") && valid_name("20261209-211400") && valid_name(&"a".repeat(4039)));
        for bad in ["", ".", "..", "a/b", "/", "a\0b"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(!valid_name(&"a".repeat(4040)));
    }

    #[test]
    fn subvol_info_readonly_uses_root_item_bit_0() {
        // What a real kernel returns for a read-only snapshot: BTRFS_ROOT_SUBVOL_RDONLY only.
        assert!(root_item_readonly(1));
        assert!(root_item_readonly(1 | (1 << 48)), "other root-item bits (e.g. DEAD) do not hide it");
        // Bit 1 is the vol-args flag and never appears as "read-only" in root-item flags.
        assert!(!root_item_readonly(ioctl::SUBVOL_RDONLY));
        assert!(!root_item_readonly(0));
    }

    #[test]
    fn uuid_text_form() {
        let u = [0x5f, 0x0c, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0xa, 0xb, 0xc, 0xd];
        assert_eq!(uuid_text(&u), "5f0c0001-0203-0405-0607-08090a0b0c0d");
    }

    #[test]
    fn space_from_a_fake_sys_tree() {
        let sys = temp("sys");
        let fsid = "5f0c0001-0203-0405-0607-08090a0b0c0d";
        let base = sys.join("fs/btrfs").join(fsid);
        let put = |rel: &str, v: u64| {
            let p = base.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, format!("{v}\n")).unwrap();
        };
        put("allocation/data/total_bytes", 100 << 30);
        put("allocation/data/bytes_used", 90 << 30);
        put("allocation/data/disk_total", 100 << 30);
        put("allocation/metadata/total_bytes", 4 << 30);
        put("allocation/metadata/bytes_used", 3 << 30);
        put("allocation/metadata/disk_total", 8 << 30);
        put("allocation/system/disk_total", 64 << 20);
        put("devices/nvme0n1p2/size", (200u64 << 30) / 512);
        let s = space_from_sys(&sys, fsid).unwrap();
        assert_eq!(s.free_data, 10 << 30);
        assert_eq!(s.meta_free, 1 << 30);
        assert_eq!(s.unallocated, (200u64 << 30) - (108u64 << 30) - (64 << 20));
        assert_eq!(s.data_available(), s.free_data + s.unallocated);
        // A missing allocation figure is an error, never counted as zero.
        let saved = std::fs::read(base.join("allocation/system/disk_total")).unwrap();
        std::fs::remove_file(base.join("allocation/system/disk_total")).unwrap();
        assert!(space_from_sys(&sys, fsid).is_err());
        std::fs::write(base.join("allocation/system/disk_total"), saved).unwrap();
        assert!(space_from_sys(&sys, fsid).is_ok());
        // Garbage is an error, never a guess.
        put("allocation/data/bytes_used", 0);
        std::fs::write(base.join("allocation/data/bytes_used"), "lots").unwrap();
        assert!(space_from_sys(&sys, fsid).is_err());
        assert!(space_from_sys(&sys, "../../etc").is_err());
        let _ = std::fs::remove_dir_all(&sys);
    }

    #[test]
    fn plain_folders_are_not_subvolumes_and_calls_refuse() {
        let d = temp("plain");
        let f = open_dir(&d).unwrap();
        // The test folder is never the root of a btrfs subvolume (inode 256 + btrfs magic together).
        assert!(!is_subvolume_root(&f).unwrap());
        assert!(subvol_info(&f).is_err());
        assert!(ino_lookup_treeid(&f).is_err());
        assert!(snapshot_ro(&f, &f, "x").is_err());
        assert!(set_readonly(&f, true).is_err());
        assert!(destroy_by_id(&f, 5).is_err());
        assert!(destroy_by_name(&f, "sub").is_err());
        std::fs::create_dir(d.join("sub")).unwrap();
        std::os::unix::fs::symlink(d.join("sub"), d.join("link")).unwrap();
        assert!(open_below(&f, "sub").is_ok());
        assert!(open_below(&f, "link").is_err(), "a link is never followed");
        assert!(open_below(&f, "..").is_err());
        assert!(open_dir(&d.join("link")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
