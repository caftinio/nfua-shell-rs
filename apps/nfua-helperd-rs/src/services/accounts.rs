//! `io.github.nfuaos.Accounts1`: what the system's own account service cannot do: local groups,
//! descriptions, "must change the password", and keeping the files of an account.
//!
//! The contract has no method that deletes, renames or disables an account (that is the account
//! service's work). Everything here that comes close is blocked for the caller's own account, the
//! automatic sign-in account and the last administrator.

use super::{args, brief, method, not_supported, Access, Info, Method, Prepared, Reply, Service};
use crate::dirfd::{self, Dir};
use crate::error::{HelperError, Result};
use crate::polkit::Caller;
use crate::runner::{Io, Runner, Tool};
use crate::{read_optional, store, Config};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zbus::message::Body;

const GROUPS: &str = "io.github.nfuaos.accounts.groups";
const ADMIN_GROUPS_ACTION: &str = "io.github.nfuaos.accounts.admin-groups";
const USER_FLAGS: &str = "io.github.nfuaos.accounts.user-flags";
const EXPIRE_PASSWORD: &str = "io.github.nfuaos.accounts.expire-password";
const KEEP_FILES: &str = "io.github.nfuaos.accounts.keep-files";

type Sig = &'static [(&'static str, &'static str)];
const TEXT: Sig = &[("", "s")];
const TWO: Sig = &[("", "s"), ("", "s")];

const METHODS: &[Method] = &[
    method("GetDescriptions", &[], TEXT),
    method("CreateGroup", TWO, &[]),
    method("DeleteGroup", TEXT, &[]),
    method("RenameGroup", TWO, &[]),
    method("SetMembers", &[("", "s"), ("", "as"), ("", "as")], &[]),
    method("SetDescription", &[("", "s"), ("", "s"), ("", "s")], &[]),
    method("ExpirePassword", &[("", "s"), ("", "b")], &[]),
    method("KeepFiles", TWO, TEXT),
];

pub static INFO: Info = Info {
    key: "accounts",
    iface: "io.github.nfuaos.Accounts1",
    path: "/io/github/nfuaos/Accounts1",
    state_dir: "nfua-accounts",
    methods: METHODS,
    signals: &[("Changed", &[("", "s")])],
    properties: &[("Version", "1")],
};

/// Members of these are administrators.
const ADMIN_GROUPS: &[&str] = &["sudo", "admin"];
/// Membership in these is as good as root: never the polkit tier that remembers the password.
const PRIVILEGED: &[&str] = &[
    "sudo",
    "admin",
    "adm",
    "shadow",
    "disk",
    "root",
    "docker",
    "lxd",
    "libvirt",
    "kvm",
    "input",
    "kmem",
    "systemd-journal",
    "staff",
    "wheel",
    "incus-admin",
    "nopasswdlogin",
    "tty",
    "video",
    "lpadmin",
];
/// People's accounts (system accounts are below, `nobody` is above).
const PEOPLE: std::ops::RangeInclusive<u32> = 1000..=60000;
const SPARE_BYTES: u64 = 64 * 1024 * 1024;

fn invalid<T>(m: impl Into<String>) -> Result<T> {
    Err(HelperError::invalid(m))
}

fn check_name(name: &str, what: &str) -> Result<()> {
    let b = name.as_bytes();
    let ok = (1..=32).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(c));
    if ok { Ok(()) } else { invalid(format!("not a valid {what}: {:?}", brief(name))) }
}

fn check_description(text: &str) -> Result<()> {
    if text.chars().count() > 200 || text.chars().any(char::is_control) {
        return invalid("a description is one line of at most 200 characters");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The account database
// ---------------------------------------------------------------------------------------------

pub struct User {
    pub uid: u32,
    pub gid: u32,
    pub gecos: String,
    pub home: String,
    pub shell: String,
}

struct Group {
    gid: u32,
    members: Vec<String>,
}

struct Db {
    users: BTreeMap<String, User>,
    groups: BTreeMap<String, Group>,
    /// Accounts that cannot sign in with a password: they do not count as administrators.
    locked: BTreeSet<String>,
}

/// Rows of a colon-separated database file. A missing file is an error: without it no check holds.
fn rows(cfg: &Config, path: &str) -> Result<Vec<Vec<String>>> {
    let bytes = fs::read(cfg.path(path))
        .map_err(|e| HelperError::failed(format!("{path} could not be read, so nothing was changed: {e}")))?;
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.split(':').map(str::to_string).collect())
        .collect())
}

/// The accounts of `/etc/passwd`.
pub fn users(cfg: &Config) -> Result<BTreeMap<String, User>> {
    let mut out = BTreeMap::new();
    for r in rows(cfg, "/etc/passwd")? {
        if let [name, _, uid, gid, gecos, home, shell, ..] = r.as_slice() {
            if let (Ok(uid), Ok(gid)) = (uid.parse(), gid.parse()) {
                let (gecos, home, shell) = (gecos.clone(), home.clone(), shell.clone());
                out.insert(name.clone(), User { uid, gid, gecos, home, shell });
            }
        }
    }
    Ok(out)
}

impl Db {
    fn read(cfg: &Config) -> Result<Self> {
        let mut groups = BTreeMap::new();
        for r in rows(cfg, "/etc/group")? {
            if let [name, _, gid, members, ..] = r.as_slice() {
                if let Ok(gid) = gid.parse() {
                    let members = members.split(',').filter(|m| !m.is_empty()).map(str::to_string).collect();
                    groups.insert(name.clone(), Group { gid, members });
                }
            }
        }
        let locked = rows(cfg, "/etc/shadow")?
            .into_iter()
            .filter(|r| r.get(1).is_some_and(|p| p.starts_with(['!', '*'])))
            .map(|mut r| r.swap_remove(0))
            .collect();
        Ok(Self { users: users(cfg)?, groups, locked })
    }

    fn group(&self, name: &str) -> Result<&Group> {
        self.groups.get(name).ok_or_else(|| HelperError::invalid(format!("no group called {name}")))
    }

    fn person(&self, name: &str) -> Result<&User> {
        self.users
            .get(name)
            .filter(|u| PEOPLE.contains(&u.uid))
            .ok_or_else(|| HelperError::invalid(format!("no account called {name}")))
    }

    fn primary_of(&self, gid: u32) -> Vec<&str> {
        self.users.iter().filter(|(_, u)| u.gid == gid).map(|(n, _)| n.as_str()).collect()
    }

    /// Administrators who can sign in.
    fn admins(&self) -> BTreeSet<&str> {
        let mut out = BTreeSet::new();
        for g in ADMIN_GROUPS.iter().filter_map(|g| self.groups.get(*g)) {
            out.extend(g.members.iter().map(String::as_str));
            out.extend(self.primary_of(g.gid));
        }
        out.retain(|n| self.users.contains_key(*n) && !self.locked.contains(*n));
        out
    }
}

/// Disable core dumps and ptrace inspection for sensitive account helper processes.
pub fn harden_process_memory() {
    // SAFETY: `PR_SET_DUMPABLE` and `setrlimit(RLIMIT_CORE, 0)` only affect the current process.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        let lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        libc::setrlimit(libc::RLIMIT_CORE, &lim);
    }
}

/// The account the login screen signs in by itself: LightDM files first, then authoritative
/// `/etc/nfua-dm/nfua-dm.conf` and `/etc/nfua-dm/nfua-dm.conf.d/*.conf` (last wins).
fn autologin_user(cfg: &Config) -> String {
    let mut files: Vec<PathBuf> = crate::safety::list(&cfg.path("/etc/lightdm/lightdm.conf.d"));
    files.retain(|f| f.extension().is_some_and(|e| e == "conf"));
    files.push(cfg.path("/etc/lightdm/lightdm.conf"));
    files.push(cfg.path("/etc/nfua-dm/nfua-dm.conf"));
    let mut nfua_dropins: Vec<PathBuf> = crate::safety::list(&cfg.path("/etc/nfua-dm/nfua-dm.conf.d"));
    nfua_dropins.retain(|f| f.extension().is_some_and(|e| e == "conf"));
    files.extend(nfua_dropins);

    let mut user = String::new();
    for text in files.iter().filter_map(|f| fs::read(f).ok()) {
        let mut seat = false;
        for l in String::from_utf8_lossy(&text).lines().map(str::trim) {
            if l.starts_with('[') {
                seat = matches!(l, "[Seat:*]" | "[SeatDefaults]" | "[Seat:seat0]");
            } else if let Some((k, v)) = l.split_once('=') {
                if seat && k.trim() == "autologin-user" {
                    user = v.trim().to_string();
                }
            }
        }
    }
    user
}

// ---------------------------------------------------------------------------------------------

pub struct Accounts {
    cfg: Config,
    runner: Arc<dyn Runner>,
}

impl Accounts {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        Self { cfg, runner }
    }

    fn tool(&self, tool: Tool, args: &[&str]) -> Result<()> {
        let out = self.runner.run(tool, args).map_err(HelperError::failed)?;
        if out.ok {
            return Ok(());
        }
        let name = tool.path().rsplit('/').next().unwrap_or("");
        Err(HelperError::failed(format!("{name} failed: {}", out.why())))
    }

    fn descriptions_file(&self) -> PathBuf {
        self.cfg.state_dir(INFO.state_dir).join("descriptions.json")
    }

    /// `{"users": {...}, "groups": {...}}`; a broken file counts as empty.
    fn descriptions(&self) -> Map<String, Value> {
        let read: Value = read_optional(&self.descriptions_file())
            .ok()
            .flatten()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        ["users", "groups"]
            .into_iter()
            .map(|k| (k.to_string(), json!(read[k].as_object().cloned().unwrap_or_default())))
            .collect()
    }

    fn store_description(&self, kind: &str, name: &str, text: &str) -> Result<()> {
        let mut all = self.descriptions();
        let Some(table) = all.get_mut(kind).and_then(Value::as_object_mut) else {
            return invalid("kind must be user or group");
        };
        let was = if text.is_empty() {
            table.remove(name)
        } else {
            table.insert(name.into(), text.into())
        };
        if was.as_ref().and_then(Value::as_str).unwrap_or("") == text {
            return Ok(());
        }
        let file = self.descriptions_file();
        let data = serde_json::to_vec_pretty(&all).unwrap_or_default();
        store::ensure_dir(&self.cfg.state_dir(INFO.state_dir), 0o755)
            .and_then(|()| store::write_atomic(&file, &data, 0o644))
            .map_err(|e| HelperError::failed(format!("the description was not stored: {e}")))
    }

    fn set_description(&self, kind: &str, name: &str, text: &str) -> Result<()> {
        let db = Db::read(&self.cfg)?;
        let (table, known) = match kind {
            "user" => ("users", db.users.contains_key(name)),
            _ => ("groups", db.groups.contains_key(name)),
        };
        if !known {
            return invalid(format!("no {kind} called {name}"));
        }
        self.store_description(table, name, text)
    }

    fn create_group(&self, name: &str, text: &str) -> Result<()> {
        let db = Db::read(&self.cfg)?;
        if db.groups.contains_key(name) || db.users.contains_key(name) {
            return invalid(format!("the name {name} is already used"));
        }
        self.tool(Tool::GroupAdd, &["--", name])?;
        self.store_description("groups", name, text)
    }

    /// Built-in groups only take and lose members.
    fn own_group<'d>(&self, db: &'d Db, name: &str) -> Result<&'d Group> {
        let g = db.group(name)?;
        if g.gid < *PEOPLE.start() || ADMIN_GROUPS.contains(&name) {
            return invalid("Cannot perform this operation on built-in groups.");
        }
        Ok(g)
    }

    fn delete_group(&self, name: &str) -> Result<()> {
        let db = Db::read(&self.cfg)?;
        let primary = db.primary_of(self.own_group(&db, name)?.gid);
        if !primary.is_empty() {
            return invalid(format!("{name} is the primary group of {}", primary.join(", ")));
        }
        self.tool(Tool::GroupDel, &["--", name])?;
        self.store_description("groups", name, "")
    }

    fn rename_group(&self, old: &str, new: &str) -> Result<()> {
        let db = Db::read(&self.cfg)?;
        let gid = self.own_group(&db, old)?.gid;
        if db.users.get(old).is_some_and(|u| u.gid == gid) {
            return invalid(format!("{old} is {old}'s personal group"));
        }
        if db.groups.contains_key(new) || db.users.contains_key(new) {
            return invalid(format!("the name {new} is already used"));
        }
        self.tool(Tool::GroupMod, &["-n", new, "--", old])?;
        let text = self.descriptions()["groups"][old].as_str().unwrap_or("").to_string();
        self.store_description("groups", new, &text)?;
        self.store_description("groups", old, "")
    }

    fn set_members(&self, group: &str, add: &[String], remove: &[String]) -> Result<()> {
        let db = Db::read(&self.cfg)?;
        let g = db.group(group)?;
        if let Some(n) = add.iter().chain(remove).find(|n| !db.users.contains_key(*n)) {
            return invalid(format!("no user called {n}"));
        }
        if ADMIN_GROUPS.contains(&group) && !remove.is_empty() {
            let admins = db.admins();
            if !admins.iter().any(|a| !remove.iter().any(|r| r == a)) {
                return invalid(format!("{} is the last administrator of this PC", remove.join(", ")));
            }
        }
        let mut todo = Vec::new();
        for n in remove {
            if g.members.contains(n) {
                todo.push(("-d", "-a", n));
            } else if db.users[n].gid == g.gid {
                return invalid(format!("{group} is {n}'s primary group"));
            }
        }
        todo.extend(add.iter().filter(|n| !g.members.contains(n)).map(|n| ("-a", "-d", n)));
        for (i, (flag, _, n)) in todo.iter().enumerate() {
            if let Err(mut e) = self.tool(Tool::Gpasswd, &[flag, n, group]) {
                // All or nothing: take back what was done.
                for (_, back, n) in todo[..i].iter().rev() {
                    if self.tool(Tool::Gpasswd, &[back, n, group]).is_err() {
                        e.message.push_str(&format!(" The change for {n} could not be taken back."));
                    }
                }
                return Err(e);
            }
        }
        Ok(())
    }

    fn expire_password(&self, user: &str, on: bool, caller: &Caller) -> Result<()> {
        let db = Db::read(&self.cfg)?;
        let u = db.person(user)?;
        if !on {
            let (today, _) = store::local_time(store::unix_now());
            return self.tool(Tool::Chage, &["-d", &today, "--", user]);
        }
        if u.uid == caller.uid {
            return invalid(
                "Not for your own account: an expired password stops automatic sign-in and a change at the \
                 sign-in screen would change the keyring's password too.",
            );
        }
        let auto_name = autologin_user(&self.cfg);
        if user == auto_name || db.users.get(&auto_name).is_some_and(|a| a.uid == u.uid) {
            return invalid(format!("Not for {user}: it signs in automatically, and an expired password stops that."));
        }
        let admins = db.admins();
        if admins.contains(user) && admins.len() <= 1 {
            return invalid(format!("{user} is the only administrator of this PC"));
        }
        self.tool(Tool::Chage, &["-d", "0", "--", user])
    }

    /// Copy the home folder of `user` to the caller's Desktop as "<Name>'s files". Root never follows
    /// a path that the caller or `user` controls: the folders are opened without following links and
    /// checked, everything below works relative to them.
    fn keep_files(&self, user: &str, owner: &str, caller: &Caller) -> Result<String> {
        let db = Db::read(&self.cfg)?;
        let u = db.person(user)?;
        let Some(o) = db.users.get(owner).filter(|o| o.uid == caller.uid) else {
            return invalid("the files can only be kept on the desktop of the account asking");
        };
        if user == owner {
            return invalid("not a valid owner");
        }
        if has_running_processes(&self.cfg, u.uid) {
            return invalid(format!("{user} has running processes or an active session: sign them out first"));
        }
        let home = |name: &str, x: &User| -> Result<Dir> {
            let path = self.cfg.path(&x.home);
            let real = fs::canonicalize(&path).unwrap_or_default();
            let top = |p: &str| fs::canonicalize(self.cfg.path(p)).is_ok_and(|t| t == real);
            if !x.home.starts_with('/') || top("/") || top("/home") {
                return invalid(format!("{name}'s home folder {} can't be used", x.home));
            }
            let d = Dir::open(&path)
                .map_err(|e| HelperError::invalid(format!("{name}'s home folder is not a plain folder ({e})")))?;
            if d.stat().map_err(io_failed)?.st_uid != x.uid {
                return invalid(format!("{name}'s home folder is not owned by {name}"));
            }
            Ok(d)
        };
        let (from, to) = (home(user, u)?, home(owner, o)?);
        let desk = OsStr::new("Desktop");
        if !to.exists(desk).map_err(io_failed)? {
            to.mkdir(desk, 0o755).and_then(|()| to.chown(desk, o.uid, o.gid)).map_err(io_failed)?;
        }
        let desktop = to
            .sub(desk)
            .map_err(|e| HelperError::invalid(format!("{owner}'s Desktop is not a plain folder ({e})")))?;
        let (ds, hs) = (desktop.stat().map_err(io_failed)?, to.stat().map_err(io_failed)?);
        if ds.st_uid != o.uid || ds.st_dev != hs.st_dev {
            return invalid(format!("{owner}'s Desktop is not {owner}'s own folder on the home disk"));
        }
        let shown = u.gecos.split(',').next().unwrap_or("").replace('/', "_");
        let shown = if shown.trim().is_empty() { user } else { shown.trim() };
        let mut name = format!("{shown}'s files");
        let mut n = 2;
        while desktop.exists(OsStr::new(&name)).map_err(io_failed)? {
            name = format!("{shown}'s files ({n})");
            n += 1;
        }
        let size = tree_size(&from).map_err(io_failed)?;
        if free_bytes(&desktop).map_err(io_failed)? < size.1 + SPARE_BYTES {
            return Err(HelperError::failed(format!(
                "not enough free space on the Desktop's disk for {} MB",
                size.1 / (1024 * 1024) + 1
            )));
        }
        let stage = format!(".nfua-keep-stage-{}-{}", std::process::id(), store::unix_now());
        let stage = OsStr::new(&stage);
        desktop.mkdir(stage, 0o700).map_err(io_failed)?;
        let copied = self.copy_home(&desktop, stage, &from, size, o, &name);
        if copied.is_err() {
            // Only our own half copy: the name could have been given to something else meanwhile.
            // SAFETY: `geteuid` has no preconditions.
            if desktop.stat_at(stage).is_ok_and(|s| s.st_uid == unsafe { libc::geteuid() } && dirfd::is_dir(&s)) {
                let _ = desktop.remove_tree(stage);
            }
        }
        copied?;
        let place = fs::read_link(desktop.proc_path()).map_err(io_failed)?;
        Ok(place.join(&name).to_string_lossy().into_owned())
    }

    fn copy_home(
        &self,
        desktop: &Dir,
        stage: &OsStr,
        from: &Dir,
        size: (u64, u64),
        owner: &User,
        name: &str,
    ) -> Result<()> {
        // A folder of root's own, closed to everybody else until the very end.
        let private = |d: &Dir| -> Result<libc::ino_t> {
            let st = d.stat().map_err(io_failed)?;
            // SAFETY: `geteuid` has no preconditions.
            if st.st_uid != unsafe { libc::geteuid() } || st.st_mode & 0o777 != 0o700 {
                return Err(HelperError::failed("the staging folder on the Desktop was replaced"));
            }
            Ok(st.st_ino)
        };
        let sd = desktop.sub(stage).map_err(io_failed)?;
        private(&sd)?;
        let copy = OsStr::new("copy");
        sd.mkdir(copy, 0o700).map_err(io_failed)?;
        let td = sd.sub(copy).map_err(io_failed)?;
        let inode = private(&td)?;
        let path = |d: &Dir| format!("{}/.", d.proc_path().display());
        let out = self
            .runner
            .run_io(
                Tool::Cp,
                &["-a", "-x", "--no-preserve=ownership", "--", &path(from), &path(&td)],
                Io { fds: &[from.fd(), td.fd()], ..Io::default() },
            )
            .map_err(HelperError::failed)?;
        if !out.ok {
            return Err(HelperError::failed(format!("cp failed: {}", out.why())));
        }
        use std::os::unix::fs::PermissionsExt;
        // cp gave the copy the mode of the source: closed again.
        td.file().set_permissions(fs::Permissions::from_mode(0o700)).map_err(io_failed)?;
        let mut err = None;
        td.walk(&mut |d, n, _, st| {
            // Skip and remove special files (device nodes, FIFOs, sockets) before changing ownership.
            if !matches!(dirfd::kind(st), libc::S_IFREG | libc::S_IFDIR | libc::S_IFLNK) {
                return d.unlink(n);
            }
            // No set-id program may change hands; a changed owner would drop the bits on its own for
            // files, but not for folders.
            if dirfd::kind(st) != libc::S_IFLNK && st.st_mode & 0o6000 != 0 {
                d.chmod(n, st.st_mode & 0o1777)?;
            }
            d.chown(n, owner.uid, owner.gid)
        })
        .unwrap_or_else(|e| err = Some(e));
        if let Some(e) = err {
            return Err(io_failed(e));
        }
        let got = tree_size(&td).map_err(io_failed)?;
        if got != size {
            return Err(HelperError::failed(format!(
                "the copy differs from the home folder ({} files / {} bytes, copied {} / {})",
                size.0, size.1, got.0, got.1
            )));
        }
        // Last: the owner gets in only after root's own walk is over.
        std::os::unix::fs::fchown(td.file(), Some(owner.uid), Some(owner.gid)).map_err(io_failed)?;
        sd.rename_new(copy, desktop, OsStr::new(name)).map_err(io_failed)?;
        if desktop.stat_at(OsStr::new(name)).map_err(io_failed)?.st_ino != inode {
            return Err(HelperError::failed("the Desktop changed during the copy"));
        }
        let _ = desktop.rmdir(stage);
        Ok(())
    }
}

fn io_failed(e: std::io::Error) -> HelperError {
    HelperError::failed(e.to_string())
}

/// (entries, bytes of regular files) below a folder; special files (FIFOs, sockets, devices) are excluded.
fn tree_size(d: &Dir) -> std::io::Result<(u64, u64)> {
    let mut t = (0, 0);
    d.walk(&mut |_, _, _: &Path, st| {
        let kind = dirfd::kind(st);
        if !matches!(kind, libc::S_IFREG | libc::S_IFDIR | libc::S_IFLNK) {
            return Ok(());
        }
        t.0 += 1;
        if kind == libc::S_IFREG {
            t.1 += st.st_size as u64;
        }
        Ok(())
    })?;
    Ok(t)
}

fn has_running_processes(cfg: &Config, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(rd) = fs::read_dir(cfg.path("/proc")) else {
        return false;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(ns) = name.to_str() else { continue };
        if ns.is_empty() || !ns.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let p = e.path();
        let status = p.join("status");
        if fs::symlink_metadata(&status).is_ok_and(|m| m.is_file()) {
            if let Ok(text) = fs::read_to_string(&status) {
                if text.lines().any(|l| {
                    l.strip_prefix("Uid:")
                        .is_some_and(|rest| rest.split_whitespace().any(|u| u.parse::<u32>() == Ok(uid)))
                }) {
                    return true;
                }
                continue;
            }
        }
        if fs::symlink_metadata(&p).is_ok_and(|m| m.uid() == uid) {
            return true;
        }
    }
    false
}

/// Free bytes for everybody on the disk of an open folder.
fn free_bytes(d: &Dir) -> std::io::Result<u64> {
    // SAFETY: an all-zero value is valid for this plain C struct.
    let mut v: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid descriptor (and C string) for the call; the out-parameter lives for the call.
    if unsafe { libc::fstatvfs(d.fd(), &mut v) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(v.f_bavail * v.f_frsize)
}

impl Accounts {
    /// The polkit action of a change to these groups.
    ///
    /// Privileged root-equivalent groups, any system group (`gid < 1000`), and any user private
    /// group (primary GID of any account in `/etc/passwd`) always require fresh admin
    /// authentication (`admin-groups`), never remembered `auth_admin_keep`.
    fn group_action(&self, names: &[&str]) -> Access {
        if names.iter().any(|n| PRIVILEGED.contains(n)) {
            return Access::Change(ADMIN_GROUPS_ACTION);
        }
        let Ok(passwd_rows) = rows(&self.cfg, "/etc/passwd") else {
            return Access::Change(ADMIN_GROUPS_ACTION);
        };
        let primary_gids: BTreeSet<u32> = passwd_rows
            .iter()
            .filter_map(|row| row.get(3).and_then(|s| s.parse::<u32>().ok()))
            .collect();
        if passwd_rows
            .iter()
            .any(|row| row.first().is_some_and(|u| names.contains(&u.as_str())))
        {
            return Access::Change(ADMIN_GROUPS_ACTION);
        }
        let elevated_group = match rows(&self.cfg, "/etc/group") {
            Ok(list) => list.into_iter().any(|row| {
                row.first().is_some_and(|g| names.contains(&g.as_str()))
                    && row
                        .get(2)
                        .and_then(|s| s.parse::<u32>().ok())
                        .is_none_or(|gid| gid < 1000 || primary_gids.contains(&gid))
            }),
            Err(_) => true,
        };
        Access::Change(if elevated_group { ADMIN_GROUPS_ACTION } else { GROUPS })
    }
}

fn done(_: ()) -> Reply {
    Reply::Empty
}

impl Service for Accounts {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        Ok(match method {
            "GetDescriptions" => Prepared::new(Access::Open, json!({}), move |_| {
                Ok(Reply::Text(Value::Object(self.descriptions()).to_string()))
            }),
            "CreateGroup" => {
                let (name, text): (String, String) = args(body)?;
                check_name(&name, "group name")?;
                check_description(&text)?;
                let action = self.group_action(&[&name]);
                Prepared::new(action, json!({"group": name}), move |_| {
                    self.create_group(&name, &text).map(done)
                })
            }
            "DeleteGroup" => {
                let (name,): (String,) = args(body)?;
                check_name(&name, "group name")?;
                let action = self.group_action(&[&name]);
                Prepared::new(action, json!({"group": name}), move |_| {
                    self.delete_group(&name).map(done)
                })
            }
            "RenameGroup" => {
                let (old, new): (String, String) = args(body)?;
                check_name(&old, "group name")?;
                check_name(&new, "new group name")?;
                let action = self.group_action(&[&old, &new]);
                let log = json!({"old": old, "new": new});
                Prepared::new(action, log, move |_| self.rename_group(&old, &new).map(done))
            }
            "SetMembers" => {
                let (group, add, remove): (String, Vec<String>, Vec<String>) = args(body)?;
                check_name(&group, "group name")?;
                if add.len() + remove.len() > 64 {
                    return invalid("too many members at once");
                }
                for n in add.iter().chain(&remove) {
                    check_name(n, "user name")?;
                }
                if let Some(n) = add.iter().find(|n| remove.contains(n)) {
                    return invalid(format!("{n} is both added and removed"));
                }
                let action = self.group_action(&[&group]);
                let log = json!({"group": group, "add": add, "remove": remove});
                Prepared::new(action, log, move |_| {
                    self.set_members(&group, &add, &remove).map(done)
                })
            }
            "SetDescription" => {
                let (kind, name, text): (String, String, String) = args(body)?;
                let action = match kind.as_str() {
                    "group" => GROUPS,
                    "user" => USER_FLAGS,
                    _ => return invalid("kind must be user or group"),
                };
                check_name(&name, "name")?;
                check_description(&text)?;
                let log = json!({"kind": kind, "name": name});
                Prepared::new(Access::Change(action), log, move |_| {
                    self.set_description(&kind, &name, &text).map(done)
                })
            }
            "ExpirePassword" => {
                let (user, on): (String, bool) = args(body)?;
                check_name(&user, "user name")?;
                Prepared::new(Access::Change(EXPIRE_PASSWORD), json!({"user": user, "on": on}), move |c| {
                    self.expire_password(&user, on, c).map(done)
                })
            }
            "KeepFiles" => {
                let (user, owner): (String, String) = args(body)?;
                check_name(&user, "user name")?;
                check_name(&owner, "owner name")?;
                Prepared::new(Access::Change(KEEP_FILES), json!({"user": user, "owner": owner}), move |c| {
                    self.keep_files(&user, &owner, c).map(Reply::Text)
                })
            }
            _ => return Err(not_supported(method)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::polkit::Verdict;
    use crate::testing::{fail, ok, snapshot, temp_root, Bench, ClosedGate, MockRunner, OpenGate, TempRoot};
    use std::os::unix::fs::PermissionsExt;

    const NONE: &[&str] = &[];

    /// alice (the caller) and bob are administrators, carol is not, dave is a locked administrator.
    fn root(tag: &str) -> TempRoot {
        let r = temp_root(tag);
        r.write(
            "/etc/passwd",
            "root:x:0:0:root:/root:/bin/sh\nalice:x:1000:1000:Alice,,,:/home/alice:/bin/sh\n\
             bob:x:1001:1001:Bob B:/home/bob:/bin/sh\ncarol:x:1002:1002::/home/carol:/bin/sh\n\
             dave:x:1003:1003::/home/dave:/bin/sh\n",
        );
        r.write(
            "/etc/group",
            "root:x:0:\nsudo:x:27:alice,bob,dave\ndocker:x:990:\nalice:x:1000:\nbob:x:1001:\ncarol:x:1002:\n\
             dave:x:1003:\nteam:x:1100:carol\n",
        );
        r.write("/etc/shadow", "root:*:1::\nalice:$y$a:1::\nbob:$y$b:1::\ncarol:$y$c:1::\ndave:!$y$d:1::\n");
        r
    }

    fn bench(r: &TempRoot, run: Arc<MockRunner>) -> Bench {
        Bench::new(&r.config(), Arc::new(Accounts::new(r.config(), run)))
    }

    fn quiet() -> Arc<MockRunner> {
        MockRunner::new(|_, _| ok(""))
    }

    #[test]
    fn groups_and_descriptions() {
        let r = root("ac-groups");
        let run = quiet();
        let b = bench(&r, run.clone());
        b.call("CreateGroup", &("makers", "People who make")).unwrap();
        b.call("SetDescription", &("group", "team", "The team")).unwrap();
        b.call("SetDescription", &("user", "carol", "Guest")).unwrap();
        assert_eq!(
            b.json("GetDescriptions", &()),
            json!({"users": {"carol": "Guest"}, "groups": {"makers": "People who make", "team": "The team"}})
        );
        b.call("RenameGroup", &("team", "crew")).unwrap();
        b.call("DeleteGroup", &("team",)).unwrap();
        assert_eq!(b.json("GetDescriptions", &())["groups"]["crew"], "The team");
        assert_eq!(run.lines(), ["GroupAdd -- makers", "GroupMod -n crew -- team", "GroupDel -- team"]);
        // Reading the descriptions asks polkit nothing.
        let asked: Vec<String> = b.auth.asked.lock().unwrap().iter().map(|a| a.0.clone()).collect();
        assert_eq!(asked, [GROUPS, GROUPS, USER_FLAGS, GROUPS, GROUPS]);
    }

    #[test]
    fn privileged_groups_never_use_the_remembered_password() {
        let r = root("ac-tier");
        let groups = r.read("/etc/group");
        r.write("/etc/group", &format!("{groups}video:x:44:\nrender:x:109:\n"));
        let b = bench(&r, quiet());
        b.call("SetMembers", &("docker", &["carol"][..], NONE)).unwrap();
        b.call("SetMembers", &("team", &["bob"][..], NONE)).unwrap();
        let _ = b.call("RenameGroup", &("team", "lxd"));
        let _ = b.call("CreateGroup", &("kvm", ""));
        // Newly added root-equivalent groups (input, kmem, systemd-journal, staff, wheel, incus-admin)
        // and any system group (gid < 1000) require fresh admin authentication.
        for g in ["input", "kmem", "systemd-journal", "staff", "wheel", "incus-admin"] {
            b.call("CreateGroup", &(g, "")).unwrap();
        }
        b.call("SetMembers", &("video", &["carol"][..], NONE)).unwrap();
        b.call("SetMembers", &("render", &["carol"][..], NONE)).unwrap();
        // Another user's primary group (UPG, gid >= 1000 matching /etc/passwd) also requires admin-groups.
        b.call("SetMembers", &("bob", &["carol"][..], NONE)).unwrap();
        let asked: Vec<String> = b.auth.asked.lock().unwrap().iter().map(|a| a.0.clone()).collect();
        assert_eq!(
            asked,
            [
                ADMIN_GROUPS_ACTION,
                GROUPS,
                ADMIN_GROUPS_ACTION,
                ADMIN_GROUPS_ACTION,
                ADMIN_GROUPS_ACTION,
                ADMIN_GROUPS_ACTION,
                ADMIN_GROUPS_ACTION,
                ADMIN_GROUPS_ACTION,
                ADMIN_GROUPS_ACTION,
                ADMIN_GROUPS_ACTION,
                ADMIN_GROUPS_ACTION,
                ADMIN_GROUPS_ACTION,
                ADMIN_GROUPS_ACTION,
            ]
        );
    }

    #[test]
    fn built_in_and_personal_groups_stay() {
        let r = root("ac-builtin");
        let run = quiet();
        let b = bench(&r, run.clone());
        for g in ["sudo", "docker", "root", "alice", "gone"] {
            assert_eq!(b.error("DeleteGroup", &(g,)), "Invalid", "{g}");
            assert_eq!(b.error("RenameGroup", &(g, "other")), "Invalid", "{g}");
        }
        for g in ["team", "carol"] {
            assert_eq!(b.error("CreateGroup", &(g, "")), "Invalid");
        }
        assert_eq!(b.error("RenameGroup", &("team", "bob")), "Invalid");
        assert!(run.lines().is_empty());
    }

    #[test]
    fn the_last_administrator_stays_one() {
        let r = root("ac-last");
        let run = quiet();
        let b = bench(&r, run.clone());
        // dave is locked, so he does not count as the one who is left.
        assert_eq!(b.error("SetMembers", &("sudo", NONE, &["alice", "bob"][..])), "Invalid");
        // Adding someone in the same request does not make up for it: the add could fail.
        assert_eq!(b.error("SetMembers", &("sudo", &["carol"][..], &["alice", "bob"][..])), "Invalid");
        assert_eq!(b.error("SetMembers", &("sudo", &["bob"][..], &["bob"][..])), "Invalid");
        assert!(run.lines().is_empty());
        b.call("SetMembers", &("sudo", NONE, &["bob"][..])).unwrap();
        assert_eq!(run.lines(), ["Gpasswd -d bob sudo"]);
        // Without the password file nobody can be counted: refused, not guessed.
        std::fs::remove_file(r.path("/etc/shadow")).unwrap();
        assert_eq!(b.error("SetMembers", &("sudo", NONE, &["bob"][..])), "Failed");
        assert_eq!(run.lines().len(), 1);
    }

    #[test]
    fn half_done_member_changes_are_taken_back() {
        let r = root("ac-half");
        let run = MockRunner::new(|_, a| if a == ["-a", "bob", "team"] { fail("busy") } else { ok("") });
        let b = bench(&r, run.clone());
        assert_eq!(b.error("SetMembers", &("team", &["alice", "bob"][..], &["carol"][..])), "Failed");
        assert_eq!(
            run.lines(),
            [
                "Gpasswd -d carol team", "Gpasswd -a alice team", "Gpasswd -a bob team",
                "Gpasswd -d alice team", "Gpasswd -a carol team",
            ]
        );
        assert_eq!(b.error("SetMembers", &("carol", NONE, &["carol"][..])), "Invalid");
        assert_eq!(b.error("SetMembers", &("team", &["nobody"][..], NONE)), "Invalid");
        assert_eq!(b.error("SetMembers", &("team", vec!["alice"; 65], NONE)), "Invalid");
    }

    #[test]
    fn expired_passwords_never_lock_out_the_caller_or_the_last_admin() {
        let r = root("ac-expire");
        let run = quiet();
        let b = bench(&r, run.clone());
        assert_eq!(b.error("ExpirePassword", &("alice", true)), "Invalid");
        // The same account under another name is still the caller's.
        let passwd = r.read("/etc/passwd");
        r.write("/etc/passwd", &format!("{passwd}alias:x:1000:1000::/home/alice:/bin/sh\n"));
        assert_eq!(b.error("ExpirePassword", &("alias", true)), "Invalid");
        r.write("/etc/lightdm/lightdm.conf.d/50-x.conf", "[Seat:*]\nautologin-user=bob\n");
        r.write("/etc/lightdm/lightdm.conf", "[LightDM]\nautologin-user=bob\n[SeatDefaults]\nautologin-user = carol\n");
        assert_eq!(b.error("ExpirePassword", &("carol", true)), "Invalid");
        r.write("/etc/shadow", "alice:!x:1::\nbob:$y$b:1::\ncarol:$y$c:1::\ndave:!x:1::\n");
        assert_eq!(b.error("ExpirePassword", &("bob", true)), "Invalid");
        for system in ["root", "gone"] {
            assert_eq!(b.error("ExpirePassword", &(system, true)), "Invalid");
        }
        assert!(run.lines().is_empty());
        b.call("ExpirePassword", &("dave", true)).unwrap();
        b.call("ExpirePassword", &("alice", false)).unwrap();
        assert_eq!(run.lines()[0], "Chage -d 0 -- dave");
        assert!(run.lines()[1].starts_with("Chage -d 2") && run.lines()[1].ends_with(" -- alice"));
        let asked: Vec<String> = b.auth.asked.lock().unwrap().iter().map(|a| a.0.clone()).collect();
        assert!(asked.iter().all(|a| a == EXPIRE_PASSWORD), "{asked:?}");
    }

    #[test]
    fn names_never_become_options_or_paths() {
        let r = root("ac-names");
        let run = quiet();
        let b = bench(&r, run.clone());
        for n in ["", "-r", "a b", "a:b", "../x", "A", "a\n", "1a", &"a".repeat(33)] {
            assert_eq!(b.error("DeleteGroup", &(n,)), "Invalid", "{n:?}");
            assert_eq!(b.error("SetMembers", &("team", &[n][..], NONE)), "Invalid", "{n:?}");
            assert_eq!(b.error("KeepFiles", &(n, "alice")), "Invalid", "{n:?}");
        }
        assert_eq!(b.error("CreateGroup", &("ok", "a\nb")), "Invalid");
        assert_eq!(b.error("SetDescription", &("thing", "carol", "x")), "Invalid");
        assert!(b.auth.asked.lock().unwrap().is_empty() && run.lines().is_empty());
    }

    #[test]
    fn refused_callers_change_nothing() {
        for answer in [Ok(Verdict::Denied), Ok(Verdict::Dismissed), Err("gone".to_string())] {
            let r = root("ac-deny");
            let run = quiet();
            let svc = Arc::new(Accounts::new(r.config(), run.clone()));
            let b = Bench::with(&r.config(), svc, answer.clone(), Arc::new(OpenGate));
            let want = if answer == Ok(Verdict::Dismissed) { "Dismissed" } else { "NotAuthorized" };
            let before = snapshot(&r.path("/etc"));
            assert_eq!(b.error("CreateGroup", &("new", "")), want);
            assert_eq!(b.error("SetMembers", &("sudo", &["carol"][..], NONE)), want);
            assert_eq!(b.error("ExpirePassword", &("carol", true)), want);
            assert_eq!(b.error("KeepFiles", &("carol", "alice")), want);
            assert_eq!(b.error("SetDescription", &("user", "carol", "x")), want);
            assert!(run.lines().is_empty());
            assert_eq!(before, snapshot(&r.path("/etc")));
            assert!(!r.path("/var/lib/nfua-accounts/descriptions.json").exists());
        }
        let r = root("ac-gate");
        let run = quiet();
        let svc = Arc::new(Accounts::new(r.config(), run.clone()));
        let b = Bench::with(&r.config(), svc, Ok(Verdict::Authorized), Arc::new(ClosedGate));
        assert_eq!(b.error("CreateGroup", &("new", "")), "AutomationSession");
        assert!(b.auth.asked.lock().unwrap().is_empty() && run.lines().is_empty());
    }

    // ---- keep files: real folders, so every account has the uid of whoever runs the tests ----

    fn homes(tag: &str) -> Option<TempRoot> {
        // SAFETY: `getuid` has no preconditions.
        let uid = unsafe { libc::getuid() };
        if !PEOPLE.contains(&uid) {
            return None;
        }
        let r = root(tag);
        // SAFETY: `getgid` has no preconditions.
        let gid = unsafe { libc::getgid() };
        r.write(
            "/etc/passwd",
            &format!("old:x:{uid}:{gid}:Old/User,x:/home/old:/bin/sh\nme:x:{uid}:{gid}::/home/me:/bin/sh\n"),
        );
        r.write("/home/old/docs/a.txt", "hello");
        r.write("/home/old/tool", "#!");
        std::fs::set_permissions(r.path("/home/old/tool"), std::fs::Permissions::from_mode(0o4755)).unwrap();
        r.link("/home/old/link", "/etc/passwd");
        r.write("/home/me/x", "");
        Some(r)
    }

    /// Stands in for `cp -a SRC/. DST/.`.
    fn copier() -> Arc<MockRunner> {
        fn copy(a: &Path, b: &Path) {
            for e in std::fs::read_dir(a).unwrap().flatten() {
                let (t, to) = (e.file_type().unwrap(), b.join(e.file_name()));
                if t.is_dir() {
                    std::fs::create_dir(&to).unwrap();
                    copy(&e.path(), &to);
                } else if t.is_symlink() {
                    std::os::unix::fs::symlink(std::fs::read_link(e.path()).unwrap(), to).unwrap();
                } else if t.is_file() {
                    std::fs::copy(e.path(), to).unwrap();
                } else {
                    use std::os::unix::ffi::OsStrExt;
                    if let Ok(c_to) = std::ffi::CString::new(to.as_os_str().as_bytes()) {
                        // SAFETY: a valid C string for the call.
                        let _ = unsafe { libc::mkfifo(c_to.as_ptr(), 0o600) };
                    }
                }
            }
        }
        MockRunner::new(|t, a| {
            assert_eq!((t, &a[..4]), (Tool::Cp, &["-a", "-x", "--no-preserve=ownership", "--"][..]));
            assert!(a[4].starts_with("/proc/self/fd/") && a[5].starts_with("/proc/self/fd/"));
            copy(Path::new(a[4]), Path::new(a[5]));
            ok("")
        })
    }

    #[test]
    fn kept_files_land_on_the_callers_desktop() {
        let Some(r) = homes("ac-keep") else { return };
        let b = bench(&r, copier());
        let keep = || match b.call_as(":1.7", "KeepFiles", &("old", "me")).unwrap().reply {
            Reply::Text(s) => s,
            other => panic!("{other:?}"),
        };
        assert!(keep().ends_with("/home/me/Desktop/Old_User's files"));
        let at = "/home/me/Desktop/Old_User's files";
        assert_eq!(r.read(&format!("{at}/docs/a.txt")), "hello");
        let mode = |p: &str| std::fs::metadata(r.path(p)).unwrap().permissions().mode() & 0o7777;
        assert_eq!((mode(at), mode(&format!("{at}/tool"))), (0o700, 0o755));
        assert!(keep().ends_with("Old_User's files (2)"));
        assert_eq!(std::fs::read_dir(r.path("/home/me/Desktop")).unwrap().count(), 2);
        assert_eq!(r.read("/home/old/docs/a.txt"), "hello");
    }

    #[test]
    fn kept_files_never_follow_links_or_go_to_someone_else() {
        let Some(r) = homes("ac-keeplink") else { return };
        let run = copier();
        let b = bench(&r, run.clone());
        let kind = |u: &str, o: &str| {
            let e = b.call_as(":1.7", "KeepFiles", &(u, o)).unwrap_err();
            e.name().rsplit('.').next().unwrap().to_string()
        };
        assert_eq!(kind("me", "me"), "Invalid");
        assert_eq!(kind("old", "alice"), "Invalid");
        r.write("/elsewhere/x", "");
        r.link("/home/me/Desktop", r.path("/elsewhere").to_str().unwrap());
        assert_eq!(kind("old", "me"), "Invalid");
        std::fs::remove_file(r.path("/home/me/Desktop")).unwrap();
        // A home folder that is a link, or a folder above all homes.
        std::fs::rename(r.path("/home/old"), r.path("/home/real")).unwrap();
        r.link("/home/old", r.path("/elsewhere").to_str().unwrap());
        assert_eq!(kind("old", "me"), "Invalid");
        let passwd = r.read("/etc/passwd");
        for home in ["/", "/home", "/home/../home"] {
            r.write("/etc/passwd", &passwd.replace("/home/old", home));
            assert_eq!(kind("old", "me"), "Invalid", "{home}");
        }
        assert!(run.lines().is_empty());
        assert_eq!(std::fs::read_dir(r.path("/elsewhere")).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_copy_leaves_nothing_behind() {
        let Some(r) = homes("ac-keepfail") else { return };
        // cp fails; then cp says yes but copied nothing.
        for run in [MockRunner::new(|_, _| fail("disk error")), quiet()] {
            let b = bench(&r, run);
            assert!(b.call_as(":1.7", "KeepFiles", &("old", "me")).is_err());
            assert_eq!(std::fs::read_dir(r.path("/home/me/Desktop")).unwrap().count(), 0);
        }
    }

    #[test]
    fn keep_files_blocks_running_processes_skips_fifos_and_guards_new_privileged_groups() {
        let r_priv = root("ac-priv-new");
        r_priv.write(
            "/etc/group",
            "sudo:x:27:alice\nplugdev:x:46:\nnopasswdlogin:x:1001:\ntty:x:1002:\nvideo:x:1003:\nlpadmin:x:1004:\n",
        );
        let b_priv = bench(&r_priv, quiet());
        for g in ["nopasswdlogin", "tty", "video", "lpadmin"] {
            b_priv.call("SetMembers", &(g, vec!["bob"], Vec::<&str>::new())).unwrap();
            assert_eq!(
                b_priv.auth.asked.lock().unwrap().pop().unwrap().0,
                ADMIN_GROUPS_ACTION,
                "group {g} must ask admin-groups action"
            );
        }

        let Some(r) = homes("ac-proc-fifo") else { return };
        // Special FIFO inside source home is stripped during copy and never chown'd or counted.
        let fifo = r.path("/home/old/pipe.fifo");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a valid C string for the call.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let b = bench(&r, copier());
        b.call_as(":1.7", "KeepFiles", &("old", "me")).unwrap();
        let copied = r.path("/home/me/Desktop/Old_User's files");
        assert!(copied.join("docs/a.txt").is_file());
        assert!(std::fs::symlink_metadata(copied.join("pipe.fifo")).is_err(), "FIFO must be dropped");

        // Running process matching target UID stops KeepFiles.
        // SAFETY: `getuid` has no preconditions.
        let uid = unsafe { libc::getuid() };
        r.write("/proc/4242/status", &format!("Name:\tsh\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"));
        assert_eq!(b.call_as(":1.7", "KeepFiles", &("old", "me")).unwrap_err().name().rsplit('.').next().unwrap(), "Invalid");
    }

    #[test]
    fn autologin_user_prefers_nfua_dm_conf_over_lightdm() {
        let r = root("ac-nfuadm");
        r.write("/etc/lightdm/lightdm.conf", "[SeatDefaults]\nautologin-user=alice\n");
        assert_eq!(autologin_user(&r.config()), "alice");
        r.write("/etc/nfua-dm/nfua-dm.conf", "[Seat:*]\nautologin-user=bob\n");
        assert_eq!(autologin_user(&r.config()), "bob");
        r.write("/etc/nfua-dm/nfua-dm.conf.d/90-local.conf", "[Seat:*]\nautologin-user=carol\n");
        assert_eq!(autologin_user(&r.config()), "carol");
    }
}
