//! Layout v2, nested snapshots, the btrfs space rules (F1), the protected set and the trial lock.

use super::*;
use crate::testing::{ok, temp_root, MockRunner, MockSubvols, TempRoot};
use std::sync::atomic::Ordering;

const V2: &str = "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n\
                  2 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n\
                  3 1 0:20 /@var_log /var/log rw - btrfs /dev/sda1 rw\n\
                  4 1 0:20 /@var_cache /var/cache rw - btrfs /dev/sda1 rw\n\
                  5 1 0:20 /@snapshots /.snapshots rw - btrfs /dev/sda1 rw\n";
const V1: &str = "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n\
                  2 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n\
                  3 1 0:20 /@restore /var/lib/nfua-restore/snapshots rw - btrfs /dev/sda1 rw\n";
const TOP: &str = "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n2 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n";
const STATUS: &str = "Package: bash\nStatus: install ok installed\nArchitecture: amd64\nVersion: 5.2\n";

fn system(tag: &str, mounts: &str, settings: &str) -> TempRoot {
    let r = temp_root(tag);
    r.write("/proc/1/mountinfo", mounts);
    r.write("/proc/sys/kernel/osrelease", "7.3.8-nfua2\n");
    r.write("/proc/sys/kernel/random/boot_id", "b007-1d\n");
    r.write("/proc/cmdline", "BOOT_IMAGE=/@/boot/vmlinuz-7.3.8-nfua2 root=UUID=aa ro quiet\n");
    r.write(CONF, settings);
    r.write("/etc/fstab", "UUID=aa / btrfs defaults,subvol=@ 0 0\n");
    r.write("/usr/bin/x", "");
    r.write("/var/lib/dpkg/status", STATUS);
    r.write("/boot/vmlinuz-7.3.8-nfua2", "kernel");
    r.write("/boot/initrd.img-7.3.8-nfua2", "initrd");
    r.write("/usr/lib/modules/7.3.8-nfua2/modules.dep", "");
    r.write("/var/cache/debconf/config.dat", "Name: a\n");
    r.write("/var/cache/debconf/passwords.dat", "secret\n");
    r.write("/home/u/file", "");
    r
}

fn points(r: &TempRoot, mock: &Arc<MockSubvols>) -> Points {
    let run = MockRunner::new(|_, _| ok(""));
    Points::new(&r.config(), run, Arc::new(|| Ok((200 * GB, 100 * GB)))).with_subvols(mock.clone())
}

fn make(p: &Points, kind: &str) -> String {
    p.create("A point", kind, false, &|_, _, _| {}, &|| false).unwrap()["id"].as_str().unwrap().to_string()
}

fn retime(p: &Points, id: &str, time: f64) {
    let mut m = p.get(id).unwrap();
    m["time"] = json!(time);
    p.put(&m, None).unwrap();
}

#[test]
fn layout_detection_v1_v2_top_level_and_trial() {
    let mock = MockSubvols::new(100 * GB);
    for (mounts, want, store) in [
        (V2, Layout::V2, Some("/.snapshots")),
        (V1, Layout::V1, Some("/var/lib/nfua-restore/snapshots")),
        (TOP, Layout::TopLevel, None),
        ("1 0 8:1 / / rw - ext4 /dev/sda1 rw\n", Layout::None, None),
    ] {
        let r = system("v2-detect", mounts, "{}");
        let p = points(&r, &mock);
        assert_eq!((p.layout, p.store_mount()), (want, store), "{mounts}");
        assert!(p.trial.is_none());
    }
    // A trial start: overlay root + the record the initramfs wrote = btrfs engine, never the copy one.
    let r = system("v2-trial", "1 0 0:30 / / rw - overlay overlay rw\n5 1 0:20 /@snapshots /.snapshots rw - btrfs /dev/sda1 rw\n", "{}");
    r.write(TRIAL_FILE, r#"{"id": "20261209-211400", "mode": "trial", "device": "/dev/sda1"}"#);
    let p = points(&r, &mock);
    assert_eq!((p.kind, p.layout), (Kind::Btrfs, Layout::V2));
    assert_eq!(p.trial.as_ref().map(|t| (t.id.as_str(), t.device.as_str())), Some(("20261209-211400", "/dev/sda1")));
    assert_eq!(p.btrfs_device(), "/dev/sda1");
    // A record that is not an id or not a device is ignored (no trial, no btrfs).
    r.write(TRIAL_FILE, r#"{"id": "../x", "mode": "trial", "device": "/dev/sda1"}"#);
    assert_eq!(points(&r, &mock).kind, Kind::Copy);
}

#[test]
fn a_v2_snapshot_is_nested_with_its_record_packages_and_debconf_beside_it() {
    let r = system("v2-create", V2, r#"{"enabled": true}"#);
    let mock = MockSubvols::new(100 * GB);
    let p = points(&r, &mock);
    let id = make(&p, "Update");
    let entry = r.path(&format!("/.snapshots/{id}"));
    assert_eq!(Points::entry_in(&r.path("/.snapshots"), &id), Some(Entry::Nested));
    assert!(entry.join("snapshot/etc/fstab").is_file());
    assert!(!entry.join("snapshot/.snapshots").exists(), "the store is never inside a snapshot");
    let info: Value = serde_json::from_str(&fs::read_to_string(entry.join("info.json")).unwrap()).unwrap();
    assert_eq!(info["schema"], 2);
    assert_eq!(info["layout"], "v2");
    assert_eq!(info["subvol"]["path"], format!("@snapshots/{id}/snapshot"));
    assert_eq!(info["subvol"]["ro"], true);
    assert!(info["subvol"]["create_ms"].is_u64());
    assert_eq!(info["dpkg"]["status_sha256"], crate::hash::sha256_hex(STATUS.as_bytes()));
    assert_eq!(info["dpkg"]["packages"], 1);
    assert_eq!(info["boot"]["boot_id"], "b007-1d");
    assert_eq!(info["boot"]["running_kernel"], "7.3.8-nfua2");
    assert_eq!(info["kernels_detail"][0]["version"], "7.3.8-nfua2");
    assert_eq!(info["kernels_detail"][0]["modules"], true);
    assert_eq!(info["kernels_detail"][0]["signed"], false);
    assert_eq!(info["extra"]["debconf"], true);
    assert_eq!(fs::read_to_string(entry.join("extra/debconf/config.dat")).unwrap(), "Name: a\n");
    assert_eq!(fs::read_to_string(entry.join("packages.tsv")).unwrap(), "bash:amd64\t5.2\n");
    for (f, mode) in [("info.json", 0o600), ("packages.tsv", 0o600), ("extra/debconf/passwords.dat", 0o600)] {
        assert_eq!(fs::metadata(entry.join(f)).unwrap().permissions().mode() & 0o777, mode, "{f}");
    }
    assert_eq!(fs::metadata(&entry).unwrap().permissions().mode() & 0o777, 0o700);
    // The public index and the full record agree; `tree` and `info` find it.
    assert_eq!(p.get(&id).unwrap()["subvol"], info["subvol"]);
    assert_eq!(&*p.tree(&id).unwrap(), entry.join("snapshot"));
    assert_eq!(p.info(&id).unwrap()["id"], json!(id));
    // Known good once this start passed the good-boot check.
    crate::bootmenu::record_good_boot(&p).unwrap();
    let id2 = make(&p, "Update");
    assert_eq!(p.get(&id2).unwrap()["boot"]["known_good"], true);
    assert_eq!(p.get(&id).unwrap()["boot"]["known_good"], false);
}

#[test]
fn an_error_after_the_snapshot_leaves_nothing() {
    let r = system("v2-half", V2, r#"{"enabled": true}"#);
    let mock = MockSubvols::new(100 * GB);
    let p = points(&r, &mock);
    let calls = std::sync::atomic::AtomicU32::new(0);
    // Cancelled right after the snapshot was taken.
    let stop = || calls.fetch_add(1, Ordering::Relaxed) >= 2;
    let err = p.create("x", "Update", false, &|_, _, _| {}, &stop).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Cancelled);
    assert_eq!(mock.deleted.lock().unwrap().len(), 1, "the recorded tree was deleted");
    assert!(safety::list(&r.path("/.snapshots")).iter().all(|e| !e.file_name().unwrap().to_str().unwrap().starts_with("20")));
    assert!(p.all().is_empty());
}

/// Makes the tree, then reports the post-create check as failed (what the wrong read-only bit did on
/// every real kernel).
struct FailsAfterCreate(Arc<MockSubvols>);

impl SubvolOps for FailsAfterCreate {
    fn snapshot_ro(&self, src: &Path, dst_parent: &Path, name: &str) -> Result<SubvolMeta> {
        self.0.snapshot_ro(src, dst_parent, name)?;
        Err(HelperError::failed("the new snapshot is not read-only"))
    }
    fn snapshot_rw(&self, src: &Path, dst_parent: &Path, name: &str) -> Result<()> {
        self.0.snapshot_rw(src, dst_parent, name)
    }
    fn info(&self, path: &Path) -> Result<SubvolMeta> {
        self.0.info(path)
    }
    fn delete(&self, path: &Path, expect: Option<&SubvolMeta>) -> Result<()> {
        self.0.delete(path, expect)
    }
    fn set_readonly(&self, path: &Path, ro: bool) -> Result<()> {
        self.0.set_readonly(path, ro)
    }
    fn sync(&self, store: &Path) -> Result<()> {
        self.0.sync(store)
    }
    fn space(&self, store: &Path) -> Result<nfua_btrfs::Space> {
        self.0.space(store)
    }
}

fn store_ids(r: &TempRoot) -> Vec<String> {
    safety::list(&r.path("/.snapshots"))
        .iter()
        .filter_map(|e| e.file_name()?.to_str().filter(|n| is_id(n)).map(str::to_string))
        .collect()
}

#[test]
fn a_failed_snapshot_never_leaves_an_unlisted_subvolume() {
    let r = system("v2-orphan-create", V2, r#"{"enabled": true}"#);
    let mock = MockSubvols::new(100 * GB);
    let run = MockRunner::new(|_, _| ok(""));
    let p = Points::new(&r.config(), run, Arc::new(|| Ok((200 * GB, 100 * GB))))
        .with_subvols(Arc::new(FailsAfterCreate(mock.clone())));
    for _ in 0..3 {
        let err = p.create("x", "Update", false, &|_, _, _| {}, &|| false).unwrap_err();
        assert!(err.message.contains("not read-only"), "{}", err.message);
    }
    assert_eq!(mock.deleted.lock().unwrap().len(), 3, "every half-made tree was destroyed");
    assert!(store_ids(&r).is_empty(), "no store entry stays behind: {:?}", store_ids(&r));
    assert!(p.all().is_empty());
}

#[test]
fn orphans_of_older_runs_are_swept_but_never_recorded_or_fresh_ones() {
    let r = system("v2-orphan-sweep", V2, r#"{"enabled": true}"#);
    let mock = MockSubvols::new(100 * GB);
    let p = points(&r, &mock);
    let kept = make(&p, "Manual");
    let orphan = |id: &str, age: Duration| {
        let e = r.path(&format!("/.snapshots/{id}"));
        mock.snapshot_ro(&r.path("/etc"), &e, "snapshot").unwrap();
        let when = std::time::SystemTime::now() - age;
        fs::File::open(&e).unwrap().set_modified(when).unwrap();
    };
    orphan("20200101-000000", ORPHAN_AGE + Duration::from_secs(60));
    orphan("20200101-000001-2", ORPHAN_AGE * 4);
    orphan("20991231-235959", Duration::ZERO);
    // A complete record beside the tree (index lost by a rollback) is reindexed, never swept.
    orphan("20200101-000002", ORPHAN_AGE * 2);
    let rec = json!({"id": "20200101-000002", "complete": true});
    fs::write(r.path("/.snapshots/20200101-000002/info.json"), rec.to_string()).unwrap();
    let gone = p.sweep_orphans();
    assert_eq!(gone, vec!["20200101-000000".to_string(), "20200101-000001-2".to_string()]);
    let mut left = store_ids(&r);
    left.sort();
    let mut want = vec!["20200101-000002".to_string(), "20991231-235959".to_string(), kept.clone()];
    want.sort();
    assert_eq!(left, want);
    assert!(p.get(&kept).is_some());
    // A trial or pending id is protected even without a record.
    orphan("20200101-000003", ORPHAN_AGE * 2);
    let pending = p.state("pending.json");
    fs::create_dir_all(pending.parent().unwrap()).unwrap();
    fs::write(&pending, r#"{"id": "20200101-000003"}"#).unwrap();
    assert!(p.sweep_orphans().is_empty());
    assert!(r.path("/.snapshots/20200101-000003/snapshot").is_dir());
}

#[test]
fn f1_btrfs_make_room_gives_up_at_most_three_snapshots() {
    let r = system("v2-f1", V2, r#"{"enabled": true, "keep_count": 50}"#);
    let mock = MockSubvols::new(100 * GB);
    let p = points(&r, &mock);
    let ids: Vec<String> = (0..6).map(|_| make(&p, "Update")).collect();
    // Space that never comes back (shared extents, cleaner not done): a loop would delete them all.
    mock.set_space(Ok(nfua_btrfs::Space { free_data: GB, unallocated: 0, meta_free: 4 * GB }));
    let err = p.create("x", "Update", false, &|_, _, _| {}, &|| false).unwrap_err();
    assert_eq!(err.kind, ErrorKind::NoSpace, "{}", err.message);
    assert!(err.message.contains("gave up 3"), "{}", err.message);
    assert_eq!(mock.deleted.lock().unwrap().len(), 3);
    assert_eq!(mock.syncs.load(Ordering::Relaxed), 3, "waits for the cleaner after each delete");
    assert_eq!(p.all().len(), 3);
    // The oldest automatic ones went.
    let left: Vec<String> = p.all().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(left, ids[3..]);

    // Metadata nearly full counts too.
    mock.deleted.lock().unwrap().clear();
    mock.set_space(Ok(nfua_btrfs::Space { free_data: 100 * GB, unallocated: 0, meta_free: 100 << 20 }));
    let err = p.create("x", "Update", false, &|_, _, _| {}, &|| false).unwrap_err();
    assert!(err.message.contains("metadata"), "{}", err.message);
    assert_eq!(mock.deleted.lock().unwrap().len(), 3);

    // Free space that cannot be read: nothing made, nothing deleted.
    mock.set_space(Ok(nfua_btrfs::Space { free_data: 100 * GB, unallocated: 0, meta_free: 4 * GB }));
    make(&p, "Update");
    make(&p, "Update");
    mock.deleted.lock().unwrap().clear();
    mock.set_space(Err("no /sys".into()));
    let err = p.create("x", "Update", false, &|_, _, _| {}, &|| false).unwrap_err();
    assert_eq!(err.kind, ErrorKind::NoSpace);
    assert!(mock.deleted.lock().unwrap().is_empty());
    assert_eq!(p.all().len(), 2);
}

#[test]
fn protected_points_are_never_pruned() {
    let r = system("v2-protect", V2, r#"{"enabled": true, "keep_count": 50, "max_age_days": 0}"#);
    let mock = MockSubvols::new(100 * GB);
    let p = points(&r, &mock);
    crate::bootmenu::record_good_boot(&p).unwrap();
    let pinned = make(&p, "Manual");
    p.set_pinned(&pinned, true).unwrap();
    let good = make(&p, "Update");
    let undo = make(&p, "Undo");
    let pending = make(&p, "Install");
    let tx = make(&p, "Update");
    // Every point with a distinct time, oldest first in the order made.
    for (n, id) in [&pinned, &good, &undo, &pending, &tx].iter().enumerate() {
        retime(&p, id, 1000.0 + n as f64);
    }
    // Only "good" was taken in a start that passed the good-boot check.
    for id in [&pinned, &pending, &tx] {
        let mut m = p.get(id).unwrap();
        m["boot"]["known_good"] = json!(false);
        p.put(&m, None).unwrap();
    }
    r.write("/var/lib/nfua-restore/pending.json", &json!({"id": pending}).to_string());
    fs::create_dir_all(r.path("/.snapshots/.nfua/tx")).unwrap();
    r.write("/.snapshots/.nfua/tx/apt-1-2.json", &json!({"id": tx}).to_string());
    // The system changed since: the "good" one is the previous working snapshot now.
    r.write("/var/lib/dpkg/status", &format!("{STATUS}\nPackage: new\nStatus: install ok installed\nVersion: 1\n"));
    assert_eq!(p.previous_working().unwrap()["id"], json!(good));
    r.write(CONF, r#"{"enabled": true, "keep_count": 1, "max_age_days": 0}"#);
    let p = points(&r, &mock);
    let protected = p.protected();
    for id in [&pinned, &good, &undo, &pending, &tx] {
        assert!(protected.contains(id.as_str()), "{id}");
    }
    let last = make(&p, "Update");
    let ids: BTreeSet<String> = p.all().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect();
    for id in [&pinned, &good, &undo, &pending, &tx, &last] {
        assert!(ids.contains(id.as_str()), "{id} was pruned");
    }
}

#[test]
fn the_age_rule_only_takes_old_automatic_points() {
    let r = system("v2-age", V2, r#"{"enabled": true, "keep_count": 50, "max_age_days": 30}"#);
    let mock = MockSubvols::new(100 * GB);
    let p = points(&r, &mock);
    let old_auto = make(&p, "Update");
    let old_manual = make(&p, "Manual");
    let fresh = make(&p, "Update");
    let long_ago = store::unix_now_f64() - 40.0 * 86_400.0;
    retime(&p, &old_auto, long_ago);
    retime(&p, &old_manual, long_ago);
    let newest = make(&p, "Update");
    let ids: Vec<String> = p.all().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect();
    assert!(!ids.contains(&old_auto));
    for id in [&old_manual, &fresh, &newest] {
        assert!(ids.contains(id), "{id}");
    }
}

#[test]
fn delete_checks_the_recorded_tree_and_never_the_running_trial() {
    let r = system("v2-delete", V2, r#"{"enabled": true}"#);
    let mock = MockSubvols::new(100 * GB);
    let p = points(&r, &mock);
    let id = make(&p, "Update");
    // Something swapped another tree in under the same name.
    let info = r.path(&format!("/.snapshots/{id}/info.json"));
    let mut v: Value = serde_json::from_str(&fs::read_to_string(&info).unwrap()).unwrap();
    v["subvol"]["treeid"] = json!(4242);
    fs::write(&info, v.to_string()).unwrap();
    assert!(p.delete(&id).unwrap_err().message.contains("not the snapshot that was recorded"));
    assert!(r.path(&format!("/.snapshots/{id}/snapshot")).is_dir());
    // The running trial is the one hard lock; creating a snapshot of a trial is refused as well.
    r.write("/proc/1/mountinfo", &format!("1 0 0:30 / / rw - overlay overlay rw\n{}", V2.lines().skip(1).collect::<Vec<_>>().join("\n")));
    r.write(TRIAL_FILE, &json!({"id": id, "mode": "trial", "device": "/dev/sda1"}).to_string());
    let t = points(&r, &mock);
    assert_eq!(t.delete(&id).unwrap_err().kind, ErrorKind::Refused);
    assert_eq!(t.create("x", "Manual", false, &|_, _, _| {}, &|| false).unwrap_err().kind, ErrorKind::Refused);
    assert!(t.protected().contains(&id));
}

#[test]
fn f8_settings_defaults_and_the_btrfs_install_file() {
    let r = temp_root("v2-f8");
    let s = load_settings(&r.config());
    assert_eq!(s["enabled"], false, "unknown installs (ext4) keep protection off");
    assert_eq!((&s["keep_identity"], &s["strict_apt"], &s["max_age_days"]), (&json!(true), &json!(false), &json!(90)));
    let install = btrfs_install_settings();
    let checked = check_settings(&install).unwrap();
    assert_eq!(checked["enabled"], true);
    assert_eq!(checked["rate_minutes"], 0);
    for bad in [json!({"strict_apt": 1}), json!({"max_age_days": 4000}), json!({"boot_entries_count": 0})] {
        assert!(check_settings(&bad).is_err(), "{bad}");
    }
}

struct V1SafeSubvols(Arc<MockSubvols>);

impl V1SafeSubvols {
    fn copy_no_store(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for e in fs::read_dir(from).into_iter().flatten().flatten() {
            let (a, b) = (e.path(), to.join(e.file_name()));
            let t = e.file_type().unwrap();
            if t.is_dir() && !to.starts_with(&a) && !matches!(e.file_name().to_str(), Some(".snapshots" | "run" | "proc")) {
                Self::copy_no_store(&a, &b);
            } else if t.is_file() {
                fs::copy(&a, &b).unwrap();
            }
        }
    }
}

impl SubvolOps for V1SafeSubvols {
    fn snapshot_ro(&self, src: &Path, dst_parent: &Path, name: &str) -> Result<SubvolMeta> {
        let dst = dst_parent.join(name);
        Self::copy_no_store(src, &dst);
        Ok(SubvolMeta { treeid: 301, uuid: "uuid-301".into(), readonly: true, ..Default::default() })
    }
    fn snapshot_rw(&self, src: &Path, dst_parent: &Path, name: &str) -> Result<()> {
        Self::copy_no_store(src, &dst_parent.join(name));
        Ok(())
    }
    fn info(&self, path: &Path) -> Result<SubvolMeta> {
        self.0.info(path)
    }
    fn delete(&self, path: &Path, expect: Option<&SubvolMeta>) -> Result<()> {
        self.0.delete(path, expect)
    }
    fn set_readonly(&self, path: &Path, ro: bool) -> Result<()> {
        self.0.set_readonly(path, ro)
    }
    fn sync(&self, store: &Path) -> Result<()> {
        self.0.sync(store)
    }
    fn space(&self, store: &Path) -> Result<nfua_btrfs::Space> {
        self.0.space(store)
    }
}

#[test]
fn v1_upgrade_keeps_flat_snapshots_and_cleans_stranded_v2_orphans() {
    let r = system("v1-compat", V1, r#"{"enabled": true}"#);
    let mock = MockSubvols::new(100 * GB);
    let p = Points::new(&r.config(), MockRunner::new(|_, _| ok("")), Arc::new(|| Ok((200 * GB, 100 * GB))))
        .with_subvols(Arc::new(V1SafeSubvols(mock.clone())));
    assert_eq!(p.layout, Layout::V1);

    // Existing Beta 8.1 flat snapshot at /var/lib/nfua-restore/snapshots/<old_id>
    let old_id = "20261201-120000";
    let flat = r.path(&format!("/var/lib/nfua-restore/snapshots/{old_id}"));
    fs::create_dir_all(flat.join("etc")).unwrap();
    fs::write(flat.join("etc/fstab"), "UUID=aa / btrfs defaults,subvol=@ 0 0\n").unwrap();
    fs::write(flat.join("var_marker"), "v1").unwrap();
    let old_meta = json!({
        "id": old_id, "time": 1000.0, "created": "2026-12-01T12:00:00",
        "description": "Beta 8.1 flat", "type": "Manual", "pinned": false,
        "engine": "btrfs", "complete": true,
    });
    r.write(&format!("/var/lib/nfua-restore/points/{old_id}/point.json"), &old_meta.to_string());

    // Stranded half-made Beta 9.0/10 snapshot (<id>/snapshot) left behind after ENOENT failure
    let orphan_id = "20261210-203553";
    let orphan_dir = r.path(&format!("/var/lib/nfua-restore/snapshots/{orphan_id}"));
    mock.snapshot_ro(&r.path("/etc"), &orphan_dir, "snapshot").unwrap();
    let stale = std::time::SystemTime::now() - ORPHAN_AGE - Duration::from_secs(60);
    fs::File::open(&orphan_dir).unwrap().set_modified(stale).unwrap();

    // Creating a new snapshot on layout v1 sweeps the stranded orphan, keeps the Beta 8.1 flat
    // snapshot untouched, and stores the new Beta 9.0/10 nested snapshot at @restore/<id>/snapshot.
    let new_id = make(&p, "Manual");
    assert!(!orphan_dir.exists(), "stranded orphan {orphan_id}/snapshot was swept");
    assert!(flat.is_dir(), "existing Beta 8.1 flat snapshot is never swept");
    assert_eq!(Points::entry_in(&r.path("/var/lib/nfua-restore/snapshots"), old_id), Some(Entry::Flat));
    assert_eq!(Points::entry_in(&r.path("/var/lib/nfua-restore/snapshots"), &new_id), Some(Entry::Nested));
    assert_eq!(&*p.tree(old_id).unwrap(), flat);
    assert_eq!(&*p.tree(&new_id).unwrap(), r.path(&format!("/var/lib/nfua-restore/snapshots/{new_id}/snapshot")));
    let new_info = p.info(&new_id).unwrap();
    assert_eq!(new_info["layout"], "v1");
    assert_eq!(new_info["subvol"]["path"], format!("@restore/{new_id}/snapshot"));

    let ids: Vec<String> = p.all().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(ids, vec![old_id.to_string(), new_id.clone()]);
}

/// Simulates `GET_SUBVOL_INFO` returning `ENOENT` right after `SNAP_CREATE_V2`, verifying that
/// `create_snapshot` removes the half-made tree and leaves zero orphan directories behind.
struct FailsEnoentAfterCreate(Arc<MockSubvols>);

impl SubvolOps for FailsEnoentAfterCreate {
    fn snapshot_ro(&self, src: &Path, dst_parent: &Path, name: &str) -> Result<SubvolMeta> {
        let dst = dst_parent.join(name);
        V1SafeSubvols::copy_no_store(src, &dst);
        fs::write(dst.join(".mock-tree"), "302").unwrap();
        Err(HelperError::failed(format!(
            "cannot read the new snapshot in {}: No such file or directory (os error 2)",
            dst_parent.display()
        )))
    }
    fn snapshot_rw(&self, src: &Path, dst_parent: &Path, name: &str) -> Result<()> {
        V1SafeSubvols::copy_no_store(src, &dst_parent.join(name));
        Ok(())
    }
    fn info(&self, path: &Path) -> Result<SubvolMeta> {
        self.0.info(path)
    }
    fn delete(&self, path: &Path, expect: Option<&SubvolMeta>) -> Result<()> {
        self.0.delete(path, expect)
    }
    fn set_readonly(&self, path: &Path, ro: bool) -> Result<()> {
        self.0.set_readonly(path, ro)
    }
    fn sync(&self, store: &Path) -> Result<()> {
        self.0.sync(store)
    }
    fn space(&self, store: &Path) -> Result<nfua_btrfs::Space> {
        self.0.space(store)
    }
}

#[test]
fn enoent_on_subvol_info_cleans_up_without_leaving_orphans() {
    let r = system("v1-enoent-clean", V1, r#"{"enabled": true}"#);
    let mock = MockSubvols::new(100 * GB);
    let run = MockRunner::new(|_, _| ok(""));
    let p = Points::new(&r.config(), run, Arc::new(|| Ok((200 * GB, 100 * GB))))
        .with_subvols(Arc::new(FailsEnoentAfterCreate(mock.clone())));
    let err = p.create("Test", "Manual", false, &|_, _, _| {}, &|| false).unwrap_err();
    assert!(err.message.contains("os error 2"), "{}", err.message);
    assert!(!err.message.contains("could not be removed"), "{}", err.message);
    assert_eq!(mock.deleted.lock().unwrap().len(), 1);
    let entries: Vec<String> = safety::list(&r.path("/var/lib/nfua-restore/snapshots"))
        .iter()
        .filter_map(|e| e.file_name()?.to_str().filter(|n| is_id(n)).map(str::to_string))
        .collect();
    assert!(entries.is_empty(), "leftover entries: {entries:?}");
}
