//! End-to-end checks of the `nfua-setup` binary (dry runs and validation only: nothing is written).

use std::process::{Command, Output};

fn bin() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-setup"));
    // belt and braces: the binary must refuse real writes under automation anyway
    c.env("NFUA_TEST", "1");
    c
}

fn fx(name: &str) -> String {
    format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn run(args: &[&str]) -> Output {
    bin().args(args).output().expect("run nfua-setup")
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn help_and_version() {
    let o = run(&["--help"]);
    assert!(o.status.success());
    assert!(out(&o).contains("--dry-run --unattended PLAN.json"));
    let o = run(&["--version"]);
    assert!(out(&o).starts_with("nfua-setup "));
    let o = run(&["--bogus"]);
    assert_eq!(o.status.code(), Some(2));
}

#[test]
fn plan_template_is_a_valid_plan() {
    let o = run(&["--plan-template"]);
    let p: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(p["mode"]["type"], "erase_disk");
    assert_eq!(p["region"]["kb_extra"], "ua");
}

#[test]
fn probe_json_from_file_roundtrips() {
    let o = run(&["--probe-json", "--probe", &fx("probe-live-uefi.json")]);
    assert!(o.status.success(), "{}", err(&o));
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["live_disk"], "/dev/sdb");
    assert_eq!(v["disks"][0]["partitions"][0]["is_esp"], true);
}

#[test]
fn validate_ok_and_refused() {
    let o = run(&["--validate", &fx("plan-replace-arena.json"), "--probe", &fx("probe-live-uefi.json")]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("Format /dev/nvme0n1p4"));
    assert!(out(&o).contains("kept, not formatted"));
    let o = run(&["--validate", &fx("plan-erase-live.json"), "--probe", &fx("probe-live-uefi.json")]);
    assert_eq!(o.status.code(), Some(1));
    let e = err(&o);
    for needle in ["live medium", "reserved", "Computer name", "password is empty"] {
        assert!(e.contains(needle), "missing {needle:?} in {e}");
    }
}

#[test]
fn dry_run_streams_json_events_to_100() {
    let o = run(&[
        "--dry-run",
        "--unattended",
        &fx("plan-replace-arena.json"),
        "--probe",
        &fx("probe-live-uefi.json"),
        "--events-json",
        "--print-commands",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    let text = out(&o);
    let events: Vec<serde_json::Value> =
        text.lines().filter(|l| l.starts_with('{')).map(|l| serde_json::from_str(l).unwrap()).collect();
    assert!(events.len() > 40, "only {} events", events.len());
    let mut last = -1.0;
    for e in &events {
        let p = e["percent"].as_f64().unwrap();
        assert!(p + 1e-3 >= last);
        last = p;
    }
    let end = events.last().unwrap();
    assert_eq!(end["done"], true);
    assert_eq!(end["percent"], 100.0);
    assert!(end["error"].is_null());
    assert!(events.iter().any(|e| e["speed_mbs"].is_number() && e["eta_secs"].is_number()));
    assert!(text.contains("grub-install --target=x86_64-efi --efi-directory=/boot/efi --bootloader-id=ubuntu"));
    assert!(text.contains("mkfs.btrfs -f -L 'NFUA OS' /dev/nvme0n1p4"));
    assert!(!text.contains("mkfs.vfat"), "the existing ESP is not formatted");
    assert!(!text.contains("test pass"), "the password never appears");
    assert!(text.contains("/etc/lightdm/lightdm.conf"));
}

#[test]
fn dry_run_human_output() {
    let o = run(&["--dry-run", "--unattended", &fx("plan-replace-arena.json"), "--probe", &fx("probe-live-uefi.json")]);
    assert!(o.status.success(), "{}", err(&o));
    let t = out(&o);
    assert!(t.starts_with("Dry run (nothing is written):"));
    assert!(t.contains("[12/12] 100.0%  Finishing: Dry run complete: nothing was written"));
}

#[test]
fn dry_run_refused_plan_fails() {
    let o = run(&["--dry-run", "--unattended", &fx("plan-erase-live.json"), "--probe", &fx("probe-live-uefi.json")]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("The plan was refused"));
    // the contract's failure line, on stdout
    assert!(out(&o).lines().any(|l| l.starts_with("nfua-setup: FAILED: ") && l.contains("live medium")), "{}", out(&o));
}

#[test]
fn version1_iso_plan_dry_run() {
    let o = run(&["--dry-run", "--unattended", &fx("plan-v1-iso.json"), "--probe", &fx("probe-live-uefi.json"), "--print-commands"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let t = out(&o);
    assert!(t.contains("Erase /dev/nvme0n1"), "{t}");
    assert!(t.contains("mkfs.btrfs"));
    assert!(t.contains("useradd") && t.contains("testu"));
    assert!(t.contains("/home/testu/.config/nfua/session/keyboard.json"));
    assert!(t.contains("would restart now"), "reboot: true is honoured (dry run: only said)");
    assert!(!t.contains("FAILED"));
    let o = run(&["--validate", &fx("plan-v1-iso.json"), "--probe", &fx("probe-live-uefi.json")]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("UEFI"), "the firmware mode comes from the probe");
}

#[test]
fn version1_iso_plan_unsupported_parts_fail_clearly() {
    let dir = std::env::temp_dir().join(format!("nfua-setup-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let base: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(fx("plan-v1-iso.json")).unwrap()).unwrap();
    for (key, val, needle) in [
        ("encryption", serde_json::json!({"passphrase": "x"}), "encryption"),
        ("swap", serde_json::json!("file"), "swap"),
        ("erase_disk", serde_json::json!(false), "erase_disk"),
        ("filesystem", serde_json::json!("xfs"), "xfs"),
    ] {
        let mut p = base.clone();
        p[key] = val;
        let f = dir.join(format!("{key}.json"));
        std::fs::write(&f, p.to_string()).unwrap();
        let o = run(&["--dry-run", "--unattended", f.to_str().unwrap(), "--probe", &fx("probe-live-uefi.json")]);
        assert_eq!(o.status.code(), Some(1), "{key}");
        assert!(out(&o).lines().any(|l| l.starts_with("nfua-setup: FAILED: ") && l.contains(needle)), "{key}: {}", out(&o));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn real_install_refuses_saved_probe_and_automation() {
    let o = run(&["--unattended", &fx("plan-replace-arena.json"), "--probe", &fx("probe-live-uefi.json")]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("--probe is for dry runs only"));
    let o = run(&["--dry-run"]);
    assert_eq!(o.status.code(), Some(2));
}

#[test]
fn screenshot_steps_render_every_page_offscreen() {
    let dir = std::env::temp_dir().join(format!("nfua-setup-shots-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // no display at all: the pages are drawn offscreen (never on a real screen)
    let o = bin()
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("GPUI_X11_SCALE_FACTOR")
        .env("NFUA_SCALE_FACTOR", "1")
        .args(["--demo-probe", &fx("probe-live-uefi.json"), "--dry-run", "--screenshot-steps", dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    for n in ["step1_welcome", "step2_region", "step3_disk", "step3_disk_shrink_luks", "step4_account", "step5_review", "step6_installing", "step6_done", "step6_failed"] {
        let f = dir.join(format!("{n}.png"));
        let b = std::fs::read(&f).unwrap_or_else(|e| panic!("{}: {e}", f.display()));
        assert_eq!(&b[1..4], b"PNG");
        // IHDR: width and height at bytes 16..24
        let w = u32::from_be_bytes(b[16..20].try_into().unwrap());
        let h = u32::from_be_bytes(b[20..24].try_into().unwrap());
        assert_eq!((w, h), (920, 640), "{n}: logical 920 x 640 at 100 %");
    }
    let _ = std::fs::remove_dir_all(&dir);
    // the demo is for dry runs only
    let o = run(&["--demo-probe", &fx("probe-live-uefi.json")]);
    assert_eq!(o.status.code(), Some(2));
    let o = run(&["--screenshot-steps", "/tmp/x"]);
    assert_eq!(o.status.code(), Some(2));
}

/// A fake sysfs / live folder / cmdline for `--check-nvidia-warning` (one NVIDIA VGA device, no driver).
fn nvidia_tree(tag: &str, nvidia_iso: bool, cmdline: &str) -> std::path::PathBuf {
    let t = std::env::temp_dir().join(format!("nfua-setup-cli-nv-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&t);
    let dev = t.join("sys/bus/pci/devices/0000:01:00.0");
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(dev.join("vendor"), "0x10de\n").unwrap();
    std::fs::write(dev.join("class"), "0x030000\n").unwrap();
    std::fs::create_dir_all(t.join("live")).unwrap();
    std::fs::write(t.join("live/remove-nvidia.list"), if nvidia_iso { "nvidia-driver-595-open\n" } else { "" }).unwrap();
    std::fs::write(t.join("cmdline"), cmdline).unwrap();
    t
}

fn nv_run(t: &std::path::Path, args: &[&str]) -> Output {
    bin()
        .args(args)
        .env("NFUA_INSTALL_SYS", t.join("sys"))
        .env("NFUA_INSTALL_LIVE", t.join("live"))
        .env("NFUA_INSTALL_CMDLINE", t.join("cmdline"))
        .env_remove("DISPLAY")
        .output()
        .expect("run nfua-setup")
}

#[test]
fn check_nvidia_warning_decision() {
    let normal = "BOOT_IMAGE=/casper/vmlinuz boot=casper quiet splash ---\n";
    // NVIDIA ISO, unbound GPU: the notice (dry run prints it; no display = exit 4)
    let t = nvidia_tree("nv", true, normal);
    let o = nv_run(&t, &["--check-nvidia-warning", "--dry-run"]);
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
    let s = out(&o);
    assert!(s.starts_with("nvidia-warning: show\n"), "{s}");
    assert!(s.contains("device: 0000:01:00.0 (no driver)"), "{s}");
    assert!(s.contains("Secure Boot") && s.contains("MOK") && s.contains("GTX 10-series"), "{s}");
    let o = nv_run(&t, &["--check-nvidia-warning"]);
    assert_eq!(o.status.code(), Some(4), "{}", err(&o));
    // the generic warning carries the notice along
    let o = nv_run(&t, &["--warning", "Shared EFI", "Text here", "--dry-run"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(out(&o).contains("title: Shared EFI\nText here\nnote: NVIDIA graphics driver"), "{}", out(&o));
    let _ = std::fs::remove_dir_all(&t);
    // standard ISO, and nfua.freegpu: nothing, exit 0 even without a display
    for (tag, iso, cmd) in [("std", false, normal), ("free", true, "boot=casper nfua.freegpu quiet\n")] {
        let t = nvidia_tree(tag, iso, cmd);
        for args in [&["--check-nvidia-warning", "--dry-run"][..], &["--check-nvidia-warning"][..]] {
            let o = nv_run(&t, args);
            assert_eq!(o.status.code(), Some(0), "{tag} {args:?} {}", err(&o));
        }
        assert_eq!(out(&nv_run(&t, &["--check-nvidia-warning", "--dry-run"])), "nvidia-warning: none\n");
        let _ = std::fs::remove_dir_all(&t);
    }
}

#[test]
fn warning_window_without_display_and_usage() {
    let t = nvidia_tree("w", false, "boot=casper\n");
    let o = nv_run(&t, &["--warning", "Title", "Text"]);
    assert_eq!(o.status.code(), Some(4), "no display: the caller falls back");
    assert_eq!(nv_run(&t, &["--warning", "Title"]).status.code(), Some(2));
    assert_eq!(nv_run(&t, &["--warning", "T", "X", "--check-nvidia-warning"]).status.code(), Some(2));
    assert_eq!(nv_run(&t, &["--screenshot", "x.png"]).status.code(), Some(2));
    let png = t.join("warn.png");
    let o = nv_run(&t, &["--warning", "Title", "Text", "--screenshot", png.to_str().unwrap()]);
    if o.status.success() {
        assert!(std::fs::metadata(&png).is_ok_and(|m| m.len() > 0));
    } else {
        assert!(err(&o).contains("no fonts"), "{}", err(&o));
    }
    let _ = std::fs::remove_dir_all(&t);
}

#[test]
fn cli_shrink_and_luks2_dry_run_and_validation() {
    let dir = std::env::temp_dir().join(format!("nfua-setup-cli-v2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut base: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(fx("plan-replace-arena.json")).unwrap()).unwrap();

    // 1. Valid EraseDisk + encrypt_luks2: creates 512M ESP + 1024M unencrypted ext4 /boot + LUKS2 root,
    //    writes /etc/crypttab + KEYMAP=y, and NEVER writes GRUB_ENABLE_CRYPTODISK (60-nfua-luks.cfg).
    let mut luks_erase = base.clone();
    luks_erase["mode"] = serde_json::json!({
        "type": "erase_disk",
        "disk": "/dev/nvme0n1"
    });
    luks_erase["encrypt_luks2"] = serde_json::json!(true);
    luks_erase["luks_passphrase"] = serde_json::json!("Nfua#V2Secure2026");
    let luks_path = dir.join("plan-erase-luks.json");
    std::fs::write(&luks_path, luks_erase.to_string()).unwrap();

    let o = run(&["--validate", luks_path.to_str().unwrap(), "--probe", &fx("probe-live-uefi.json")]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let val_out = out(&o);
    assert!(val_out.contains("1024 MiB ext4 /boot"), "{val_out}");
    assert!(val_out.contains("LUKS2"), "{val_out}");

    let o = run(&[
        "--dry-run",
        "--unattended",
        luks_path.to_str().unwrap(),
        "--probe",
        &fx("probe-live-uefi.json"),
        "--print-commands",
    ]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let text = out(&o);
    assert!(text.contains("mkfs.ext4 -F -q -L 'NFUA BOOT' /dev/nvme0n1p2"), "{text}");
    assert!(text.contains("cryptsetup luksFormat --type luks2 --cipher aes-xts-plain64 --key-size 512 --hash sha512 --pbkdf argon2id --batch-mode --key-file - /dev/nvme0n1p3"), "{text}");
    assert!(text.contains("cryptsetup open --key-file - /dev/nvme0n1p3 cryptroot"), "{text}");
    assert!(text.contains("update-initramfs -u -k all"), "{text}");
    assert!(text.contains("/etc/crypttab"), "{text}");
    assert!(text.contains("/etc/initramfs-tools/initramfs.conf"), "{text}");
    assert!(!text.contains("60-nfua-luks.cfg"), "separate unencrypted /boot must not write 60-nfua-luks.cfg");
    assert!(!text.contains("Nfua#V2Secure2026"), "passphrase must never appear in stdout");

    // 2. Dual-boot shrink_and_install_along (without LUKS2): passes validation and runs safe pre-checks
    base["mode"] = serde_json::json!({
        "type": "shrink_and_install_along",
        "source_part": "/dev/nvme0n1p3",
        "efi_part": "/dev/nvme0n1p1",
        "new_existing_bytes": 322122547200u64, // 300 GiB
        "nfua_alloc_bytes": 214748364800u64    // 200 GiB
    });
    let shrink_path = dir.join("plan-shrink.json");
    std::fs::write(&shrink_path, base.to_string()).unwrap();

    let o = run(&["--validate", shrink_path.to_str().unwrap(), "--probe", &fx("probe-live-uefi.json")]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    assert!(out(&o).contains("Shrink /dev/nvme0n1p3"));

    let o = run(&[
        "--dry-run",
        "--unattended",
        shrink_path.to_str().unwrap(),
        "--probe",
        &fx("probe-live-uefi.json"),
        "--print-commands",
    ]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let shrink_text = out(&o);
    assert!(shrink_text.contains("sfdisk --no-act --no-reread /dev/nvme0n1"), "{shrink_text}");
    assert!(shrink_text.contains("ntfsinfo -m /dev/nvme0n1p3"), "{shrink_text}");
    assert!(shrink_text.contains("ntfsresize --no-action --no-progress-bar --size 307200Mi /dev/nvme0n1p3"), "{shrink_text}");
    assert!(shrink_text.contains("ntfsresize --force --size 307200Mi /dev/nvme0n1p3"), "{shrink_text}");
    assert!(shrink_text.contains("sfdisk --no-reread /dev/nvme0n1"), "{shrink_text}");

    // 3. Combining shrink_and_install_along + encrypt_luks2 must be refused clearly (no separate /boot)
    let mut shrink_luks = base.clone();
    shrink_luks["encrypt_luks2"] = serde_json::json!(true);
    shrink_luks["luks_passphrase"] = serde_json::json!("Nfua#V2Secure2026");
    let shrink_luks_path = dir.join("plan-shrink-luks.json");
    std::fs::write(&shrink_luks_path, shrink_luks.to_string()).unwrap();
    let o = run(&["--validate", shrink_luks_path.to_str().unwrap(), "--probe", &fx("probe-live-uefi.json")]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("Erase disk mode"), "{}", err(&o));

    // 4. Short (< 8 chars) and non-ASCII passphrases must be rejected cleanly
    for (tag, pass, needle) in [
        ("short", "short", "8 characters"),
        ("cyrillic", "Пароль#2026", "ASCII"),
    ] {
        let mut bad = luks_erase.clone();
        bad["luks_passphrase"] = serde_json::json!(pass);
        let bad_path = dir.join(format!("plan-{tag}-luks.json"));
        std::fs::write(&bad_path, bad.to_string()).unwrap();
        let o = run(&["--validate", bad_path.to_str().unwrap(), "--probe", &fx("probe-live-uefi.json")]);
        assert_eq!(o.status.code(), Some(1));
        assert!(err(&o).contains(needle), "{tag}: {}", err(&o));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn events_json_stdout_is_strictly_json_on_success_reboot_and_failure() {
    // 1. Reboot plan with --events-json (no --print-commands): EVERY stdout line must parse as JSON
    let o = run(&[
        "--dry-run",
        "--unattended",
        &fx("plan-v1-iso.json"),
        "--probe",
        &fx("probe-live-uefi.json"),
        "--events-json",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    let stdout = out(&o);
    assert!(!stdout.trim().is_empty());
    for line in stdout.lines() {
        serde_json::from_str::<serde_json::Value>(line)
            .unwrap_or_else(|e| panic!("non-JSON line on stdout in --events-json mode: {line:?}: {e}"));
    }
    assert!(err(&o).contains("would restart now"), "reboot note should route to stderr in --events-json mode");

    // 2. Refused plan with --events-json: EVERY stdout line must still parse as JSON (FAILED goes to stderr)
    let o_fail = run(&[
        "--dry-run",
        "--unattended",
        &fx("plan-erase-live.json"),
        "--probe",
        &fx("probe-live-uefi.json"),
        "--events-json",
    ]);
    assert_eq!(o_fail.status.code(), Some(1));
    for line in out(&o_fail).lines() {
        serde_json::from_str::<serde_json::Value>(line)
            .unwrap_or_else(|e| panic!("non-JSON line on stdout after failure in --events-json mode: {line:?}: {e}"));
    }
    assert!(err(&o_fail).contains("nfua-setup: FAILED:"));
}

#[test]
fn validate_checks_the_system_image_before_any_disk_is_touched() {
    let dir = std::env::temp_dir().join(format!("nfua-setup-cli-sqfs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let base: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(fx("plan-replace-arena.json")).unwrap()).unwrap();
    let with_image = |name: &str, image: &str| {
        let mut p = base.clone();
        p["squashfs_path"] = serde_json::json!(image);
        let f = dir.join(name);
        std::fs::write(&f, p.to_string()).unwrap();
        f
    };

    // A plausible squashfs 4.0 image (xz, 128 KiB blocks) is accepted.
    let mut sb = vec![0u8; 8192];
    sb[0..4].copy_from_slice(b"hsqs");
    sb[4..8].copy_from_slice(&10u32.to_le_bytes());
    sb[12..16].copy_from_slice(&(128u32 << 10).to_le_bytes());
    sb[20..22].copy_from_slice(&4u16.to_le_bytes());
    sb[22..24].copy_from_slice(&17u16.to_le_bytes());
    sb[28..30].copy_from_slice(&4u16.to_le_bytes());
    sb[40..48].copy_from_slice(&8192u64.to_le_bytes());
    let image = dir.join("filesystem.squashfs");
    std::fs::write(&image, &sb).unwrap();
    let f = with_image("good.json", image.to_str().unwrap());
    let o = run(&["--validate", f.to_str().unwrap(), "--probe", &fx("probe-live-uefi.json")]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));

    // /etc/passwd, a folder, a missing file and a cut-short image are refused.
    let short = dir.join("short.squashfs");
    std::fs::write(&short, &sb[..4096]).unwrap();
    for (name, img, needle) in [
        ("passwd.json", "/etc/passwd", "/etc/passwd is not a usable system image"),
        ("dir.json", "/etc", "not a regular file"),
        ("missing.json", "/nonexistent/nfua/filesystem.squashfs", "not found"),
        ("short.json", short.to_str().unwrap(), "cut short"),
    ] {
        let f = with_image(name, img);
        let o = run(&["--validate", f.to_str().unwrap(), "--probe", &fx("probe-live-uefi.json")]);
        assert_eq!(o.status.code(), Some(1), "{img}: {}", out(&o));
        assert!(err(&o).contains(needle), "{img}: {}", err(&o));
        // The dry run stops at the plan check, so no partitioning command is ever listed.
        let o = run(&["--dry-run", "--unattended", f.to_str().unwrap(), "--probe", &fx("probe-live-uefi.json"), "--print-commands"]);
        assert_eq!(o.status.code(), Some(1), "{img}");
        assert!(!out(&o).contains("wipefs") && !out(&o).contains("sfdisk") && !out(&o).contains("mkfs"), "{img}: {}", out(&o));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
