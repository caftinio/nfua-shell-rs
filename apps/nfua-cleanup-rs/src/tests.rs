//! Comprehensive sandboxed unit & integration tests for `nfua-cleanup-rs`.
//!
//! CRITICAL SAFETY: Every filesystem test creates an isolated temp directory under
//! `/tmp/nfua-rust-lab-cleanup-test-*` cleaned up via RAII `Drop`. Real user files,
//! caches, Trash, and system directories are NEVER touched.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::categories;
use crate::cli::{self, CliMode};
use crate::drives;
use crate::fmt_size::{fmt_size, parse_size};
use crate::gate;
use crate::guard::{self, Fence};
use crate::icons::{CleanupIcon, IconCache};
use crate::model::{Ctx, DAY};
use crate::sense;
use crate::theme::Palette;

static SEQ: AtomicU64 = AtomicU64::new(0);

struct Sandbox {
    dir: PathBuf,
    home: PathBuf,
    root: PathBuf,
    proc: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-cleanup-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let home = dir.join("home");
        let root = dir.join("root");
        let proc = dir.join("proc");
        fs::create_dir_all(home.join(".cache/thumbnails/large")).unwrap();
        fs::create_dir_all(home.join(".local/share/Trash/files")).unwrap();
        fs::create_dir_all(home.join(".local/share/Trash/info")).unwrap();
        fs::create_dir_all(home.join(".local/state/nfua")).unwrap();
        fs::create_dir_all(home.join(".cache/pip/http")).unwrap();
        fs::create_dir_all(home.join(".cache/fontconfig")).unwrap();
        fs::create_dir_all(home.join(".cache/mesa_shader_cache")).unwrap();
        fs::create_dir_all(home.join(".cache/google-chrome/Cache")).unwrap();
        fs::create_dir_all(home.join(".config/google-chrome")).unwrap();
        fs::create_dir_all(home.join("Desktop")).unwrap();
        fs::create_dir_all(home.join("Documents/inner")).unwrap();
        fs::create_dir_all(home.join("Projects")).unwrap();
        fs::create_dir_all(root.join("tmp")).unwrap();
        fs::create_dir_all(root.join("var/tmp")).unwrap();
        fs::create_dir_all(root.join("var/crash")).unwrap();
        fs::create_dir_all(root.join("var/cache/apt/archives")).unwrap();
        fs::create_dir_all(root.join("var/lib/systemd/coredump")).unwrap();
        fs::create_dir_all(root.join("var/lib/snapd/snaps")).unwrap();
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("usr/share/applications")).unwrap();
        fs::create_dir_all(root.join("dev/disk/by-label")).unwrap();
        fs::create_dir_all(proc.join("self")).unwrap();

        fs::write(home.join("Desktop/notes.txt"), b"precious user notes").unwrap();
        fs::write(root.join("etc/fstab"), b"# fake fstab\n").unwrap();
        fs::write(
            proc.join("self/mountinfo"),
            "21 1 0:21 / / rw,relatime - ext4 /dev/nvme0n1p2 rw\n\
             22 21 0:22 / /mnt/win rw - ntfs /dev/sda1 rw\n\
             23 21 0:23 / /mnt/smb rw - cifs //nas/share rw\n\
             24 21 0:24 / /snap/core/1 ro - squashfs /dev/loop0 ro\n",
        )
        .unwrap();

        Self {
            dir,
            home,
            root,
            proc,
        }
    }

    fn put_file(&self, path: &Path, size: usize) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, vec![b'a'; size]).unwrap();
    }

    fn set_mtime(&self, path: &Path, epoch_secs: i64) {
        let c = std::ffi::CString::new(path.to_string_lossy().as_bytes()).unwrap();
        let times = [
            libc::timespec {
                tv_sec: epoch_secs,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: epoch_secs,
                tv_nsec: 0,
            },
        ];
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0, "utimensat failed on {}", path.display());
    }

    fn ctx(&self, clean_env: bool, extra_env: &[(&str, &str)]) -> Ctx {
        let mut env = HashMap::new();
        env.insert("HOME".into(), self.home.to_string_lossy().into_owned());
        env.insert("NFUA_HARNESS".into(), "1".into());
        env.insert("NFUA_CLEANUP_UNAME".into(), "6.8.0-50-generic".into());
        if !clean_env {
            env.insert("NFUA_AGENT_READONLY".into(), "1".into());
        }
        for (k, v) in extra_env {
            env.insert((*k).to_string(), (*v).to_string());
        }

        let runner = Arc::new(|argv: &[String], _timeout: u64| -> (i32, String, String) {
            let cmd = argv.first().map(String::as_str).unwrap_or("");
            match cmd {
                "journalctl" => (
                    0,
                    "Archived and active journals take up 1.5G in the file system.\n".into(),
                    String::new(),
                ),
                "dpkg-query" => (
                    0,
                    concat!(
                        "linux-image-6.8.0-50-generic\tinstall ok installed\t100000\n",
                        "linux-modules-6.8.0-50-generic\tinstall ok installed\t50000\n",
                        "linux-image-6.8.0-45-generic\tinstall ok installed\t100000\n",
                        "linux-image-6.8.0-40-generic\tinstall ok installed\t90000\n",
                        "linux-headers-6.8.0-40-generic\tinstall ok installed\t30000\n",
                        "linux-firmware\tinstall ok installed\t400000\n"
                    )
                    .into(),
                    String::new(),
                ),
                "snap" => (
                    0,
                    "Name Version Rev Tracking Publisher Notes\n\
                     core22 2026 112 latest/stable canonical -\n\
                     core22 2025 100 latest/stable canonical disabled\n"
                        .into(),
                    String::new(),
                ),
                "flatpak" => {
                    if argv.iter().any(|a| a == "--runtime") {
                        (
                            0,
                            "org.freedesktop.Platform/x86_64/23.08\t500.0 MB\n\
                             org.freedesktop.Platform/x86_64/24.08\t600.0 MB\n"
                                .into(),
                            String::new(),
                        )
                    } else {
                        (
                            0,
                            "org.freedesktop.Platform/x86_64/24.08\n".into(),
                            String::new(),
                        )
                    }
                }
                _ => (127, String::new(), format!("{cmd}: not installed")),
            }
        });

        Ctx {
            uid: unsafe { libc::getuid() },
            home: Some(self.home.to_string_lossy().into_owned()),
            root: self.root.to_string_lossy().into_owned(),
            proc: self.proc.to_string_lossy().into_owned(),
            fixed_now: Some(1_760_000_000.0),
            env,
            protect: Vec::new(),
            runner,
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn test_fmt_size_and_parse_size() {
    assert_eq!(fmt_size(0), "0 bytes");
    assert_eq!(fmt_size(1023), "1023 bytes");
    assert_eq!(fmt_size(1024), "1.00 KB");
    assert_eq!(fmt_size(640 * 1024), "640 KB");
    assert_eq!(fmt_size(1200 * 1024), "1.17 MB");
    assert_eq!(fmt_size(15 * 1024 * 1024), "15.0 MB");
    assert_eq!(fmt_size(1_213_486_160), "1.13 GB");

    assert_eq!(parse_size("500M"), Some(500 * 1024 * 1024));
    assert_eq!(parse_size("1.5G"), Some((1.5 * 1024.0 * 1024.0 * 1024.0) as u64));
    assert_eq!(parse_size("512K"), Some(512 * 1024));
    assert_eq!(parse_size("900B"), Some(900));
    assert_eq!(parse_size("none"), None);
}

#[test]
fn test_guard_rejects_hostile_roots_and_paths() {
    let sb = Sandbox::new("guard");
    let h = sb.home.to_string_lossy().into_owned();
    let r = sb.root.to_string_lossy().into_owned();
    let th = sb.home.join(".cache/thumbnails").to_string_lossy().into_owned();

    // Plant git repo inside .cache/yarn
    fs::create_dir_all(sb.home.join(".cache/yarn/.git")).unwrap();
    // Plant symlinked root to Desktop
    symlink(sb.home.join("Desktop"), sb.home.join(".cache/linked")).unwrap();

    let bad_roots = vec![
        "/".to_string(),
        h.clone(),
        format!("{h}/Desktop"),
        format!("{h}/Projects"),
        sb.dir.to_string_lossy().into_owned(),
        "relative/path".to_string(),
        format!("{th}/../.."),
        format!("{th}/"),
        format!("//{}", th.trim_start_matches('/')),
        format!("{h}/.cache/yarn"),
        format!("{h}/.cache/nothere"),
        format!("{h}/Desktop/notes.txt"),
        format!("{h}/.cache/linked"),
        r.clone(),
        format!("{r}/etc"),
        format!("{r}/var"),
    ];
    for bad in bad_roots {
        assert!(
            Fence::new(std::slice::from_ref(&bad), Some(&h), &[], &r).is_err(),
            "hostile root must be refused: {bad}"
        );
    }

    // Protected path refusal
    assert!(Fence::new(std::slice::from_ref(&th), Some(&h), &[format!("{h}/.cache")], &r).is_err());

    let fence = Fence::new(std::slice::from_ref(&th), Some(&h), &[], &r).expect("valid root");
    assert!(fence.allows(&format!("{th}/large/a.png")));
    assert!(!fence.allows(&format!("{h}/Desktop/notes.txt")));
    let bad_paths = vec![
        th.clone(),
        format!("{h}/Desktop/notes.txt"),
        format!("{th}/../../Desktop/notes.txt"),
        format!("{th}/large/../../x"),
        "large/a.png".to_string(),
        format!("{th}//large/a.png"),
        format!("{th}x/a.png"),
        format!("{th}/large/a.png\0"),
        "/etc/passwd".to_string(),
        format!("{r}/etc/fstab"),
    ];
    for bp in bad_paths {
        assert!(
            fence.remove_file::<fn(&libc::stat) -> bool>(&bp, None).is_err(),
            "hostile path must be refused: {bp}"
        );
    }
    assert!(sb.home.join("Desktop/notes.txt").is_file());
}

#[test]
fn test_guard_symlinks_swap_dirs_and_dev() {
    let sb = Sandbox::new("links");
    let h = sb.home.to_string_lossy().into_owned();
    let r = sb.root.to_string_lossy().into_owned();
    let th_path = sb.home.join(".cache/thumbnails");
    let th = th_path.to_string_lossy().into_owned();

    sb.put_file(&th_path.join("large/a.png"), 4096);
    symlink(sb.home.join("Desktop/notes.txt"), th_path.join("note-link")).unwrap();
    symlink(sb.home.join("Desktop"), th_path.join("to-desktop")).unwrap();
    symlink(th_path.join("large/a.png"), th_path.join("inner-link")).unwrap();

    let mut fence = Fence::new(std::slice::from_ref(&th), Some(&h), &[], &r).unwrap();

    // Links leading out refused
    assert!(fence
        .remove_file::<fn(&libc::stat) -> bool>(&format!("{th}/note-link"), None)
        .is_err());
    assert!(fs::symlink_metadata(th_path.join("note-link")).is_ok());
    assert!(fence
        .remove_file::<fn(&libc::stat) -> bool>(&format!("{th}/to-desktop/notes.txt"), None)
        .is_err());

    // Link staying inside root removed (target kept)
    assert!(fence
        .remove_file::<fn(&libc::stat) -> bool>(&format!("{th}/inner-link"), None)
        .is_ok());
    assert!(fs::symlink_metadata(th_path.join("inner-link")).is_err());
    assert!(th_path.join("large/a.png").is_file());

    // Swapped directory mid-way stops walk
    let sub = th_path.join("swap");
    sb.put_file(&sub.join("victim.txt"), 100);
    fs::rename(&sub, th_path.join("swap-moved")).unwrap();
    symlink(sb.home.join("Desktop"), &sub).unwrap();
    assert!(fence
        .remove_file::<fn(&libc::stat) -> bool>(&format!("{th}/swap/notes.txt"), None)
        .is_err());

    // Root dir itself cannot be removed; non-empty returns false; empty removed
    assert!(fence
        .remove_empty_dir::<fn(&libc::stat) -> bool>(&th, None)
        .is_err());
    assert!(!fence
        .remove_empty_dir::<fn(&libc::stat) -> bool>(&format!("{th}/large"), None)
        .unwrap());
    fs::create_dir_all(th_path.join("empty")).unwrap();
    assert!(fence
        .remove_empty_dir::<fn(&libc::stat) -> bool>(&format!("{th}/empty"), None)
        .unwrap());

    // Device mismatch refuses removal
    if let Some(d) = fence.dev.get_mut(&th) {
        *d = d.wrapping_add(9999);
    }
    assert!(fence
        .remove_file::<fn(&libc::stat) -> bool>(&format!("{th}/large/a.png"), None)
        .is_err());
    assert!(th_path.join("large/a.png").is_file());
    assert!(sb.home.join("Desktop/notes.txt").is_file());
}

#[test]
fn test_automation_gate_refuses_clean_and_sense_writes() {
    let sb = Sandbox::new("gate");
    sb.put_file(&sb.home.join(".cache/thumbnails/large/t.png"), 8192);

    for var in [
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_ANYTHING",
        "ANTIGRAVITY_AGENT",
        "AGY_TEST",
        "NFUA_AUTOMATION",
        "NFUA_AGENT_READONLY",
    ] {
        let ctx = sb.ctx(true, &[(var, "1")]);
        assert!(gate::refusal(Some(&ctx.env)).is_some(), "expected refusal for {var}");
        let err = categories::clean_run::<fn(&str, u64)>(
            &ctx,
            &["thumbnails".to_string()],
            &HashMap::new(),
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("automation session"), "unexpected error: {err}");
        let set_err = sense::save_setting(&ctx, "storage_sense", "true").unwrap_err();
        assert!(set_err.contains("automation session"));
        let rep = sense::run(&ctx, false, true);
        assert_eq!(rep.get("dry_run").and_then(Value::as_bool), Some(true));
    }
    assert!(sb.home.join(".cache/thumbnails/large/t.png").is_file());
}

#[test]
fn test_drives_parsing_and_unescape() {
    assert_eq!(drives::unescape("My\\040Drive\\x201"), "My Drive 1");
    let sb = Sandbox::new("drives");
    let ctx = sb.ctx(true, &[]);
    let ds = drives::drives(&ctx);
    assert_eq!(ds.len(), 1, "only ext4 / should be offered, not ntfs/cifs/squashfs");
    assert_eq!(ds[0].mount, "/");
    assert_eq!(ds[0].name, "System (/)");
}

#[test]
fn test_scan_plan_and_clean_in_sandbox() {
    let sb = Sandbox::new("scan_clean");
    let ctx = sb.ctx(true, &[]);
    let old_ts = (ctx.now() - 10.0 * DAY) as i64;
    let fresh_ts = (ctx.now() - 1.0 * DAY) as i64;

    // Seed sandbox files
    sb.put_file(&sb.home.join(".cache/thumbnails/large/thumb.png"), 16384);
    sb.put_file(&sb.home.join(".local/share/Trash/files/del.bin"), 8192);
    fs::write(
        sb.home.join(".local/share/Trash/info/del.bin.trashinfo"),
        "[Trash Info]\nPath=/home/user/del.bin\nDeletionDate=2025-09-01T10:00:00\n",
    )
    .unwrap();
    let old_tmp = sb.root.join("tmp/stale.tmp");
    let fresh_tmp = sb.root.join("tmp/fresh.tmp");
    let x11_tmp = sb.root.join("tmp/.X11-unix/X0");
    sb.put_file(&old_tmp, 4096);
    sb.put_file(&fresh_tmp, 4096);
    sb.put_file(&x11_tmp, 4096);
    sb.set_mtime(&old_tmp, old_ts);
    sb.set_mtime(&fresh_tmp, fresh_ts);
    sb.set_mtime(&x11_tmp, old_ts);

    let old_log = sb.home.join(".local/state/nfua/app.log.1");
    sb.put_file(&old_log, 4096);
    sb.set_mtime(&old_log, old_ts);

    // Browser running lock -> greyed out
    sb.put_file(&sb.home.join(".cache/google-chrome/Cache/c0"), 12288);
    fs::create_dir_all(sb.proc.join("4242")).unwrap();
    symlink("host-4242", sb.home.join(".config/google-chrome/SingletonLock")).unwrap();

    // System scan files
    sb.put_file(&sb.root.join("var/cache/apt/archives/pkg_1.deb"), 32768);
    sb.put_file(&sb.root.join("var/lib/snapd/snaps/core22_100.snap"), 65536);

    // 1. User scan
    let user_rep = categories::scan_run::<fn(usize, usize, &str)>(&ctx, Some("/"), false, None, None).unwrap();
    let ids: HashSet<&str> = user_rep.categories.iter().map(|c| c.id.as_str()).collect();
    assert!(ids.contains("thumbnails") && ids.contains("trash") && ids.contains("temp"));
    assert!(!ids.contains("apt"));

    let chrome = user_rep.categories.iter().find(|c| c.id == "browser-chrome").unwrap();
    assert!(!chrome.available, "running browser must be unavailable");
    assert!(chrome.reason.contains("is open"));
    assert!(chrome.name.starts_with("Web browser cache"), "no hardcoded brand name");

    // 2. System scan
    let sys_rep = categories::scan_run::<fn(usize, usize, &str)>(&ctx, Some("/"), true, None, None).unwrap();
    let kernels = sys_rep.categories.iter().find(|c| c.id == "kernels").unwrap();
    let krows = kernels.kernels();
    assert_eq!(krows.len(), 3);
    assert!(krows.iter().find(|k| k.version == "6.8.0-50").unwrap().blocked); // running
    assert!(krows.iter().find(|k| k.version == "6.8.0-45").unwrap().blocked); // fallback
    assert!(!krows.iter().find(|k| k.version == "6.8.0-40").unwrap().blocked); // removable
    assert_eq!(kernels.offered_kernels_size(), (90000 + 30000) * 1024);

    // 3. Plan with kernels & journal
    let mut opts = HashMap::new();
    opts.insert("journal".into(), json!({"vacuum_size": "100M"}));
    opts.insert(
        "kernels".into(),
        json!({"versions": ["6.8.0-40", "6.8.0-45", "6.8.0-50"]}),
    );
    let plan = categories::plan_run(
        &ctx,
        &["thumbnails".into(), "journal".into(), "kernels".into()],
        Some("/"),
        &opts,
    )
    .unwrap();
    assert_eq!(plan.get("deletes_nothing").and_then(Value::as_bool), Some(true));
    let kplan = plan["categories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == "kernels")
        .unwrap();
    assert_eq!(kplan["chosen"].as_array().unwrap().len(), 1);
    assert_eq!(kplan["chosen"][0]["version"], "6.8.0-40");
    assert_eq!(kplan["refused"], json!(["6.8.0-45", "6.8.0-50"]));

    // Invalid journal size refused
    let mut bad_opts = HashMap::new();
    bad_opts.insert("journal".into(), json!({"vacuum_size": "7K"}));
    assert!(categories::plan_run(&ctx, &["journal".into()], Some("/"), &bad_opts).is_err());

    // 4. Real clean in clean sandbox env
    let res = categories::clean_run::<fn(&str, u64)>(
        &ctx,
        &[
            "thumbnails".into(),
            "temp".into(),
            "shell-logs".into(),
            "browser-chrome".into(),
        ],
        &HashMap::new(),
        None,
        None,
    )
    .unwrap();
    assert!(!sb.home.join(".cache/thumbnails/large/thumb.png").exists());
    assert!(!old_tmp.exists(), "old temp file should be cleaned");
    assert!(fresh_tmp.exists(), "fresh temp file must stay");
    assert!(x11_tmp.exists(), ".X11-unix must stay");
    assert!(!old_log.exists(), "old shell log should be cleaned");
    // Running browser cache was skipped!
    assert!(sb.home.join(".cache/google-chrome/Cache/c0").exists());
    let br_res = res.iter().find(|r| r.id == "browser-chrome").unwrap();
    assert_eq!(br_res.skipped, vec!["browser-chrome"]);
    assert!(sb.home.join("Desktop/notes.txt").exists(), "decoy intact");
}

#[test]
fn test_xdg_desktop_cache_is_fenced_and_greyed() {
    let sb = Sandbox::new("xdg_fence");
    sb.put_file(&sb.home.join("Desktop/thumbnails/keep.png"), 4096);
    let desktop = sb.home.join("Desktop").to_string_lossy().into_owned();
    let ctx = sb.ctx(true, &[("XDG_CACHE_HOME", &desktop), ("XDG_DATA_HOME", "/")]);
    assert_eq!(ctx.data_home(), format!("{}/.local/share", sb.home.display()));
    let (_meta, scan) = categories::scan_one("thumbnails", &ctx);
    assert!(!scan.available);
    assert!(scan.reason.contains("visible folder"));
    let res = categories::clean_run::<fn(&str, u64)>(
        &ctx,
        &["thumbnails".into()],
        &HashMap::new(),
        None,
        None,
    )
    .unwrap();
    assert_eq!(res[0].files, 0);
    assert!(sb.home.join("Desktop/thumbnails/keep.png").exists());
}

#[test]
fn test_storage_sense_old_trash_and_settings() {
    let sb = Sandbox::new("sense");
    let ctx = sb.ctx(true, &[]);
    assert!(!sense::load_settings(&ctx).storage_sense);

    // Plant one old trash item (DeletionDate 40 days ago) and one recent (2 days ago)
    let files = sb.home.join(".local/share/Trash/files");
    let info = sb.home.join(".local/share/Trash/info");
    sb.put_file(&files.join("ancient.txt"), 4096);
    sb.put_file(&files.join("recent.txt"), 4096);
    // fixed_now = 1_760_000_000 (Oct 2025): 2025-08-01 is >60d old, 2025-10-08 is ~1d old
    fs::write(
        info.join("ancient.txt.trashinfo"),
        "[Trash Info]\nPath=/home/user/ancient.txt\nDeletionDate=2025-08-01T10:00:00\n",
    )
    .unwrap();
    fs::write(
        info.join("recent.txt.trashinfo"),
        "[Trash Info]\nPath=/home/user/recent.txt\nDeletionDate=2025-10-08T10:00:00\n",
    )
    .unwrap();

    // Dry-run plans ancient.txt only
    let dry = sense::run(&ctx, true, false);
    assert_eq!(dry["planned_items"], 1);
    assert!(files.join("ancient.txt").exists());

    // Toggle on and run
    let (cfg, _) = sense::save_setting(&ctx, "storage_sense", "true").unwrap();
    assert!(cfg.storage_sense);
    let ran = sense::run(&ctx, false, false);
    assert_eq!(ran["ran"], true);
    assert_eq!(ran["items_removed"], 1);
    assert!(!files.join("ancient.txt").exists());
    assert!(!info.join("ancient.txt.trashinfo").exists());
    assert!(files.join("recent.txt").exists());

    // Out-of-range settings rejected
    assert!(sense::save_setting(&ctx, "trash_days", "0").is_err());
    assert!(sense::save_setting(&ctx, "low_space_percent", "99").is_err());
}

#[test]
fn test_cli_arg_parsing() {
    let to_vec = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    let p = cli::parse_args(&to_vec(&["--scan", "--json", "--system", "--drive", "/"])).unwrap();
    assert_eq!(p.mode, CliMode::Scan);
    assert!(p.json && p.system && p.drive.as_deref() == Some("/"));

    let p2 = cli::parse_args(&to_vec(&[
        "--plan",
        "--only",
        "thumbnails,journal",
        "--journal",
        "100M",
        "--kernel",
        "6.8.0-40",
    ]))
    .unwrap();
    assert_eq!(p2.mode, CliMode::Plan);
    assert_eq!(p2.only.unwrap(), vec!["thumbnails", "journal"]);
    assert_eq!(p2.journal.as_deref(), Some("100M"));
    assert_eq!(p2.kernels, vec!["6.8.0-40"]);

    let p3 = cli::parse_args(&to_vec(&["--standalone", "--theme", "light", "--drive=/"])).unwrap();
    assert_eq!(p3.mode, CliMode::Gui);
    assert!(p3.standalone);
    assert_eq!(p3.theme_override.as_deref(), Some("light"));
    assert_eq!(p3.drive.as_deref(), Some("/"));

    assert_eq!(cli::parse_args(&to_vec(&["--scan", "--list"])).unwrap_err(), 2);
    assert_eq!(cli::parse_args(&to_vec(&["--bogus"])).unwrap_err(), 2);
}

#[test]
fn test_icons_and_theme_palettes() {
    let dark = Palette::for_mode(false, "#0078d7");
    let light = Palette::for_mode(true, "#0078d7");
    assert!(!dark.light);
    assert!(light.light);
    assert_eq!(dark.dialog, dark.tok.canvas);
    assert_eq!(dark.card, dark.tok.card);
    assert_eq!(light.dialog, (0xf5, 0xf6, 0xf9));
    assert_eq!(light.card, (0xff, 0xff, 0xff));
    assert_eq!(dark.tok.r_card, 12);
    assert_eq!(dark.tok.r_input, 10);
    assert_eq!(dark.tok.r_pill, 999);
    assert_ne!(dark.dialog, light.dialog);
    assert_ne!(dark.warn_text, dark.card);
    assert_ne!(light.warn_text, light.card);
    assert_eq!(dark.category_color("trash"), dark.danger);
    assert_eq!(dark.category_color("browser-chrome"), dark.accent);

    let mut cache = IconCache::new();
    let all = [
        CleanupIcon::App,
        CleanupIcon::Drive,
        CleanupIcon::Trash,
        CleanupIcon::Files,
        CleanupIcon::Pictures,
        CleanupIcon::Web,
        CleanupIcon::Crash,
        CleanupIcon::Code,
        CleanupIcon::Package,
        CleanupIcon::Shield,
        CleanupIcon::Programs,
        CleanupIcon::Snapshots,
        CleanupIcon::Warning,
    ];
    for ic in all {
        let pm = cache.get(ic, 32, dark.text);
        assert_eq!((pm.w, pm.h), (32, 32));
        assert!(pm.rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 0), "empty icon {ic:?}");
    }
}

#[test]
fn test_kernel_pkg_parsing_and_fallbacks() {
    assert_eq!(
        categories::parse_kernel_pkg_version("linux-image-6.8.0-40-generic").as_deref(),
        Some("6.8.0-40")
    );
    assert_eq!(
        categories::parse_kernel_pkg_version("linux-modules-nvidia-550-6.8.0-45-generic").as_deref(),
        Some("6.8.0-45")
    );
    assert_eq!(
        categories::parse_kernel_pkg_version("linux-firmware"),
        None
    );

    let imgs = vec![
        "6.8.0-30".to_string(),
        "6.8.0-40".to_string(),
        "6.8.0-50".to_string(),
    ];
    // Booted from 6.8.0-50 -> fallback is 6.8.0-40
    let fb = categories::kernel_fallbacks(&imgs, "6.8.0-50");
    assert_eq!(fb, HashSet::from(["6.8.0-40".to_string()]));
    // Booted from custom kernel -> newest two stay
    let fb2 = categories::kernel_fallbacks(&imgs, "6.12.0-custom");
    assert_eq!(
        fb2,
        HashSet::from(["6.8.0-50".to_string(), "6.8.0-40".to_string()])
    );
    assert!(guard::normal("/tmp/foo"));
    assert!(!guard::normal("/tmp/../foo"));
}

// ── Batch-2 manual QA regressions (Xvfb 4K / 200%) ─────────────────────────

#[test]
fn qa_return_key_does_nothing_without_selection() {
    // Enter with 0 ticked categories used to close the window silently while the
    // "Clean selected files" button was shown disabled.
    assert!(!crate::ui::return_key_cleans(0));
    assert!(crate::ui::return_key_cleans(1));
    assert!(crate::ui::return_key_cleans(9));
}

#[test]
fn qa_secondary_pill_label_weight_is_state_independent() {
    use nfua_common_rs::text::FontRole;
    assert_eq!(crate::ui::secondary_label_role(false), FontRole::UiRegular);
    assert_eq!(crate::ui::secondary_label_role(true), FontRole::UiBold);
}

#[test]
fn qa_system_files_pill_label_never_elided_when_pressed() {
    use crate::ui::{pill_text_room, s, secondary_label_role, FONT_SMALL_LPX};
    use nfua_common_rs::text::{FontRole, TextEngine};
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("no fonts available: skipped");
        return;
    };
    for scale in [1.0_f32, 1.25, 1.5, 2.0] {
        for label in ["Clean up system files", "System files"] {
            // Same sizing as the header pill in `render`.
            let w = text.measure_width(label, FONT_SMALL_LPX, scale, FontRole::UiRegular)
                + s(40.0, scale);
            let room = pill_text_room(w, true, FONT_SMALL_LPX, scale);
            let role = secondary_label_role(false);
            let shown = text.elide_right(label, room, FONT_SMALL_LPX, scale, role);
            assert_eq!(shown, label, "label elided at scale {scale}");
        }
    }
}

// --------------------------------------------------------------------------- Wave 2 Diamond regressions

#[test]
fn w2_runner_drains_output_larger_than_pipe_buffer() {
    // The old runner polled `try_wait` and only read the pipes after exit: a child
    // writing more than 64 KiB blocked forever and was killed at the timeout.
    let argv: Vec<String> = ["seq", "1", "200000"].iter().map(|s| (*s).to_string()).collect();
    let t0 = std::time::Instant::now();
    let (rc, out, _err) = crate::model::default_run(&argv, 20);
    assert_eq!(rc, 0);
    assert!(out.len() > 1_000_000, "full output captured: {} bytes", out.len());
    assert!(out.ends_with("200000\n"));
    assert!(t0.elapsed() < std::time::Duration::from_secs(15));
}

#[test]
fn w2_runner_timeout_kills_and_reaps_and_reports_missing_tools() {
    let argv: Vec<String> = ["sleep", "30"].iter().map(|s| (*s).to_string()).collect();
    let t0 = std::time::Instant::now();
    let (rc, _out, err) = crate::model::default_run(&argv, 1);
    assert_eq!(rc, 124, "timeout code");
    assert!(err.contains("no answer"));
    assert!(t0.elapsed() < std::time::Duration::from_secs(10));

    let missing: Vec<String> = vec!["nfua-cleanup-no-such-tool-xyz".to_string()];
    let (rc, _out, err) = crate::model::default_run(&missing, 5);
    assert_eq!(rc, 127);
    assert!(err.contains("not installed"));
    assert_eq!(crate::model::default_run(&[], 5).0, 127, "empty argv refused");

    // Non-UTF-8 output never panics (lossy decode).
    let argv: Vec<String> = ["printf", "\\377\\376ok"].iter().map(|s| (*s).to_string()).collect();
    let (rc, out, _) = crate::model::default_run(&argv, 5);
    assert_eq!(rc, 0);
    assert!(out.ends_with("ok"));
}

#[test]
fn w2_walk_skips_non_utf8_names_and_counts_truthfully() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let sb = Sandbox::new("nonutf8");
    let h = sb.home.to_string_lossy().into_owned();
    let r = sb.root.to_string_lossy().into_owned();
    let th_path = sb.home.join(".cache/thumbnails");
    sb.put_file(&th_path.join("normal/a.png"), 4096);
    let bad = th_path.join("normal").join(OsStr::from_bytes(b"bad-\xff-name.png"));
    fs::write(&bad, vec![0u8; 4096]).unwrap();
    let th = th_path.to_string_lossy().into_owned();

    // The walk never lists a name the Fence cannot address again.
    for (_top, dirs, files) in guard::walk(&th, None) {
        for n in dirs.iter().chain(files.iter()) {
            assert!(!n.contains('\u{FFFD}'), "lossy name leaked: {n}");
        }
    }

    let fence = Fence::new(std::slice::from_ref(&th), Some(&h), &[], &r).unwrap();
    let (_freed, count, _problems) = fence.remove_tree(&format!("{th}/normal")).unwrap();
    assert_eq!(count, 1, "only the addressable file is counted as removed");
    assert!(!th_path.join("normal/a.png").exists());
    assert!(fs::symlink_metadata(&bad).is_ok(), "non-UTF-8 file left untouched");
}

#[test]
fn w2_idle_wait_blocks_and_detects_hangup() {
    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    let (rd, wr) = (fds[0], fds[1]);

    // Nothing readable: the wait times out (no hang-up).
    let t0 = std::time::Instant::now();
    assert!(!crate::ui::wait_readable(rd, None, 50));
    assert!(t0.elapsed() >= std::time::Duration::from_millis(40));

    // Readable data wakes it at once, still no hang-up.
    assert_eq!(unsafe { libc::write(wr, b"x".as_ptr().cast(), 1) }, 1);
    assert!(!crate::ui::wait_readable(rd, Some(-1), 5_000));

    // Writer closed = POLLHUP: the main loop must stop instead of spinning.
    unsafe { libc::close(wr) };
    assert!(crate::ui::wait_readable(rd, None, 5_000));
    unsafe { libc::close(rd) };
}

#[test]
fn w2_storage_sense_exec_line_quoting_is_injection_safe() {
    use crate::sense::exec_quote;
    assert_eq!(exec_quote("/usr/bin/nfua-cleanup"), "/usr/bin/nfua-cleanup");
    assert_eq!(exec_quote("/opt/a b/x"), "\"/opt/a b/x\"");
    assert_eq!(exec_quote("/opt/100%/x"), "/opt/100%%/x", "no %-specifier expansion");
    assert_eq!(exec_quote("/opt/$HOME/x"), "/opt/$$HOME/x", "no variable expansion");
    assert_eq!(exec_quote("/opt/a\nExecStart=/bin/evil"), "\"/opt/a\\nExecStart=/bin/evil\"");
    assert_eq!(exec_quote("/opt/a;b"), "\"/opt/a;b\"");
    assert_eq!(exec_quote("/opt/q\"\\"), "\"/opt/q\\\"\\\\\"");
    assert_eq!(exec_quote(""), "\"\"");
    for hostile in ["a\nb", "x\ty", "p\rq"] {
        assert!(!exec_quote(hostile).contains(['\n', '\t', '\r']), "raw control char kept");
    }
}

#[test]
fn w6_bind_mount_in_mountinfo_is_never_walked_or_deleted() {
    let sb = Sandbox::new("bind_mount");
    let th_path = sb.home.join(".cache/thumbnails");
    let bind_dir = th_path.join("bind_docs");
    let bind_file = bind_dir.join("secret.txt");
    let safe_file = th_path.join("large/ok.png");
    sb.put_file(&bind_file, 2048);
    sb.put_file(&safe_file, 2048);

    // Record bind_docs as a same-FS mountpoint in <proc>/self/mountinfo
    let mut mi = fs::read_to_string(sb.proc.join("self/mountinfo")).unwrap();
    mi.push_str(&format!(
        "99 21 0:21 /home/user/Documents {} rw,relatime - ext4 /dev/nvme0n1p2 rw\n",
        bind_dir.display()
    ));
    fs::write(sb.proc.join("self/mountinfo"), mi).unwrap();

    let ctx = sb.ctx(true, &[]);
    let (_, scan) = categories::scan_one("thumbnails", &ctx);
    assert!(scan.items.iter().any(|p| p.ends_with("ok.png")));
    assert!(!scan.items.iter().any(|p| p.contains("bind_docs")));

    let res = categories::clean_run::<fn(&str, u64)>(
        &ctx,
        &["thumbnails".into()],
        &HashMap::new(),
        None,
        None,
    )
    .unwrap();
    assert!(bind_file.is_file(), "file inside bind mount must stay intact");
    assert!(!safe_file.exists(), "normal cache file should be cleaned");
    assert_eq!(res[0].files, 1);

    // Direct Fence removal of bind-mounted path must refuse
    let fence = ctx.fence(&[th_path.to_string_lossy().into_owned()], false).unwrap();
    assert!(fence
        .remove_file::<fn(&libc::stat) -> bool>(&bind_file.to_string_lossy(), None)
        .is_err());
    assert!(fence.remove_tree(&bind_dir.to_string_lossy()).is_err());
    assert!(bind_file.is_file());
}

#[test]
fn w6_config_protected_and_overlapping_xdg_ignored_and_unknown_home_refused() {
    let sb = Sandbox::new("xdg_overlap");
    let dot_config = sb.home.join(".config");
    let dot_local = sb.home.join(".local");
    let dot_share = sb.home.join(".local/share");
    sb.put_file(&dot_config.join("fontconfig/fonts.conf"), 1024);
    sb.put_file(&dot_share.join("nfua/keep.log"), 1024);

    // XDG_CACHE_HOME pointing at ~/.config or ~/.local must be ignored
    let ctx_cfg = sb.ctx(
        true,
        &[
            ("XDG_CACHE_HOME", &dot_config.to_string_lossy()),
            ("XDG_STATE_HOME", &dot_local.to_string_lossy()),
        ],
    );
    assert_eq!(
        ctx_cfg.cache_home(),
        format!("{}/.cache", sb.home.display())
    );
    assert_eq!(
        ctx_cfg.state_home(),
        format!("{}/.local/state", sb.home.display())
    );

    // Even direct Fence::fence protects ~/.config
    assert!(ctx_cfg
        .fence(&[dot_config.to_string_lossy().into_owned()], false)
        .is_err());
    assert!(dot_config.join("fontconfig/fonts.conf").is_file());
    assert!(dot_share.join("nfua/keep.log").is_file());

    // Unknown HOME refuses user categories
    let mut ctx_no_home = sb.ctx(true, &[]);
    ctx_no_home.home = None;
    let (_, scan) = categories::scan_one("thumbnails", &ctx_no_home);
    assert!(!scan.available);
    assert!(scan.reason.contains("home"));
    let res = categories::clean_run::<fn(&str, u64)>(
        &ctx_no_home,
        &["thumbnails".into(), "temp".into()],
        &HashMap::new(),
        None,
        None,
    )
    .unwrap();
    assert_eq!(res[0].files, 0);
    assert_eq!(res[1].files, 0);
    assert!(ctx_no_home
        .fence(&[sb.root.join("tmp").to_string_lossy().into_owned()], false)
        .is_err());
}

#[test]
fn test_kernel_rows_come_from_the_helpers_plan() {
    let plan = serde_json::json!({
        "running": "7.3.8-nfua2", "plan_id": "x",
        "kernels": [
            {"abi": "7.3.8-nfua2", "keep": true, "why": ["running", "newest-nfua"], "packages": ["linux-image-7.3.8-nfua2"], "bytes": 300},
            {"abi": "7.0.0-48-generic", "keep": true, "why": ["newest-signed-generic", "secure-boot-fallback"], "packages": ["linux-image-7.0.0-48-generic"], "bytes": 200},
            {"abi": "7.0.14-nfua2", "keep": false, "why": [], "packages": ["linux-image-7.0.14-nfua2", "linux-headers-7.0.14-nfua2"], "bytes": 100},
            {"abi": "7.0.0-30-generic", "keep": false, "why": [], "packages": [], "bytes": 0}
        ],
        "refuse": null
    });
    let r = categories::scan_from_plan(&plan);
    assert!(r.available);
    assert_eq!(r.items, vec!["7.0.14-nfua2 (2 packages)".to_string()]);
    assert_eq!(r.extra["offered"], 100);
    let rows = r.options["kernels"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "a kernel with nothing left to remove is not listed");
    assert_eq!(rows[0]["blocked"], true);
    assert_eq!(rows[0]["why"], "This is the kernel running now.");
    assert_eq!(rows[1]["blocked"], true);
    assert_eq!(rows[2]["blocked"], false);
    let refused = categories::scan_from_plan(&serde_json::json!({"refuse": {"code": "restore-pending", "text": "a restore is waiting"}}));
    assert!(!refused.available && refused.reason == "a restore is waiting");
}

#[test]
fn scale_change_updates_metrics_and_wiring() {
    use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
    let mut ws = WindowScale::detached(1, 2.0);
    for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
        let ch = ws
            .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
            .expect("scale change");
        assert!((ch.new - want).abs() < 1e-4);
        let min_w = (460.0 * ch.new).round() as u32;
        let min_h = (420.0 * ch.new).round() as u32;
        assert_eq!(min_w, (460.0 * want).round() as u32);
        assert_eq!(min_h, (420.0 * want).round() as u32);
    }
    let src = include_str!("ui.rs");
    assert!(src.contains("WindowScale::attach(conn, win.root, win.window, scale)"));
    assert!(src.contains("self.win_scale.on_event(conn, &ev)"));
}
