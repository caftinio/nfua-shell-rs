//! The btrfs operations of the snapshot engine behind one trait.
//!
//! * [`IoctlSubvols`] (production): the native ioctls of `nfua-btrfs-rs`, on folders opened without
//!   following links. `btrfs subvolume sync` (waiting for the cleaner) is the only program left.
//! * [`RunnerSubvols`]: the same operations through the `btrfs` program. Test roots are never on
//!   btrfs, so the tests drive this one through a scripted runner.

use crate::error::{HelperError, Result};
use crate::runner::{Runner, Tool};
use nfua_btrfs::Space;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What is recorded about a snapshot, to delete exactly that tree later.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubvolMeta {
    pub treeid: u64,
    pub uuid: String,
    pub parent_uuid: String,
    pub generation: u64,
    pub readonly: bool,
}

impl SubvolMeta {
    /// The recorded identity; `None` unless it names a real tree (id 256 or more) and a uuid.
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        Some(Self {
            treeid: v["treeid"].as_u64().filter(|t| *t >= 256)?,
            uuid: v["uuid"].as_str().filter(|u| !u.is_empty())?.to_string(),
            parent_uuid: v["parent_uuid"].as_str().unwrap_or("").to_string(),
            generation: v["generation"].as_u64().unwrap_or(0),
            readonly: v["ro"].as_bool().unwrap_or(true),
        })
    }
}

pub trait SubvolOps: Send + Sync {
    /// A read-only snapshot of the subvolume whose root is `src`, as `dst_parent/name`.
    fn snapshot_ro(&self, src: &Path, dst_parent: &Path, name: &str) -> Result<SubvolMeta>;
    /// A writable snapshot (the staging copy of a restore).
    fn snapshot_rw(&self, src: &Path, dst_parent: &Path, name: &str) -> Result<()>;
    /// Identity of the subvolume rooted at `path`.
    fn info(&self, path: &Path) -> Result<SubvolMeta>;
    /// Delete the subvolume rooted at `path`; with `expect`, only when it is still that tree.
    fn delete(&self, path: &Path, expect: Option<&SubvolMeta>) -> Result<()>;
    fn set_readonly(&self, path: &Path, ro: bool) -> Result<()>;
    /// Wait until deleted subvolumes have given their space back (bounded).
    fn sync(&self, store: &Path) -> Result<()>;
    /// Free space as btrfs accounts it.
    fn space(&self, store: &Path) -> Result<Space>;
}

fn failed(what: &str, p: &Path, e: impl std::fmt::Display) -> HelperError {
    HelperError::failed(format!("{what} {}: {e}", p.display()))
}

fn split(p: &Path) -> Result<(&Path, &str)> {
    let parent = p.parent().ok_or_else(|| HelperError::failed(format!("{} has no parent folder", p.display())))?;
    let name = p
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| nfua_btrfs::valid_name(n))
        .ok_or_else(|| HelperError::failed(format!("{} has no plain name", p.display())))?;
    Ok((parent, name))
}

/// Native ioctls (production).
pub struct IoctlSubvols {
    pub runner: Arc<dyn Runner>,
    /// `/sys` (below the configured root).
    pub sys: PathBuf,
}

impl IoctlSubvols {
    fn meta(dir: &fs::File) -> std::io::Result<SubvolMeta> {
        let i = nfua_btrfs::subvol_info(dir)?;
        Ok(SubvolMeta {
            treeid: i.treeid,
            uuid: i.uuid_text(),
            parent_uuid: nfua_btrfs::uuid_text(&i.parent_uuid),
            generation: i.generation,
            readonly: i.readonly,
        })
    }
}

impl IoctlSubvols {
    /// Destroy the subvolume this very call just made as `parent/name`: only when it is a subvolume
    /// root on the same btrfs, directly in the parent's subvolume (the parent is the point's own new
    /// private folder, so nothing else can sit there). Falls back to `destroy_by_name` when
    /// `GET_SUBVOL_INFO` / `destroy_by_id` cannot resolve `ROOT_BACKREF_KEY` (`ENOENT`).
    fn undo_new(parent: &fs::File, name: &str) -> std::io::Result<()> {
        let made = nfua_btrfs::open_below(parent, name)?;
        if !nfua_btrfs::is_subvolume_root(&made)? {
            return Err(std::io::Error::other("not a subvolume root"));
        }
        if nfua_btrfs::fsid(parent)? != nfua_btrfs::fsid(&made)? {
            return Err(std::io::Error::other("not on the same btrfs as its folder"));
        }
        let tree_res = nfua_btrfs::containing_subvol(&made);
        let holder_res = nfua_btrfs::containing_subvol(parent);
        if let (Ok(tree), Ok(holder)) = (&tree_res, &holder_res) {
            if tree == holder {
                return Err(std::io::Error::other("not a new subvolume of its folder"));
            }
        }
        drop(made);
        if let Ok(tree) = tree_res {
            if nfua_btrfs::destroy_by_id(parent, tree).is_ok() {
                return Ok(());
            }
        }
        nfua_btrfs::destroy_by_name(parent, name)
    }
}

impl SubvolOps for IoctlSubvols {
    fn snapshot_ro(&self, src: &Path, dst_parent: &Path, name: &str) -> Result<SubvolMeta> {
        let s = nfua_btrfs::open_dir(src).map_err(|e| failed("cannot open", src, e))?;
        let d = nfua_btrfs::open_dir(dst_parent).map_err(|e| failed("cannot open", dst_parent, e))?;
        nfua_btrfs::snapshot_ro(&s, &d, name).map_err(|e| failed("no snapshot of", src, e))?;
        let checked = nfua_btrfs::open_below(&d, name)
            .map_err(|e| failed("cannot open the new snapshot in", dst_parent, e))
            .and_then(|made| {
                let m = Self::meta(&made).map_err(|e| failed("cannot read the new snapshot in", dst_parent, e))?;
                if m.readonly { Ok(m) } else { Err(HelperError::failed("the new snapshot is not read-only")) }
            });
        match checked {
            Ok(m) => Ok(m),
            Err(e) => {
                // The tree exists but is not usable: it never stays behind as an unlisted subvolume.
                Err(match Self::undo_new(&d, name) {
                    Ok(()) => e,
                    Err(why) => HelperError::failed(format!("{}; the unusable snapshot could not be removed: {why}", e.message)),
                })
            }
        }
    }

    fn snapshot_rw(&self, src: &Path, dst_parent: &Path, name: &str) -> Result<()> {
        let s = nfua_btrfs::open_dir(src).map_err(|e| failed("cannot open", src, e))?;
        let d = nfua_btrfs::open_dir(dst_parent).map_err(|e| failed("cannot open", dst_parent, e))?;
        nfua_btrfs::snapshot_rw(&s, &d, name).map_err(|e| failed("no writable snapshot of", src, e))
    }

    fn info(&self, path: &Path) -> Result<SubvolMeta> {
        let d = nfua_btrfs::open_dir(path).map_err(|e| failed("cannot open", path, e))?;
        Self::meta(&d).map_err(|e| failed("not a subvolume:", path, e))
    }

    /// The parent folder is opened (pinned) first and the snapshot is opened below that very folder,
    /// without following a link. Both must be on the same btrfs, the snapshot's root must sit directly
    /// in the parent's subvolume, and with `expect` its tree id and uuid must be the recorded ones.
    /// Only then is that tree id destroyed, through the pinned parent.
    fn delete(&self, path: &Path, expect: Option<&SubvolMeta>) -> Result<()> {
        let (parent, name) = split(path)?;
        let p = nfua_btrfs::open_dir(parent).map_err(|e| failed("cannot open", parent, e))?;
        let d = nfua_btrfs::open_below(&p, name).map_err(|e| failed("cannot open", path, e))?;
        if !nfua_btrfs::is_subvolume_root(&d).map_err(|e| failed("refusing to delete", path, e))? {
            return Err(HelperError::failed(format!("refusing to delete {}: not a btrfs subvolume root", path.display())));
        }
        let same_fs = matches!((nfua_btrfs::fsid(&p), nfua_btrfs::fsid(&d)), (Ok(a), Ok(b)) if a == b);
        if !same_fs {
            return Err(HelperError::failed(format!("refusing to delete {}: not on the same btrfs as its folder", path.display())));
        }
        let holder = nfua_btrfs::containing_subvol(&p).map_err(|e| failed("refusing to delete", path, e))?;
        match nfua_btrfs::subvol_info(&d) {
            Ok(i) => {
                if i.treeid == holder || (i.parent_id != 0 && i.parent_id != holder) {
                    return Err(HelperError::failed(format!(
                        "refusing to delete {}: it is not directly in its folder's subvolume",
                        path.display()
                    )));
                }
                if let Some(x) = expect {
                    if x.treeid != i.treeid || x.uuid != i.uuid_text() {
                        return Err(HelperError::failed(format!(
                            "refusing to delete {}: it is not the snapshot that was recorded (tree {} / {})",
                            path.display(),
                            i.treeid,
                            i.uuid_text()
                        )));
                    }
                }
                drop(d);
                match nfua_btrfs::destroy_by_id(&p, i.treeid) {
                    Ok(()) => Ok(()),
                    Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                        let d2 = nfua_btrfs::open_below(&p, name).map_err(|e2| failed("could not re-open", path, e2))?;
                        let i2 = nfua_btrfs::subvol_info(&d2).map_err(|e2| failed("refusing to delete", path, e2))?;
                        if i2.treeid != i.treeid || i2.uuid != i.uuid {
                            return Err(HelperError::failed(format!(
                                "refusing to delete {}: the subvolume changed before deletion",
                                path.display()
                            )));
                        }
                        drop(d2);
                        nfua_btrfs::destroy_by_name(&p, name).map_err(|e2| failed("could not delete", path, e2))
                    }
                    Err(e) => Err(failed("could not delete", path, e)),
                }
            }
            Err(e) if expect.is_none() && e.raw_os_error() == Some(libc::ENOENT) => {
                // Unrecorded orphan subvolume whose ROOT_BACKREF_KEY is missing (`ENOENT`): verify via
                // INO_LOOKUP that it is a distinct subvolume directly under `p`, then destroy by name.
                let tree = nfua_btrfs::containing_subvol(&d).map_err(|e2| failed("refusing to delete", path, e2))?;
                if tree == holder {
                    return Err(HelperError::failed(format!(
                        "refusing to delete {}: it is the folder's own subvolume",
                        path.display()
                    )));
                }
                drop(d);
                nfua_btrfs::destroy_by_name(&p, name).map_err(|e2| failed("could not delete", path, e2))
            }
            Err(e) => Err(failed("refusing to delete", path, e)),
        }
    }

    fn set_readonly(&self, path: &Path, ro: bool) -> Result<()> {
        let d = nfua_btrfs::open_dir(path).map_err(|e| failed("cannot open", path, e))?;
        nfua_btrfs::set_readonly(&d, ro).map_err(|e| failed("cannot change the read-only flag of", path, e))
    }

    fn sync(&self, store: &Path) -> Result<()> {
        let out = self.runner.run(Tool::Btrfs, &["subvolume", "sync", &store.to_string_lossy()]).map_err(HelperError::failed)?;
        if out.ok { Ok(()) } else { Err(HelperError::failed(format!("btrfs subvolume sync: {}", out.why()))) }
    }

    fn space(&self, store: &Path) -> Result<Space> {
        let d = nfua_btrfs::open_dir(store).map_err(|e| failed("cannot open", store, e))?;
        nfua_btrfs::space(&d, &self.sys).map_err(|e| failed("the btrfs free space could not be read for", store, e))
    }
}

/// The `btrfs` program (older code path, and the tests' scripted runner).
pub struct RunnerSubvols {
    pub runner: Arc<dyn Runner>,
    /// Free space source: `(total, free)`; metadata is taken as plentiful.
    pub disk: super::Disk,
    /// Check inode 256 before a delete (on a real system).
    pub strict: bool,
}

impl RunnerSubvols {
    fn btrfs(&self, args: &[&str]) -> Result<()> {
        let out = self.runner.run(Tool::Btrfs, args).map_err(HelperError::failed)?;
        if out.ok { Ok(()) } else { Err(HelperError::failed(format!("btrfs: {}", out.why()))) }
    }
}

impl SubvolOps for RunnerSubvols {
    fn snapshot_ro(&self, src: &Path, dst_parent: &Path, name: &str) -> Result<SubvolMeta> {
        let dst = dst_parent.join(name);
        self.btrfs(&["subvolume", "snapshot", "-r", &src.to_string_lossy(), &dst.to_string_lossy()])?;
        let mut m = self.info(&dst).unwrap_or_default();
        m.readonly = true;
        Ok(m)
    }

    fn snapshot_rw(&self, src: &Path, dst_parent: &Path, name: &str) -> Result<()> {
        let dst = dst_parent.join(name);
        self.btrfs(&["subvolume", "snapshot", &src.to_string_lossy(), &dst.to_string_lossy()])
    }

    /// Without the ioctl, the inode number and the device stand in for the tree id.
    fn info(&self, path: &Path) -> Result<SubvolMeta> {
        let m = fs::symlink_metadata(path).map_err(|e| failed("cannot read", path, e))?;
        if !m.is_dir() {
            return Err(HelperError::failed(format!("{} is not a folder", path.display())));
        }
        Ok(SubvolMeta {
            treeid: m.ino(),
            uuid: format!("dev-{:x}-ino-{:x}", m.dev(), m.ino()),
            parent_uuid: String::new(),
            generation: 0,
            readonly: false,
        })
    }

    fn delete(&self, path: &Path, expect: Option<&SubvolMeta>) -> Result<()> {
        let meta = fs::symlink_metadata(path).map_err(|e| failed("cannot read", path, e))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(HelperError::failed(format!("refusing btrfs subvolume delete on non-directory {}", path.display())));
        }
        if self.strict && meta.ino() != nfua_btrfs::SUBVOLUME_INODE {
            return Err(HelperError::failed(format!(
                "refusing btrfs subvolume delete on {} (inode {} != {})",
                path.display(),
                meta.ino(),
                nfua_btrfs::SUBVOLUME_INODE
            )));
        }
        if let Some(x) = expect.filter(|x| !x.uuid.is_empty() && x.uuid.starts_with("dev-")) {
            let now = self.info(path)?;
            if now.uuid != x.uuid {
                return Err(HelperError::failed(format!(
                    "refusing to delete {}: it is not the snapshot that was recorded",
                    path.display()
                )));
            }
        }
        self.btrfs(&["subvolume", "delete", &path.to_string_lossy()])
    }

    fn set_readonly(&self, path: &Path, ro: bool) -> Result<()> {
        self.btrfs(&["property", "set", "-ts", &path.to_string_lossy(), "ro", if ro { "true" } else { "false" }])
    }

    fn sync(&self, store: &Path) -> Result<()> {
        self.btrfs(&["subvolume", "sync", &store.to_string_lossy()])
    }

    fn space(&self, _store: &Path) -> Result<Space> {
        let (_, free) = (self.disk)().map_err(|e| HelperError::failed(format!("the free space could not be read: {e}")))?;
        Ok(Space { free_data: free, unallocated: 0, meta_free: u64::MAX / 4 })
    }
}
