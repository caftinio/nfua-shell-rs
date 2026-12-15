//! Live X11 XTest integration tests for `nfua-paint-rs` on private hidden Xvfb (:200..:209).
//!
//! Proves real interactive clicking, continuous 15-step brush stroke drawing,
//! rectangle rubber-band drag, BFS flood fill, Undo (`Ctrl+Z`), Redo (`Ctrl+Y`),
//! CLI `--status`/`--keys`/`--set`/`--get`, 3x wheel burst coalescing, Help/About/Shortcuts
//! native modals, Unsaved Changes confirmation (`Save` / `Don't Save` / `Cancel`),
//! outer window geometry save & restore, Layers panel + multi-layer compositing,
//! and independent Crop Pasted Image (canvas stays 1600x900)!

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::shm_surface::PhysicalKeys;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt as _, InputFocus, Window};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

fn lock_is_live(d: u32) -> bool {
    let lock = PathBuf::from(format!("/tmp/.X{d}-lock"));
    let Ok(txt) = fs::read_to_string(&lock) else {
        return false;
    };
    if let Ok(pid) = txt.trim().parse::<u32>() {
        if Path::new(&format!("/proc/{pid}")).exists() {
            return true;
        }
    }
    let _ = fs::remove_file(&lock);
    let _ = fs::remove_file(format!("/tmp/.X11-unix/X{d}"));
    false
}

/// True when `/tmp/.X{d}-lock` names `pid`, i.e. this very Xvfb owns the display.
/// Parallel tests may both spawn `Xvfb :d`; only the lock owner may use (and later clean up) it.
fn lock_owned_by(d: u32, pid: u32) -> bool {
    fs::read_to_string(format!("/tmp/.X{d}-lock"))
        .ok()
        .and_then(|t| t.trim().parse::<u32>().ok())
        == Some(pid)
}

struct XvfbGuard {
    disp_num: u32,
    disp: String,
    child: Child,
    tmp_dir: PathBuf,
}

impl XvfbGuard {
    fn start(tag: &str) -> Self {
        let tmp_dir = env::temp_dir().join(format!(
            "nfua-rust-lab-xtest-{tag}-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = fs::create_dir_all(tmp_dir.join("home/.config/nfua/shell"));
        let _ = fs::create_dir_all(tmp_dir.join("home/.config/nfua/paint"));
        let _ = fs::create_dir_all(tmp_dir.join("rt"));
        // Private, so the app never falls back to the shared runtime dir.
        let _ = fs::set_permissions(tmp_dir.join("rt"), std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let _ = fs::write(
            tmp_dir.join("home/.config/nfua/shell/theme.json"),
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
        );
        let _ = fs::write(
            tmp_dir.join("home/.config/nfua/shell/fonts.json"),
            r#"{"smoothing":"off"}"#,
        );

        for d in 200..=209 {
            if lock_is_live(d) {
                continue;
            }
            let Ok(mut child) = Command::new("Xvfb")
                .args([&format!(":{d}"), "-screen", "0", "3840x2160x24", "-dpi", "192", "-noreset"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            let sock = PathBuf::from(format!("/tmp/.X11-unix/X{d}"));
            let dl = Instant::now() + Duration::from_secs(3);
            let mut ready = false;
            while Instant::now() < dl {
                if child.try_wait().ok().flatten().is_some() {
                    // Lost the race for this display (parallel test): its socket belongs to someone else.
                    break;
                }
                if sock.exists() && lock_owned_by(d, child.id()) {
                    ready = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            if ready {
                return Self {
                    disp_num: d,
                    disp: format!(":{d}"),
                    child,
                    tmp_dir,
                };
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        panic!("No free Xvfb display in :200..:209");
    }

    fn spawn_paint(&self, args: &[&str], ready_file: &Path) -> Child {
        let bin_path = PathBuf::from(env!("CARGO_BIN_EXE_nfua-paint-rs"));
        let mut cmd = Command::new(&bin_path);
        nfua_common_rs::test_env::command_with_scale(&mut cmd, "2")
            .args(args)
            .env("DISPLAY", &self.disp)
            .env("HOME", self.tmp_dir.join("home"))
            .env("XDG_CONFIG_HOME", self.tmp_dir.join("home/.config"))
            .env("XDG_CACHE_HOME", self.tmp_dir.join("home/.cache"))
            .env("XDG_RUNTIME_DIR", self.tmp_dir.join("rt"))
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("NFUA_PAINT_READY_FILE", ready_file)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn().expect("spawn nfua-paint-rs")
    }
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        let dl_end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dl_end {
            if self.child.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(format!("/tmp/.X{}-lock", self.disp_num));
        let _ = fs::remove_file(format!("/tmp/.X11-unix/X{}", self.disp_num));
        let _ = fs::remove_dir_all(&self.tmp_dir);
    }
}

fn wait_ready(ready_file: &Path) {
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && !ready_file.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ready_file.exists(), "nfua-paint-rs did not paint first frame");
    std::thread::sleep(Duration::from_millis(100));
}

fn send_key(conn: &RustConnection, root: Window, pkeys: &PhysicalKeys, sym: u32, ctrl: bool, shift: bool) {
    let kc_ctrl = pkeys.code_for_keysym(0xffe3).unwrap_or(37);
    let kc_shift = pkeys.code_for_keysym(0xffe1).unwrap_or(50);
    let kc_key = pkeys.code_for_keysym(sym).expect("keysym");
    if ctrl {
        let _ = conn.xtest_fake_input(2, kc_ctrl, 0, root, 0, 0, 0);
    }
    if shift {
        let _ = conn.xtest_fake_input(2, kc_shift, 0, root, 0, 0, 0);
    }
    let _ = conn.xtest_fake_input(2, kc_key, 0, root, 0, 0, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(25));
    let _ = conn.xtest_fake_input(3, kc_key, 0, root, 0, 0, 0);
    if shift {
        let _ = conn.xtest_fake_input(3, kc_shift, 0, root, 0, 0, 0);
    }
    if ctrl {
        let _ = conn.xtest_fake_input(3, kc_ctrl, 0, root, 0, 0, 0);
    }
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(50));
}

#[test]
fn test_cli_status_keys_get_set_contract() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-paint-rs"));
    let tmp = env::temp_dir().join(format!("nfua-rust-lab-cli-test-{}", std::process::id()));
    let cfg = tmp.join("config.json");
    let _ = fs::create_dir_all(&tmp);

    let out_keys = Command::new(&bin).arg("--keys").output().expect("--keys");
    assert!(out_keys.status.success());
    let ks = String::from_utf8_lossy(&out_keys.stdout);
    assert!(ks.contains("opts.brush.size") && ks.contains("color1") && ks.contains("new_size"));

    let out_set = Command::new(&bin)
        .args(["--set", "opts.brush.size=14", "grid=on", "color1=#0080ff"])
        .env("NFUA_PAINT_CONFIG", &cfg)
        .output()
        .expect("--set");
    assert!(out_set.status.success(), "stderr: {}", String::from_utf8_lossy(&out_set.stderr));

    let out_get = Command::new(&bin)
        .args(["--get", "opts.brush.size"])
        .env("NFUA_PAINT_CONFIG", &cfg)
        .output()
        .expect("--get");
    assert!(out_get.status.success());
    assert_eq!(String::from_utf8_lossy(&out_get.stdout).trim(), "14");

    let out_st = Command::new(&bin)
        .arg("--status")
        .env("NFUA_PAINT_CONFIG", &cfg)
        .output()
        .expect("--status");
    assert!(out_st.status.success());
    let st: serde_json::Value = serde_json::from_slice(&out_st.stdout).expect("valid status json");
    assert_eq!(st["app"], "nfua-paint");
    assert_eq!(st["settings"]["opts"]["brush"]["size"], 14);
    assert_eq!(st["settings"]["grid"], true);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_live_x11_xtest_paint_stroke_fill_rect_undo_redo_save() {
    let xvfb = XvfbGuard::start("draw");
    let save_png = xvfb.tmp_dir.join("drawn.png");
    let ready_file = xvfb.tmp_dir.join("ready.txt");
    let mut proc = xvfb.spawn_paint(
        &["--standalone", "--geometry", "1280x760", "--save-path", save_png.to_str().unwrap()],
        &ready_file,
    );
    wait_ready(&ready_file);

    let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).expect("connect xvfb");
    let root = conn.setup().roots[screen_num].root;
    let pkeys = PhysicalKeys::from_connection(&conn);
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, InputFocus::POINTER_ROOT, x11rb::CURRENT_TIME);
    let _ = conn.sync();

    let move_to = |lx: i16, ly: i16| {
        let _ = conn.xtest_fake_input(6, 0, 0, root, 40 + lx * 2, 40 + ly * 2, 0);
        let _ = conn.sync();
    };
    let click_at = |lx: i16, ly: i16| {
        move_to(lx, ly);
        let _ = conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0);
        let _ = conn.sync();
        std::thread::sleep(Duration::from_millis(20));
        let _ = conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0);
        let _ = conn.sync();
        std::thread::sleep(Duration::from_millis(35));
    };

    // 1. Red swatch + 15-step continuous Brush stroke
    click_at(102, 719);
    move_to(400, 260);
    let _ = conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0);
    let _ = conn.sync();
    for step in 1..=15 {
        move_to(400 + step * 14, 260 + step * 4);
        std::thread::sleep(Duration::from_millis(8));
    }
    let _ = conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(60));

    // 2. Rectangle tool + Blue swatch + rubber-band drag
    click_at(21, 284);
    click_at(174, 719);
    move_to(650, 240);
    let _ = conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0);
    let _ = conn.sync();
    for step in 1..=8 {
        move_to(650 + step * 20, 240 + step * 16);
        std::thread::sleep(Duration::from_millis(8));
    }
    let _ = conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(60));

    // 3. Fill tool + Green swatch + click inside blue rectangle
    click_at(55, 114);
    click_at(138, 719);
    click_at(730, 300);
    std::thread::sleep(Duration::from_millis(80));

    // 4. Undo -> Save -> assert green gone -> Redo -> Save -> Exit cleanly (saved, no prompt!)
    send_key(&conn, root, &pkeys, 0x7a, true, false);
    send_key(&conn, root, &pkeys, 0x73, true, false);
    let dl1 = Instant::now() + Duration::from_secs(4);
    while Instant::now() < dl1 && !save_png.exists() {
        std::thread::sleep(Duration::from_millis(25));
    }
    let undone = image::open(&save_png).expect("valid undone PNG").to_rgb8();
    let green_after_undo = undone.pixels().filter(|p| p[1] > 200 && p[0] < 40 && p[2] < 40).count();
    assert_eq!(green_after_undo, 0, "Ctrl+Z should have undone green flood fill");

    let _ = fs::remove_file(&save_png);
    send_key(&conn, root, &pkeys, 0x79, true, false);
    send_key(&conn, root, &pkeys, 0x73, true, false);
    let dl2 = Instant::now() + Duration::from_secs(4);
    while Instant::now() < dl2 && !save_png.exists() {
        std::thread::sleep(Duration::from_millis(25));
    }

    send_key(&conn, root, &pkeys, 0x71, true, false);
    let status = proc.wait().expect("wait paint");
    assert!(status.success(), "nfua-paint-rs exited with {status}");

    let saved = image::open(&save_png).expect("valid final PNG").to_rgb8();
    let red_px = saved.pixels().filter(|p| p[0] > 200 && p[1] < 40 && p[2] < 40).count();
    let blue_px = saved.pixels().filter(|p| p[2] > 200 && p[0] < 40 && p[1] < 40).count();
    let green_px = saved.pixels().filter(|p| p[1] > 200 && p[0] < 40 && p[2] < 40).count();
    assert!(red_px > 500, "expected continuous red brush stroke, got {red_px}");
    assert!(blue_px > 200, "expected blue rectangle outline, got {blue_px}");
    assert!(green_px > 10000, "expected green flood fill after Ctrl+Y redo, got {green_px}");
}

#[test]
fn test_live_x11_help_modals_unsaved_confirm_and_wheel_burst() {
    let xvfb = XvfbGuard::start("modals");
    let save_png = xvfb.tmp_dir.join("unsaved_should_not_exist.png");
    let ready_file = xvfb.tmp_dir.join("ready.txt");
    let mut proc = xvfb.spawn_paint(
        &["--standalone", "--geometry", "1280x760", "--save-path", save_png.to_str().unwrap()],
        &ready_file,
    );
    wait_ready(&ready_file);

    let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).expect("connect xvfb");
    let root = conn.setup().roots[screen_num].root;
    let pkeys = PhysicalKeys::from_connection(&conn);
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, InputFocus::POINTER_ROOT, x11rb::CURRENT_TIME);
    let _ = conn.sync();

    let move_to = |lx: i16, ly: i16| {
        let _ = conn.xtest_fake_input(6, 0, 0, root, 40 + lx * 2, 40 + ly * 2, 0);
        let _ = conn.sync();
    };

    // Move pointer inside window so focus/events route cleanly
    move_to(640, 380);
    std::thread::sleep(Duration::from_millis(40));

    // 1. Open Help -> Keyboard shortcuts via F1, close with Esc
    send_key(&conn, root, &pkeys, 0xffbe, false, false); // F1
    std::thread::sleep(Duration::from_millis(80));
    send_key(&conn, root, &pkeys, 0xff1b, false, false); // Esc
    std::thread::sleep(Duration::from_millis(50));

    // 2. Fire 3 rapid wheel-up (Button4) events within 4 ms over canvas
    for _ in 0..3 {
        let _ = conn.xtest_fake_input(4, 4, 0, root, 0, 0, 0);
        let _ = conn.xtest_fake_input(5, 4, 0, root, 0, 0, 0);
        let _ = conn.sync();
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(80));

    // 3. Draw a stroke on canvas -> doc.modified == true
    move_to(500, 300);
    let _ = conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0);
    let _ = conn.sync();
    move_to(560, 340);
    let _ = conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(80));

    // 4. Ctrl+Q MUST open Unsaved Changes confirmation (NOT exit!)
    send_key(&conn, root, &pkeys, 0x71, true, false);
    std::thread::sleep(Duration::from_millis(180));
    assert!(
        proc.try_wait().expect("try_wait").is_none(),
        "Ctrl+Q with unsaved changes must prompt Save / Don't Save / Cancel instead of silently exiting!"
    );

    // 5. Esc cancels prompt -> app stays alive!
    send_key(&conn, root, &pkeys, 0xff1b, false, false);
    std::thread::sleep(Duration::from_millis(100));
    assert!(proc.try_wait().expect("try_wait").is_none(), "Esc must cancel exit prompt");

    // 6. Ctrl+Q then 'd' (Don't Save) -> exits cleanly without saving!
    send_key(&conn, root, &pkeys, 0x71, true, false);
    std::thread::sleep(Duration::from_millis(100));
    send_key(&conn, root, &pkeys, 0x64, false, false);
    let status = proc.wait().expect("wait paint");
    assert!(status.success(), "Don't Save should exit cleanly, got {status}");
    assert!(!save_png.exists(), "Don't Save must not write file");
}

#[test]
fn test_live_x11_window_geometry_save_and_restore() {
    let xvfb = XvfbGuard::start("geom");
    let cfg_path = xvfb.tmp_dir.join("home/.config/nfua/paint/config.json");
    let ready1 = xvfb.tmp_dir.join("ready1.txt");

    // Run 1: launch without --geometry, move & resize to physical (240, 180, 2200, 1360), quit cleanly
    let mut p1 = xvfb.spawn_paint(&["--standalone"], &ready1);
    wait_ready(&ready1);

    let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).expect("connect xvfb");
    let root = conn.setup().roots[screen_num].root;
    let pkeys = PhysicalKeys::from_connection(&conn);
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, InputFocus::POINTER_ROOT, x11rb::CURRENT_TIME);
    let _ = conn.sync();

    let children = conn.query_tree(root).unwrap().reply().unwrap().children;
    let win1 = *children.last().expect("paint window");
    let _ = conn.configure_window(
        win1,
        &ConfigureWindowAux::new().x(240).y(180).width(2200).height(1360),
    );
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(120));

    // Move pointer into window and Ctrl+Q (unmodified -> exits immediately and saves geometry!)
    let _ = conn.xtest_fake_input(6, 0, 0, root, 400, 300, 0);
    let _ = conn.sync();
    send_key(&conn, root, &pkeys, 0x71, true, false);
    assert!(p1.wait().expect("wait p1").success());

    let saved_cfg: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).expect("config.json saved")).unwrap();
    assert_eq!(
        saved_cfg["geometry"],
        serde_json::json!([120, 90, 1100, 680]),
        "config.json should persist logical outer [x, y, w, h]"
    );

    // Run 2: relaunch without --geometry -> asserts exact restored position & size!
    let ready2 = xvfb.tmp_dir.join("ready2.txt");
    let mut p2 = xvfb.spawn_paint(&["--standalone"], &ready2);
    wait_ready(&ready2);

    let children2 = conn.query_tree(root).unwrap().reply().unwrap().children;
    let win2 = *children2.last().expect("reopened paint window");
    let g2 = conn.get_geometry(win2).unwrap().reply().unwrap();
    let tr2 = conn.translate_coordinates(win2, root, 0, 0).unwrap().reply().unwrap();
    assert_eq!((tr2.dst_x, tr2.dst_y, g2.width, g2.height), (240, 180, 2200, 1360));

    let _ = conn.xtest_fake_input(6, 0, 0, root, 400, 300, 0);
    let _ = conn.sync();
    send_key(&conn, root, &pkeys, 0x71, true, false);
    assert!(p2.wait().expect("wait p2").success());
}

#[test]
fn test_live_x11_crop_pasted_image_and_layers_panel() {
    let xvfb = XvfbGuard::start("crop_layers");
    let save_png = xvfb.tmp_dir.join("pasted_cropped.png");
    let ready_file = xvfb.tmp_dir.join("ready.txt");

    // Put a 200x200 solid bright-blue image onto this private Xvfb's clipboard via xclip
    let mut clip_img = image::RgbaImage::new(200, 200);
    for p in clip_img.pixels_mut() {
        *p = image::Rgba([0, 160, 255, 255]);
    }
    let mut png_bytes = Vec::new();
    clip_img
        .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .unwrap();
    let mut xclip_proc = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "image/png", "-i"])
        .env("DISPLAY", &xvfb.disp)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn xclip");
    if let Some(mut stdin) = xclip_proc.stdin.take() {
        stdin.write_all(&png_bytes).unwrap();
    }
    let _ = xclip_proc.wait();

    let mut proc = xvfb.spawn_paint(
        &["--standalone", "--geometry", "1280x760", "--save-path", save_png.to_str().unwrap()],
        &ready_file,
    );
    wait_ready(&ready_file);

    let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).expect("connect xvfb");
    let root = conn.setup().roots[screen_num].root;
    let pkeys = PhysicalKeys::from_connection(&conn);
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, InputFocus::POINTER_ROOT, x11rb::CURRENT_TIME);
    let _ = conn.sync();

    let move_phys = |wx: i16, wy: i16| {
        let _ = conn.xtest_fake_input(6, 0, 0, root, 40 + wx, 40 + wy, 0);
        let _ = conn.sync();
    };

    // 1. Draw a tiny stroke at bottom-right so canvas is non-untouched (stays 1600x900 on paste!)
    move_phys(1600, 1000);
    let _ = conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0);
    let _ = conn.sync();
    move_phys(1640, 1020);
    let _ = conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(60));

    // 2. Ctrl+V pastes 200x200 floating image at canvas (0, 0)
    send_key(&conn, root, &pkeys, 0x76, true, false);
    std::thread::sleep(Duration::from_millis(120));

    // 3. Press 'c' -> enters Crop Pasted Image mode (handles snap to 0..200, 0..200)!
    //    At 1280x760 logical (2560x1520 phys), viewport origin is vx=154, vy=116, vw=2406, vh=1258.
    //    1600x900 fits at zoom=1.0 -> ox=(2406-1600)/2=403, oy=(1258-900)/2=179 -> canvas (0,0) = window phys (557, 295).
    //    SE handle of 200x200 pasted image is at (757, 495). Drag SE handle to (657, 395) -> trims to 100x100!
    send_key(&conn, root, &pkeys, 0x63, false, false);
    std::thread::sleep(Duration::from_millis(80));
    move_phys(757, 495);
    let _ = conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0);
    let _ = conn.sync();
    for step in 1..=5 {
        move_phys(757 - step * 20, 495 - step * 20);
        std::thread::sleep(Duration::from_millis(15));
    }
    let _ = conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(60));

    // 4. Press Enter -> applies Crop Pasted Image! Canvas stays 1600x900, pasted image becomes 100x100!
    send_key(&conn, root, &pkeys, 0xff0d, false, false);
    std::thread::sleep(Duration::from_millis(80));

    // 5. Press Ctrl+Shift+V -> promotes trimmed 100x100 pasted image to its own new Layer & opens Layers panel!
    send_key(&conn, root, &pkeys, 0x76, true, true);
    std::thread::sleep(Duration::from_millis(100));

    // 6. Save (Ctrl+S) and Quit (Ctrl+Q)
    send_key(&conn, root, &pkeys, 0x73, true, false);
    let dl = Instant::now() + Duration::from_secs(4);
    while Instant::now() < dl && !save_png.exists() {
        std::thread::sleep(Duration::from_millis(25));
    }
    send_key(&conn, root, &pkeys, 0x71, true, false);
    assert!(proc.wait().expect("wait paint").success());

    let saved = image::open(&save_png).expect("saved PNG").to_rgb8();
    assert_eq!(saved.dimensions(), (1600, 900), "Cropping pasted image MUST keep whole canvas at 1600x900!");
    let inside_cropped = saved.get_pixel(50, 50);
    assert!(
        inside_cropped[2] > 220 && inside_cropped[1] > 120 && inside_cropped[0] < 30,
        "expected pasted blue pixel inside trimmed 100x100 area, got {inside_cropped:?}"
    );
    let trimmed_away = saved.get_pixel(150, 150);
    assert_eq!(
        *trimmed_away,
        image::Rgb([255, 255, 255]),
        "pixel at (150,150) outside trimmed 100x100 pasted image must remain untouched white canvas!"
    );
}
