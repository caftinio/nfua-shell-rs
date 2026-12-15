//! End-to-end CLI, engine, IPC, and live X11 interactive GUI tests for `nfua-import-rs`.
//!
//! Safety invariants:
//! - Strictly fenced to temp directories (`NFUA_IMPORT_FENCE` + isolated `HOME`, `XDG_*`).
//! - Never touches real user profiles, real `gio`, real `~/.config`, or `DISPLAY=:0`.
//! - Live X11 tests run exclusively on private `Xvfb :530..:534` with `prlimit --core=1:1`
//!   and guaranteed RAII `Drop` cleanup.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nfua-import-rs"))
}

struct Sandbox {
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    state: PathBuf,
    runtime: PathBuf,
    gvfs: PathBuf,
    pictures: PathBuf,
    videos: PathBuf,
    card: PathBuf,
    gio_cmd: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "nfua-rust-lab-import-it-{}-{}-{}",
            tag,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let home = root.join("home");
        let cfg = home.join(".config");
        let state = home.join(".local/state");
        let runtime = root.join("run");
        let gvfs = root.join("gvfs");
        let pictures = home.join("Pictures");
        let videos = home.join("Videos");
        let card = root.join("card");
        for d in [
            &home,
            &cfg,
            &state,
            &runtime,
            &gvfs,
            &pictures,
            &videos,
            &card.join("DCIM/100MEDIA"),
            &cfg.join("nfua/shell"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

        let gio_cmd = root.join("fake-gio.py");
        fs::write(&gio_cmd, FAKE_GIO_SCRIPT).unwrap();
        fs::set_permissions(&gio_cmd, fs::Permissions::from_mode(0o755)).unwrap();

        let sb = Self {
            root,
            home,
            cfg,
            state,
            runtime,
            gvfs,
            pictures,
            videos,
            card,
            gio_cmd,
        };
        sb.populate_default_world();
        sb
    }

    fn populate_default_world(&self) {
        let vols = serde_json::json!([
            {
                "name": "Pixel 7",
                "monitor": "MTP",
                "activation_root": "mtp://Google_Pixel_7_ABC/",
                "uri": "mtp://Google_Pixel_7_ABC/",
                "mounted": true
            },
            {
                "name": "Documents on Alice's Phone",
                "monitor": "Afc",
                "activation_root": "afc://00008110-0011223344556677:3/",
                "uri": "afc://00008110-0011223344556677:3/",
                "mounted": true,
                "locked": 0
            },
            {
                "name": "iPhone",
                "monitor": "GPhoto2",
                "activation_root": "gphoto2://Apple_Inc._iPhone_000081100011223344556677/",
                "uri": "gphoto2://Apple_Inc._iPhone_000081100011223344556677/",
                "mounted": false
            },
            {
                "name": "Canon EOS R6",
                "monitor": "GPhoto2",
                "activation_root": "gphoto2://Canon_EOS_R6/",
                "uri": "gphoto2://Canon_EOS_R6/",
                "mounted": true
            },
            {
                "name": "CARD",
                "monitor": "UDisks2",
                "uri": format!("file://{}", self.card.to_string_lossy()),
                "mounted": true,
                "uuid": "CARD-UUID-99"
            }
        ]);
        fs::write(
            self.gvfs.join("volumes.json"),
            serde_json::to_string_pretty(&vols).unwrap(),
        )
        .unwrap();

        // Populate Pixel 7 tree (5 items across 3 date groups at 4h gap)
        let cam = self
            .gvfs
            .join("tree/mtp/Google_Pixel_7_ABC/Internal shared storage/DCIM/Camera");
        let scr = self
            .gvfs
            .join("tree/mtp/Google_Pixel_7_ABC/Internal shared storage/Pictures/Screenshots");
        fs::create_dir_all(&cam).unwrap();
        fs::create_dir_all(&scr).unwrap();

        // Write distinct tiny PNG bytes so each photo has a unique SHA-256 hash
        fs::write(scr.join("Screenshot_20261106_090000.png"), make_tiny_png(64, 48, 1)).unwrap();
        fs::write(cam.join("PXL_20261105_180000.jpg"), make_tiny_png(64, 48, 2)).unwrap();
        fs::write(cam.join("PXL_20261101_120000000.mp4"), b"FAKE_MP4_VIDEO_DATA_001").unwrap();
        fs::write(cam.join("PXL_20261101_102000000.jpg"), make_tiny_png(64, 48, 3)).unwrap();
        fs::write(cam.join("PXL_20261101_101500123.jpg"), make_tiny_png(64, 48, 4)).unwrap();

        // Populate AFC phone tree
        let afc_dcim = self
            .gvfs
            .join("tree/afc/00008110-0011223344556677/DCIM/100APPLE");
        fs::create_dir_all(&afc_dcim).unwrap();
        fs::write(afc_dcim.join("IMG_20261020_150000.JPG"), make_tiny_png(64, 48, 5)).unwrap();

        // Populate SD card
        fs::write(
            self.card.join("DCIM/100MEDIA/DSC_20261015_120000.JPG"),
            b"CARD_JPEG_CONTENT_UNIQUE_777",
        )
        .unwrap();
    }

    fn set_afc_locked(&self, count: u32) {
        let p = self.gvfs.join("volumes.json");
        let mut vols: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        if let Some(arr) = vols.as_array_mut() {
            for v in arr {
                if v.get("monitor").and_then(Value::as_str) == Some("Afc") {
                    v["locked"] = serde_json::json!(count);
                }
            }
        }
        fs::write(&p, serde_json::to_string_pretty(&vols).unwrap()).unwrap();
    }

    fn set_flags(&self, flags: Value) {
        fs::write(
            self.gvfs.join("flags.json"),
            serde_json::to_string_pretty(&flags).unwrap(),
        )
        .unwrap();
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(bin_path());
        c.env_clear();
        c.env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()));
        c.env("HOME", &self.home);
        c.env("XDG_CONFIG_HOME", &self.cfg);
        c.env("XDG_STATE_HOME", &self.state);
        c.env("XDG_RUNTIME_DIR", &self.runtime);
        c.env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c.env("NFUA_IMPORT_TEST", "1");
        c.env("NFUA_IMPORT_FENCE", &self.root);
        c.env("NFUA_IMPORT_GIO", &self.gio_cmd);
        c.env("FAKE_GVFS", &self.gvfs);
        nfua_common_rs::test_env::command_with_scale(&mut c, "2");
        c.env("NFUA_SHELL_THEME", "dark");
        c.env("NFUA_SHELL_FONT_SMOOTHING", "off");
        c
    }

    fn run_args(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn make_tiny_png(w: u32, h: u32, seed: u8) -> Vec<u8> {
    let mut img = image::RgbaImage::new(w, h);
    for (x, y, px) in img.enumerate_pixels_mut() {
        let r: u8 = if y > h * 2 / 3 { 46 } else { 58 };
        let g = if y > h * 2 / 3 { 139 } else { 123 };
        let b = if y > h * 2 / 3 { 87 } else { 213 };
        *px = image::Rgba([r.wrapping_add(seed).wrapping_add((x & 3) as u8), g, b, 255]);
    }
    let mut out = Vec::new();
    let mut cur = std::io::Cursor::new(&mut out);
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut cur, image::ImageFormat::Png)
        .unwrap();
    out
}

struct XvfbGuard {
    disp: String,
    child: Child,
}

impl XvfbGuard {
    fn start() -> Option<Self> {
        for d in 530..=534 {
            let lock = format!("/tmp/.X{d}-lock");
            let sock = format!("/tmp/.X11-unix/X{d}");
            if Path::new(&lock).exists() || Path::new(&sock).exists() {
                continue;
            }
            let Ok(mut ch) = Command::new("prlimit")
                .args([
                    "--core=1:1",
                    "Xvfb",
                    &format!(":{d}"),
                    "-screen",
                    "0",
                    "3840x2160x24",
                    "-noreset",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            let dl = Instant::now() + Duration::from_secs(3);
            let mut ok = false;
            while Instant::now() < dl {
                if Path::new(&sock).exists() {
                    ok = true;
                    break;
                }
                if ch.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if ok {
                return Some(Self {
                    disp: format!(":{d}"),
                    child: ch,
                });
            }
            let _ = ch.kill();
            let _ = ch.wait();
        }
        None
    }
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        stop_child(&mut self.child);
    }
}

/// SIGTERM first (Xvfb then removes its lock and socket), SIGKILL only if it lingers.
fn stop_child(ch: &mut Child) {
    if ch.try_wait().ok().flatten().is_none() {
        // SAFETY: our own child's PID, still unreaped, so it cannot have been reused.
        unsafe {
            libc::kill(ch.id() as libc::pid_t, libc::SIGTERM);
        }
        let dl = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < dl && ch.try_wait().ok().flatten().is_none() {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
    let _ = ch.kill();
    let _ = ch.wait();
}

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut ch) = self.0.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
    }
}

#[test]
fn test_cli_hooks_and_list_contract() {
    let sb = Sandbox::new("cli");

    let h = sb.run_args(&["--help"]);
    assert!(h.status.success());
    assert!(String::from_utf8_lossy(&h.stdout).contains("Import photos and videos"));

    let v = sb.run_args(&["--version"]);
    assert!(v.status.success());
    assert_eq!(String::from_utf8_lossy(&v.stdout).trim(), "nfua-import 0.1.0");

    let k = sb.run_args(&["--keys"]);
    assert!(k.status.success());
    assert!(String::from_utf8_lossy(&k.stdout).contains("`gap_hours`"));

    let kj = sb.run_args(&["--keys", "--json"]);
    assert!(kj.status.success());
    let kj_val: Value = serde_json::from_slice(&kj.stdout).unwrap();
    assert!(kj_val.get("pattern").is_some());
    assert!(kj_val.get("delete_after").is_some());

    // --list without --json must fail with rc 2
    let bad_list = sb.run_args(&["--list"]);
    assert_eq!(bad_list.status.code(), Some(2));

    // --list --json returns 4 merged devices (AFC + PTP merged into 1 phone!)
    let lst = sb.run_args(&["--list", "--json"]);
    assert!(lst.status.success(), "stderr: {}", String::from_utf8_lossy(&lst.stderr));
    let lv: Value = serde_json::from_slice(&lst.stdout).unwrap();
    let devs = lv["devices"].as_array().unwrap();
    assert_eq!(devs.len(), 4, "expected 4 merged devices, got: {devs:?}");
    assert!(devs.iter().any(|d| d["id"] == "mtp:Google_Pixel_7_ABC"));
    assert!(devs.iter().any(|d| d["id"] == "afc:00008110-0011223344556677" && d["name"] == "Alice's Phone"));
    assert!(devs.iter().any(|d| d["id"] == "gphoto2:Canon_EOS_R6"));
    assert!(devs.iter().any(|d| d["id"] == "uuid:CARD-UUID-99"));

    // --get and --set roundtrip + validation
    let g1 = sb.run_args(&["--get", "gap_hours"]);
    assert!(g1.status.success());
    let g1_val: f64 = String::from_utf8_lossy(&g1.stdout).trim().parse().unwrap();
    assert!((g1_val - 4.0).abs() < 1e-6);

    let s1 = sb.run_args(&["--set", "gap_hours=5", "pattern=YYYY/YYYY-MM-DD Name"]);
    assert!(s1.status.success(), "stderr: {}", String::from_utf8_lossy(&s1.stderr));

    let g2 = sb.run_args(&["--get", "gap_hours"]);
    let g2_val: f64 = String::from_utf8_lossy(&g2.stdout).trim().parse().unwrap();
    assert!((g2_val - 5.0).abs() < 1e-6);

    let bad_set = sb.run_args(&["--set", "pattern=../escape"]);
    assert!(!bad_set.status.success());

    let st = sb.run_args(&["--status"]);
    assert!(st.status.success());
    let stv: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(stv["running"], false);
    assert_eq!(stv["visible"], false);
    assert!((stv["settings"]["gap_hours"].as_f64().unwrap() - 5.0).abs() < 1e-6);
}

#[test]
fn test_cli_plan_import_dedup_locked_and_verified_delete() {
    let sb = Sandbox::new("import");

    // Plan on MTP phone -> 5 items, 3 groups at default 4h gap
    let pl = sb.run_args(&["--plan", "--device", "mtp:Google_Pixel_7_ABC"]);
    assert!(pl.status.success(), "stderr: {}", String::from_utf8_lossy(&pl.stderr));
    let pv: Value = serde_json::from_slice(&pl.stdout).unwrap();
    assert_eq!(pv["done"], true);
    assert_eq!(pv["items"], 5);
    assert_eq!(pv["new"], 5);
    assert_eq!(pv["selected"], 5);
    assert_eq!(pv["groups"].as_array().unwrap().len(), 3);

    // Locked AFC phone returns locked: true
    sb.set_afc_locked(2);
    let pl_lock = sb.run_args(&["--plan", "--device", "afc:00008110-0011223344556677"]);
    assert!(!pl_lock.status.success());
    let lv: Value = serde_json::from_slice(&pl_lock.stdout).unwrap();
    assert_eq!(lv["locked"], true);
    assert_eq!(lv["why"], "Unlock your phone and tap Trust");

    // Import without --yes refused
    let no_yes = sb.run_args(&["--import", "--device", "mtp:Google_Pixel_7_ABC"]);
    assert!(!no_yes.status.success());

    // Import under automation gate refused
    let gated = sb
        .cmd()
        .env("NFUA_AUTOMATION", "1")
        .args(["--import", "--device", "mtp:Google_Pixel_7_ABC", "--yes"])
        .output()
        .unwrap();
    assert!(!gated.status.success());

    // Import group 1 only (Nov 6 screenshot)
    let imp1 = sb.run_args(&[
        "--import",
        "--device",
        "mtp:Google_Pixel_7_ABC",
        "--group",
        "1",
        "--yes",
    ]);
    assert!(imp1.status.success(), "stdout: {}", String::from_utf8_lossy(&imp1.stdout));
    let r1: Value = serde_json::from_slice(&imp1.stdout).unwrap();
    assert_eq!(r1["done"], true);
    assert_eq!(r1["imported"], 1);
    assert!(sb.pictures.join("2026-11-06/Screenshot_20261106_090000.png").is_file());

    // Next plan has only 4 new items
    let pl2 = sb.run_args(&["--plan", "--device", "mtp:Google_Pixel_7_ABC"]);
    let pv2: Value = serde_json::from_slice(&pl2.stdout).unwrap();
    assert_eq!(pv2["new"], 4);

    // Import remaining 4 with read-back mismatch on one file + --delete -> mismatched file kept on device!
    sb.set_flags(serde_json::json!({
        "differ": ["Internal shared storage/DCIM/Camera/PXL_20261105_180000.jpg"]
    }));
    let imp2 = sb.run_args(&[
        "--import",
        "--device",
        "mtp:Google_Pixel_7_ABC",
        "--delete",
        "--yes",
    ]);
    assert!(imp2.status.success(), "stdout: {}", String::from_utf8_lossy(&imp2.stdout));
    let r2: Value = serde_json::from_slice(&imp2.stdout).unwrap();
    assert_eq!(r2["imported"], 4);
    assert_eq!(r2["deleted"], 3);
    assert_eq!(r2["kept_on_device"], 1);
    assert!(sb.videos.join("2026-11-01/PXL_20261101_120000000.mp4").is_file());
    assert!(
        sb.gvfs
            .join("tree/mtp/Google_Pixel_7_ABC/Internal shared storage/DCIM/Camera/PXL_20261105_180000.jpg")
            .is_file(),
        "mismatched source file MUST stay on device!"
    );

    // Forget device resets remembered history
    let fg = sb.run_args(&["--forget", "mtp:Google_Pixel_7_ABC", "--yes"]);
    assert!(fg.status.success());
    let pl3 = sb.run_args(&["--plan", "--device", "mtp:Google_Pixel_7_ABC"]);
    let pv3: Value = serde_json::from_slice(&pl3.stdout).unwrap();
    assert_eq!(pv3["last_import"], Value::Null);
}

/// `--status` of the running instance once `ok` holds (or the last answer after 3 s).
fn wait_status(sb: &Sandbox, disp: &str, ok: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut last = Value::Null;
    while Instant::now() < deadline {
        let out = sb.cmd().env("DISPLAY", disp).arg("--status").output().unwrap();
        if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
            if ok(&v) {
                return v;
            }
            last = v;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    last
}

#[test]
fn test_live_x11_gui_ipc_clicks_theme_and_sigterm() {
    let Some(xvfb) = XvfbGuard::start() else {
        eprintln!("Xvfb unavailable in :530..:534; skipping live X11 test");
        return;
    };
    let sb = Sandbox::new("x11");

    // Start live GUI (single-instance IPC enabled, isolated runtime dir)
    let mut proc_cmd = sb.cmd();
    proc_cmd
        .env("DISPLAY", &xvfb.disp)
        .env("NFUA_HIDDEN_DISPLAY", "1")
        .args(["--device", "mtp:Google_Pixel_7_ABC"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let child = proc_cmd.spawn().unwrap();
    let pid = child.id();
    let mut guard = ChildGuard(Some(child));

    // Wait until running instance answers --status with page == "review" and items == 5
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut status_val = Value::Null;
    while Instant::now() < deadline {
        let out = sb.cmd().env("DISPLAY", &xvfb.disp).arg("--status").output().unwrap();
        if out.status.success() {
            if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                if v["running"] == true && v["page"] == "review" && v["items"] == 5 {
                    status_val = v;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(status_val["running"], true, "GUI did not reach review: {status_val}");
    assert_eq!(status_val["page"], "review");
    assert_eq!(status_val["painted"], true);
    assert_eq!(status_val["items"], 5);
    assert_eq!(status_val["selected"], 5);
    assert_eq!(status_val["groups"], 3);
    assert_eq!(status_val["theme"], "dark");

    // Live --set theme=light & gap_hours=1 -> immediate regroup to 4 groups + Light theme!
    let set_out = sb
        .cmd()
        .env("DISPLAY", &xvfb.disp)
        .args(["--set", "theme=light", "gap_hours=1"])
        .output()
        .unwrap();
    assert!(set_out.status.success(), "live --set failed: {}", String::from_utf8_lossy(&set_out.stderr));

    let st2_out = sb.cmd().env("DISPLAY", &xvfb.disp).arg("--status").output().unwrap();
    let st2: Value = serde_json::from_slice(&st2_out.stdout).unwrap();
    assert_eq!(st2["theme"], "light");
    assert_eq!(st2["groups"], 4, "gap_hours=1 should regroup to 4 groups: {st2}");

    // Send real X11 ButtonPress/ButtonRelease on the "None" link via XTEST on our private Xvfb
    {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt;
        use x11rb::protocol::xtest::ConnectionExt as XTestExt;
        use x11rb::rust_connection::RustConnection;
        use x11rb::wrapper::ConnectionExt as WrapperExt;

        let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
        let root = conn.setup().roots[screen_num].root;
        let tree = conn.query_tree(root).unwrap().reply().unwrap();
        // Find our mapped window geometry
        let mut win_geom = None;
        for &w in &tree.children {
            if let Ok(attr) = conn.get_window_attributes(w).unwrap().reply() {
                if attr.map_state == x11rb::protocol::xproto::MapState::VIEWABLE {
                    if let Ok(g) = conn.get_geometry(w).unwrap().reply() {
                        if g.width >= 1000 {
                            win_geom = Some((i32::from(g.x), i32::from(g.y)));
                            break;
                        }
                    }
                }
            }
        }
        let (wx, wy) = win_geom.expect("expected mapped 200% HiDPI window on Xvfb");
        // At 2x scale: controls row ("Select: All new  All  None") is centered around y = wy + 166.
        // Click "None" around x = wx + 324, y = wy + 166
        let none_x = (wx + 324) as i16;
        let ctrl_y = (wy + 166) as i16;
        conn.xtest_fake_input(6, 0, 0, root, none_x, ctrl_y, 0).unwrap();
        conn.xtest_fake_input(4, 1, 0, root, none_x, ctrl_y, 0).unwrap();
        conn.xtest_fake_input(5, 1, 0, root, none_x, ctrl_y, 0).unwrap();
        conn.sync().unwrap();
    }
    // Poll instead of a fixed sleep: under a loaded parallel test run the click can take
    // longer than a frame to be handled.
    let st3 = wait_status(&sb, &xvfb.disp, |v| v["selected"] == 0);
    assert_eq!(st3["selected"], 0, "clicking 'None' link should deselect all items: {st3}");

    // Now click "All new" around x = wx + 170, y = wy + 166 and verify selected == 5 again!
    {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt;
        use x11rb::protocol::xtest::ConnectionExt as XTestExt;
        use x11rb::rust_connection::RustConnection;
        use x11rb::wrapper::ConnectionExt as WrapperExt;

        let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
        let root = conn.setup().roots[screen_num].root;
        let tree = conn.query_tree(root).unwrap().reply().unwrap();
        let mut wx_wy = None;
        for &w in &tree.children {
            if let Ok(attr) = conn.get_window_attributes(w).unwrap().reply() {
                if attr.map_state == x11rb::protocol::xproto::MapState::VIEWABLE {
                    if let Ok(g) = conn.get_geometry(w).unwrap().reply() {
                        if g.width >= 1000 {
                            wx_wy = Some((i32::from(g.x), i32::from(g.y)));
                            break;
                        }
                    }
                }
            }
        }
        let (wx, wy) = wx_wy.unwrap();
        let new_x = (wx + 170) as i16;
        let ctrl_y = (wy + 166) as i16;
        conn.xtest_fake_input(6, 0, 0, root, new_x, ctrl_y, 0).unwrap();
        conn.xtest_fake_input(4, 1, 0, root, new_x, ctrl_y, 0).unwrap();
        conn.xtest_fake_input(5, 1, 0, root, new_x, ctrl_y, 0).unwrap();
        conn.sync().unwrap();
    }
    // Poll instead of a fixed sleep: under a loaded parallel test run the click can take
    // longer than a frame to be handled.
    let st4 = wait_status(&sb, &xvfb.disp, |v| v["selected"] == 5);
    assert_eq!(st4["selected"], 5, "clicking 'All new' link should reselect all 5 items: {st4}");

    // Send SIGTERM and verify clean exit in < 1.5s + windows.json persisted
    let t_sig = Instant::now();
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    let ch = guard.0.as_mut().unwrap();
    let mut exited = false;
    while t_sig.elapsed() < Duration::from_secs(2) {
        if let Ok(Some(_)) = ch.try_wait() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(exited, "GUI did not exit promptly on SIGTERM");
    assert!(
        sb.cfg.join("nfua/import/windows.json").is_file(),
        "window geometry should be saved on clean exit"
    );
}

const FAKE_GIO_SCRIPT: &str = r#"#!/usr/bin/env python3
import json, os, shutil, sys, urllib.parse

ROOT = os.environ.get("FAKE_GVFS") or sys.exit("FAKE_GVFS not set")
TREE = os.path.join(ROOT, "tree")

def load(name, default):
    try:
        with open(os.path.join(ROOT, name)) as f:
            return json.load(f)
    except Exception:
        return default

def save(name, data):
    with open(os.path.join(ROOT, name), "w") as f:
        json.dump(data, f, indent=1)

def die(msg, rc=2):
    sys.stderr.write("gio: " + msg + "\n")
    sys.exit(rc)

def split(uri):
    u = urllib.parse.urlsplit(uri)
    return u.scheme, urllib.parse.unquote(u.netloc), urllib.parse.unquote(u.path).strip("/")

def base_host(h):
    return h.rsplit(":", 1)[0] if ":" in h and h.rsplit(":", 1)[-1].isdigit() else h

def vol_of(uri):
    sch, host, _ = split(uri)
    vols = load("volumes.json", [])
    for v in vols:
        r = v.get("activation_root") or v.get("uri") or ""
        s2, h2, _ = split(r)
        if s2 == sch and (h2 == host or (sch == "afc" and base_host(h2) == base_host(host))):
            return vols, v
    return vols, None

def local_path(uri):
    if uri.startswith("file://"):
        return urllib.parse.unquote(urllib.parse.urlsplit(uri).path)
    sch, host, path = split(uri)
    return os.path.realpath(os.path.join(TREE, sch, host, path))

def check_ready(uri):
    vols, v = vol_of(uri)
    if v and v.get("locked", 0) > 0:
        v["locked"] -= 1
        save("volumes.json", vols)
        die("Unhandled Lockdown error (-17): the device is password protected")
    return v

args = sys.argv[1:]
if not args:
    die("missing subcommand")

cmd = args[0]
if cmd == "mount":
    if "-li" in args:
        for i, v in enumerate(load("volumes.json", [])):
            mon = v.get("monitor", "MTP")
            print(f"Volume({i}): {v['name']}")
            print(f"  Type: GProxyVolume (GProxyVolumeMonitor{mon})")
            if v.get("uuid"):
                print("  ids:")
                print(f"   uuid: '{v['uuid']}'")
            if v.get("activation_root"):
                print(f"  activation_root={v['activation_root']}")
            if v.get("mounted"):
                print(f"  Mount({i}): {v['name']} -> {v.get('uri') or v.get('activation_root', '')}")
        sys.exit(0)
    if "-o" in args:
        sys.exit(0)
    uri = args[-1]
    check_ready(uri)
    sys.exit(0)

if cmd == "list":
    uri = args[-1]
    check_ready(uri)
    p = local_path(uri)
    if not os.path.isdir(p):
        die(f"Error opening directory '{uri}': No such file or directory")
    for name in sorted(os.listdir(p)):
        fp = os.path.join(p, name)
        st = os.lstat(fp)
        typ = "directory" if os.path.isdir(fp) else "regular"
        child = uri.rstrip("/") + "/" + urllib.parse.quote(name)
        print(f"{child}\t{st.st_size}\t({typ})\ttime::modified={int(st.st_mtime)}")
    sys.exit(0)

if cmd == "copy":
    src, dst = args[-2], args[-1]
    check_ready(src)
    sp = local_path(src)
    dp = local_path(dst)
    shutil.copy2(sp, dp)
    sys.exit(0)

if cmd == "cat":
    uri = args[-1]
    check_ready(uri)
    _, _, rel = split(uri)
    sp = local_path(uri)
    with open(sp, "rb") as f:
        data = f.read()
    if rel in load("flags.json", {}).get("differ", []):
        data = b"TAMPERED" + data[8:]
    sys.stdout.buffer.write(data)
    sys.exit(0)

if cmd == "remove":
    uri = args[-1]
    check_ready(uri)
    sp = local_path(uri)
    os.remove(sp)
    sys.exit(0)

die(f"unknown subcommand {cmd}")
"#;
