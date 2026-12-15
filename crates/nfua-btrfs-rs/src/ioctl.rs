//! Raw btrfs ioctl numbers and argument structures (`linux/btrfs.h`).
//!
//! Numbers are `_IOC(dir, 0x94, nr, size)`; the unit tests rebuild each one from the encoder, so a typo
//! in a constant can never reach the kernel.

use std::mem::size_of;

pub const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
pub const BTRFS_IOCTL_MAGIC: u32 = 0x94;

pub const IOC_WRITE: u32 = 1;
pub const IOC_READ: u32 = 2;

/// `_IOC(dir, type, nr, size)` as in `asm-generic/ioctl.h`.
pub const fn ioc(dir: u32, ty: u32, nr: u32, size: usize) -> libc::c_ulong {
    ((dir << 30) | ((size as u32) << 16) | (ty << 8) | nr) as libc::c_ulong
}

pub const SNAP_CREATE_V2: libc::c_ulong = 0x5000_9417;
pub const SNAP_DESTROY_V2: libc::c_ulong = 0x5000_943F;
pub const TREE_SEARCH: libc::c_ulong = 0xD000_9411;
pub const INO_LOOKUP: libc::c_ulong = 0xD000_9412;
pub const SUBVOL_GETFLAGS: libc::c_ulong = 0x8008_9419;
pub const SUBVOL_SETFLAGS: libc::c_ulong = 0x4008_941A;
pub const GET_SUBVOL_INFO: libc::c_ulong = 0x81F8_943C;
pub const FS_INFO: libc::c_ulong = 0x8400_941F;

pub const ROOT_TREE_OBJECTID: u64 = 1;
pub const ROOT_ITEM_KEY: u32 = 132;
pub const ROOT_BACKREF_KEY: u32 = 144;
pub const INO_LOOKUP_PATH_MAX: usize = 4080;
pub const SEARCH_ARGS_BUFSIZE: usize = 4096 - size_of::<SearchKey>();

/// `BTRFS_SUBVOL_RDONLY` (`include/uapi/linux/btrfs.h`): the read-only bit of the *ioctl argument*
/// flags, i.e. `btrfs_ioctl_vol_args_v2.flags` for `SNAP_CREATE_V2` and the u64 of
/// `SUBVOL_GETFLAGS` / `SUBVOL_SETFLAGS`. Bit 1.
pub const SUBVOL_RDONLY: u64 = 1 << 1;
/// `BTRFS_ROOT_SUBVOL_RDONLY` (`include/uapi/linux/btrfs_tree.h`): the read-only bit of the on-disk
/// *root item* flags, which is what `GET_SUBVOL_INFO` copies into `btrfs_ioctl_get_subvol_info_args.flags`
/// (`fs/btrfs/ioctl.c`: `subvol_info->flags = btrfs_root_flags(root_item)`). Bit 0. Never mix the two:
/// testing root-item flags against `SUBVOL_RDONLY` reads a read-only snapshot as writable.
pub const ROOT_SUBVOL_RDONLY: u64 = 1 << 0;
pub const SUBVOL_SPEC_BY_ID: u64 = 1 << 4;

/// Longest subvolume name `vol_args_v2` carries (`BTRFS_SUBVOL_NAME_MAX`).
pub const SUBVOL_NAME_MAX: usize = 4039;

/// `struct btrfs_ioctl_vol_args_v2`. The trailing union is `name[4040]` / `devid` / `subvolid`.
#[repr(C)]
pub struct VolArgsV2 {
    pub fd: i64,
    pub transid: u64,
    pub flags: u64,
    pub unused: [u64; 4],
    pub name: [u8; SUBVOL_NAME_MAX + 1],
}

impl VolArgsV2 {
    pub fn zeroed() -> Box<Self> {
        Box::new(Self { fd: 0, transid: 0, flags: 0, unused: [0; 4], name: [0; SUBVOL_NAME_MAX + 1] })
    }

    /// The `subvolid` member of the trailing union.
    pub fn set_subvolid(&mut self, id: u64) {
        self.name[..8].copy_from_slice(&id.to_ne_bytes());
    }
}

/// `struct btrfs_ioctl_timespec`: 12 bytes of data, 16 with the C padding (the uapi struct is not packed).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Timespec {
    pub sec: u64,
    pub nsec: u32,
}

/// `struct btrfs_ioctl_get_subvol_info_args`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SubvolInfo {
    pub treeid: u64,
    pub name: [u8; 256],
    pub parent_id: u64,
    pub dirid: u64,
    pub generation: u64,
    pub flags: u64,
    pub uuid: [u8; 16],
    pub parent_uuid: [u8; 16],
    pub received_uuid: [u8; 16],
    pub ctransid: u64,
    pub otransid: u64,
    pub stransid: u64,
    pub rtransid: u64,
    pub ctime: Timespec,
    pub otime: Timespec,
    pub stime: Timespec,
    pub rtime: Timespec,
    pub reserved: [u64; 8],
}

impl Default for SubvolInfo {
    fn default() -> Self {
        Self {
            treeid: 0,
            name: [0; 256],
            parent_id: 0,
            dirid: 0,
            generation: 0,
            flags: 0,
            uuid: [0; 16],
            parent_uuid: [0; 16],
            received_uuid: [0; 16],
            ctransid: 0,
            otransid: 0,
            stransid: 0,
            rtransid: 0,
            ctime: Timespec::default(),
            otime: Timespec::default(),
            stime: Timespec::default(),
            rtime: Timespec::default(),
            reserved: [0; 8],
        }
    }
}

/// `struct btrfs_ioctl_fs_info_args`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FsInfo {
    pub max_id: u64,
    pub num_devices: u64,
    pub fsid: [u8; 16],
    pub nodesize: u32,
    pub sectorsize: u32,
    pub clone_alignment: u32,
    pub csum_type: u16,
    pub csum_size: u16,
    pub flags: u64,
    pub generation: u64,
    pub metadata_uuid: [u8; 16],
    pub reserved: [u8; 944],
}

impl Default for FsInfo {
    fn default() -> Self {
        Self {
            max_id: 0,
            num_devices: 0,
            fsid: [0; 16],
            nodesize: 0,
            sectorsize: 0,
            clone_alignment: 0,
            csum_type: 0,
            csum_size: 0,
            flags: 0,
            generation: 0,
            metadata_uuid: [0; 16],
            reserved: [0; 944],
        }
    }
}

const _: () = assert!(size_of::<VolArgsV2>() == 4096);
const _: () = assert!(size_of::<Timespec>() == 16);
const _: () = assert!(size_of::<SubvolInfo>() == 504);
const _: () = assert!(size_of::<FsInfo>() == 1024);

/// `struct btrfs_ioctl_ino_lookup_args`.
#[repr(C)]
pub struct InoLookupArgs {
    pub treeid: u64,
    pub objectid: u64,
    pub name: [u8; INO_LOOKUP_PATH_MAX],
}

impl InoLookupArgs {
    pub fn for_treeid_query(objectid: u64) -> Box<Self> {
        Box::new(Self { treeid: 0, objectid, name: [0; INO_LOOKUP_PATH_MAX] })
    }
}

/// `struct btrfs_ioctl_search_key`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SearchKey {
    pub tree_id: u64,
    pub min_objectid: u64,
    pub max_objectid: u64,
    pub min_offset: u64,
    pub max_offset: u64,
    pub min_transid: u64,
    pub max_transid: u64,
    pub min_type: u32,
    pub max_type: u32,
    pub nr_items: u32,
    pub unused: u32,
    pub unused1: u64,
    pub unused2: u64,
    pub unused3: u64,
    pub unused4: u64,
}

/// `struct btrfs_ioctl_search_header`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SearchHeader {
    pub transid: u64,
    pub objectid: u64,
    pub offset: u64,
    pub type_: u32,
    pub len: u32,
}

/// `struct btrfs_ioctl_search_args`.
#[repr(C)]
pub struct SearchArgs {
    pub key: SearchKey,
    pub buf: [u8; SEARCH_ARGS_BUFSIZE],
}

impl SearchArgs {
    pub fn zeroed(key: SearchKey) -> Box<Self> {
        Box::new(Self { key, buf: [0; SEARCH_ARGS_BUFSIZE] })
    }
}

const _: () = assert!(size_of::<InoLookupArgs>() == 4096);
const _: () = assert!(size_of::<SearchKey>() == 104);
const _: () = assert!(size_of::<SearchHeader>() == 32);
const _: () = assert!(size_of::<SearchArgs>() == 4096);

/// `btrfs_root_item` byte offsets (`include/uapi/linux/btrfs_tree.h`, packed little-endian).
pub const ROOT_ITEM_OFF_GENERATION: usize = 160;
pub const ROOT_ITEM_OFF_FLAGS: usize = 208;
pub const ROOT_ITEM_OFF_LEGACY_END: usize = 239;
pub const ROOT_ITEM_OFF_GENERATION_V2: usize = 239;
pub const ROOT_ITEM_OFF_UUID: usize = 247;
pub const ROOT_ITEM_OFF_PARENT_UUID: usize = 263;
pub const ROOT_ITEM_MIN_V2_LEN: usize = 279;

/// Parsed fields accumulated from `BTRFS_IOC_TREE_SEARCH` on `BTRFS_ROOT_TREE_OBJECTID`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeSearchRootAccum {
    pub found_root_item: bool,
    pub parent_id: u64,
    pub generation: u64,
    pub flags: u64,
    pub uuid: [u8; 16],
    pub parent_uuid: [u8; 16],
    pub last_type: u32,
    pub last_offset: u64,
}

/// Parse one `BTRFS_IOC_TREE_SEARCH` response page into `acc`, returning the number of items parsed.
pub fn parse_tree_search_root_page(
    treeid: u64,
    nr_items: u32,
    buf: &[u8],
    acc: &mut TreeSearchRootAccum,
) -> usize {
    let hdr_len = size_of::<SearchHeader>();
    let mut off = 0usize;
    let mut parsed = 0usize;
    for _ in 0..nr_items {
        if off + hdr_len > buf.len() {
            break;
        }
        // SAFETY: `off + hdr_len <= buf.len()` and `read_unaligned` handles arbitrary byte offsets.
        let hdr = unsafe { (buf.as_ptr().add(off) as *const SearchHeader).read_unaligned() };
        off += hdr_len;
        let item_len = hdr.len as usize;
        if off + item_len > buf.len() {
            break;
        }
        let item = &buf[off..off + item_len];
        off += item_len;
        parsed += 1;
        acc.last_type = hdr.type_;
        acc.last_offset = hdr.offset;
        if hdr.objectid != treeid {
            continue;
        }
        if hdr.type_ == ROOT_ITEM_KEY && item.len() >= ROOT_ITEM_OFF_LEGACY_END {
            let gen = u64::from_le_bytes(item[ROOT_ITEM_OFF_GENERATION..ROOT_ITEM_OFF_GENERATION + 8].try_into().unwrap_or([0; 8]));
            let flags = u64::from_le_bytes(item[ROOT_ITEM_OFF_FLAGS..ROOT_ITEM_OFF_FLAGS + 8].try_into().unwrap_or([0; 8]));
            acc.found_root_item = true;
            acc.generation = gen;
            acc.flags = flags;
            if item.len() >= ROOT_ITEM_MIN_V2_LEN {
                let gen_v2 = u64::from_le_bytes(
                    item[ROOT_ITEM_OFF_GENERATION_V2..ROOT_ITEM_OFF_GENERATION_V2 + 8].try_into().unwrap_or([0; 8]),
                );
                if gen_v2 == gen {
                    acc.uuid.copy_from_slice(&item[ROOT_ITEM_OFF_UUID..ROOT_ITEM_OFF_UUID + 16]);
                    acc.parent_uuid.copy_from_slice(&item[ROOT_ITEM_OFF_PARENT_UUID..ROOT_ITEM_OFF_PARENT_UUID + 16]);
                }
            }
        } else if hdr.type_ == ROOT_BACKREF_KEY {
            acc.parent_id = hdr.offset;
        }
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_match_the_encoder() {
        assert_eq!(SNAP_CREATE_V2, ioc(IOC_WRITE, BTRFS_IOCTL_MAGIC, 23, size_of::<VolArgsV2>()));
        assert_eq!(SNAP_DESTROY_V2, ioc(IOC_WRITE, BTRFS_IOCTL_MAGIC, 63, size_of::<VolArgsV2>()));
        assert_eq!(TREE_SEARCH, ioc(IOC_READ | IOC_WRITE, BTRFS_IOCTL_MAGIC, 17, size_of::<SearchArgs>()));
        assert_eq!(INO_LOOKUP, ioc(IOC_READ | IOC_WRITE, BTRFS_IOCTL_MAGIC, 18, size_of::<InoLookupArgs>()));
        assert_eq!(SUBVOL_GETFLAGS, ioc(IOC_READ, BTRFS_IOCTL_MAGIC, 25, size_of::<u64>()));
        assert_eq!(SUBVOL_SETFLAGS, ioc(IOC_WRITE, BTRFS_IOCTL_MAGIC, 26, size_of::<u64>()));
        assert_eq!(GET_SUBVOL_INFO, ioc(IOC_READ, BTRFS_IOCTL_MAGIC, 60, size_of::<SubvolInfo>()));
        assert_eq!(FS_INFO, ioc(IOC_READ, BTRFS_IOCTL_MAGIC, 31, size_of::<FsInfo>()));
    }

    #[test]
    fn struct_sizes_and_union_member() {
        assert_eq!(size_of::<VolArgsV2>(), 4096);
        assert_eq!(size_of::<InoLookupArgs>(), 4096);
        assert_eq!(size_of::<SearchKey>(), 104);
        assert_eq!(size_of::<SearchHeader>(), 32);
        assert_eq!(size_of::<SearchArgs>(), 4096);
        assert_eq!(size_of::<SubvolInfo>(), 504);
        assert_eq!(size_of::<FsInfo>(), 1024);
        let mut a = VolArgsV2::zeroed();
        a.set_subvolid(0x0102_0304_0506_0708);
        assert_eq!(u64::from_ne_bytes(a.name[..8].try_into().unwrap()), 0x0102_0304_0506_0708);
        assert!(a.name[8..].iter().all(|b| *b == 0));
    }

    #[test]
    fn tree_search_parser_extracts_root_item_with_and_without_backref() {
        let mut root_item = vec![0u8; 439];
        let gen: u64 = 12345;
        root_item[ROOT_ITEM_OFF_GENERATION..ROOT_ITEM_OFF_GENERATION + 8].copy_from_slice(&gen.to_le_bytes());
        root_item[ROOT_ITEM_OFF_FLAGS..ROOT_ITEM_OFF_FLAGS + 8].copy_from_slice(&ROOT_SUBVOL_RDONLY.to_le_bytes());
        root_item[ROOT_ITEM_OFF_GENERATION_V2..ROOT_ITEM_OFF_GENERATION_V2 + 8].copy_from_slice(&gen.to_le_bytes());
        let uuid = [0xaa; 16];
        let parent_uuid = [0xbb; 16];
        root_item[ROOT_ITEM_OFF_UUID..ROOT_ITEM_OFF_UUID + 16].copy_from_slice(&uuid);
        root_item[ROOT_ITEM_OFF_PARENT_UUID..ROOT_ITEM_OFF_PARENT_UUID + 16].copy_from_slice(&parent_uuid);

        let hdr1 = SearchHeader { transid: gen, objectid: 300, offset: gen, type_: ROOT_ITEM_KEY, len: root_item.len() as u32 };
        let hdr2 = SearchHeader { transid: gen, objectid: 300, offset: 258, type_: ROOT_BACKREF_KEY, len: 18 };
        let mut buf = Vec::new();
        // SAFETY: `hdr1` is a plain POD struct of 32 bytes.
        buf.extend_from_slice(unsafe { std::slice::from_raw_parts(&hdr1 as *const SearchHeader as *const u8, size_of::<SearchHeader>()) });
        buf.extend_from_slice(&root_item);
        // SAFETY: `hdr2` is a plain POD struct of 32 bytes.
        buf.extend_from_slice(unsafe { std::slice::from_raw_parts(&hdr2 as *const SearchHeader as *const u8, size_of::<SearchHeader>()) });
        buf.extend_from_slice(&[0u8; 18]);

        let mut acc = TreeSearchRootAccum::default();
        assert_eq!(parse_tree_search_root_page(300, 2, &buf, &mut acc), 2);
        assert!(acc.found_root_item);
        assert_eq!(acc.parent_id, 258);
        assert_eq!(acc.generation, gen);
        assert_eq!(acc.flags, ROOT_SUBVOL_RDONLY);
        assert_eq!(acc.uuid, uuid);
        assert_eq!(acc.parent_uuid, parent_uuid);

        // Even when ROOT_BACKREF_KEY is absent (which causes GET_SUBVOL_INFO to return ENOENT),
        // ROOT_ITEM_KEY alone still populates treeid/uuid/parent_uuid/generation/readonly.
        let mut acc_no_backref = TreeSearchRootAccum::default();
        assert_eq!(parse_tree_search_root_page(300, 1, &buf, &mut acc_no_backref), 1);
        assert!(acc_no_backref.found_root_item);
        assert_eq!(acc_no_backref.parent_id, 0);
        assert_eq!(acc_no_backref.uuid, uuid);
        assert_eq!(acc_no_backref.flags, ROOT_SUBVOL_RDONLY);
    }

    #[test]
    fn readonly_bits_follow_the_uapi_headers() {
        // btrfs.h: #define BTRFS_SUBVOL_RDONLY (1ULL << 1)
        assert_eq!(SUBVOL_RDONLY, 2);
        // btrfs_tree.h: #define BTRFS_ROOT_SUBVOL_RDONLY (1ULL << 0)
        assert_eq!(ROOT_SUBVOL_RDONLY, 1);
        assert_eq!(SUBVOL_RDONLY & ROOT_SUBVOL_RDONLY, 0, "two different flag spaces, two different bits");
    }
}
