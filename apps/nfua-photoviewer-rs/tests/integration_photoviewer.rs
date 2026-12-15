//! Comprehensive live X11 XTest + IPC + CLI + Geometry Save/Restore integration tests
//! for `nfua-photoviewer-rs`.
//!
//! Strictly isolated on private `Xvfb :210..:214` with private `HOME`/`XDG_RUNTIME_DIR`,
//! `prlimit --core=1:1`, and deterministic cleanup on Drop.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

static DISPLAY_SLOTS: Mutex<[bool; 5]> = Mutex::new([false; 5]);

struct XvfbEnv {
    tmp: PathBuf,
    display_num: u32,
    display: String,
    xvfb: Child,
}

fn lock_is_live(d: u32) -> bool {
    let lock = PathBuf::from(format!("/tmp/.X{d}-lock"));
    if !lock.exists() {
        return false;
    }
    if let Ok(txt) = fs::read_to_string(&lock) {
        if let Ok(pid) = txt.trim().parse::<u32>() {
            if Path::new(&format!("/proc/{pid}")).exists() {
                return true;
            }
        }
    }
    let _ = fs::remove_file(&lock);
    let _ = fs::remove_file(format!("/tmp/.X11-unix/X{d}"));
    false
}

impl XvfbEnv {
    fn start(tag: &str) -> Self {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-rust-lab-test-pv-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("home/.config/nfua/shell")).unwrap();
        fs::create_dir_all(tmp.join("home/.config/nfua/photoviewer")).unwrap();
        fs::create_dir_all(tmp.join("home/.local/share")).unwrap();
        fs::create_dir_all(tmp.join("rt")).unwrap();
        // A runtime dir must be private, or the app falls back to the shared one and the test
        // instances meet each other's single-instance lock.
        fs::set_permissions(tmp.join("rt"), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        fs::write(
            tmp.join("home/.config/nfua/shell/theme.json"),
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(
            tmp.join("home/.config/nfua/shell/fonts.json"),
            r##"{"smoothing":"off"}"##,
        )
        .unwrap();

        let mut chosen = None;
        let alloc_dl = Instant::now() + Duration::from_secs(30);
        while chosen.is_none() && Instant::now() < alloc_dl {
            let mut slot_idx = None;
            {
                let mut slots = DISPLAY_SLOTS.lock().unwrap();
                for (i, used) in slots.iter_mut().enumerate() {
                    let d = 210 + i as u32;
                    if !*used && !lock_is_live(d) {
                        *used = true;
                        slot_idx = Some(i);
                        break;
                    }
                }
            }
            let Some(i) = slot_idx else {
                std::thread::sleep(Duration::from_millis(40));
                continue;
            };
            let d = 210 + i as u32;
            if let Ok(mut ch) = Command::new("Xvfb")
                .args([
                    &format!(":{d}"),
                    "-screen",
                    "0",
                    "3840x2160x24",
                    "-dpi",
                    "192",
                    "-noreset",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let dl = Instant::now() + Duration::from_secs(3);
                let mut ok = false;
                while Instant::now() < dl {
                    if Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                        ok = true;
                        break;
                    }
                    if ch.try_wait().ok().flatten().is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                if ok {
                    chosen = Some((d, format!(":{d}"), ch));
                    break;
                }
                let _ = ch.kill();
                let _ = ch.wait();
            }
            let mut slots = DISPLAY_SLOTS.lock().unwrap();
            slots[i] = false;
        }
        let (display_num, display, xvfb) = chosen.expect("start private Xvfb in :210..:214");
        Self {
            tmp,
            display_num,
            display,
            xvfb,
        }
    }

    fn base_cmd(&self, bin: &str) -> Command {
        let mut c = Command::new("prlimit");
        c.arg("--core=1:1").arg(bin);
        c.env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
            )
            .env("DISPLAY", &self.display)
            .env("HOME", self.tmp.join("home"))
            .env("XDG_CONFIG_HOME", self.tmp.join("home/.config"))
            .env("XDG_DATA_HOME", self.tmp.join("home/.local/share"))
            .env("XDG_CACHE_HOME", self.tmp.join("home/.cache"))
            .env("XDG_RUNTIME_DIR", self.tmp.join("rt"));
        nfua_common_rs::test_env::command_with_scale(&mut c, "2")
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c
    }

    fn query_status(&self, bin: &str) -> Value {
        let out = self
            .base_cmd(bin)
            .arg("--status")
            .output()
            .expect("run --status");
        assert!(
            out.status.success(),
            "--status failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("valid status JSON")
    }
}

impl Drop for XvfbEnv {
    fn drop(&mut self) {
        let _ = self.xvfb.kill();
        let _ = self.xvfb.wait();
        let _ = fs::remove_file(format!("/tmp/.X{}-lock", self.display_num));
        let _ = fs::remove_file(format!("/tmp/.X11-unix/X{}", self.display_num));
        let _ = fs::remove_dir_all(&self.tmp);
        if (210..=214).contains(&self.display_num) {
            if let Ok(mut slots) = DISPLAY_SLOTS.lock() {
                slots[(self.display_num - 210) as usize] = false;
            }
        }
    }
}

fn send_xtest_script(display: &str, script: &str) {
    let full = format!(
        r#"
import ctypes, time
libx11 = ctypes.CDLL("libX11.so.6")
libxtst = ctypes.CDLL("libXtst.so.6")
libx11.XOpenDisplay.restype = ctypes.c_void_p
libx11.XOpenDisplay.argtypes = [ctypes.c_char_p]
libx11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
libx11.XKeysymToKeycode.restype = ctypes.c_uint
dpy = libx11.XOpenDisplay(b"{disp}")
assert dpy, "XOpenDisplay failed"

def move(x, y):
    libxtst.XTestFakeMotionEvent(dpy, -1, int(x), int(y), 0)
    libx11.XSync(dpy, 0)

def key(ks, mod_ks=None):
    if mod_ks:
        mkc = libx11.XKeysymToKeycode(dpy, mod_ks)
        libxtst.XTestFakeKeyEvent(dpy, mkc, 1, 0)
        libx11.XSync(dpy, 0)
        time.sleep(0.01)
    kc = libx11.XKeysymToKeycode(dpy, ks)
    libxtst.XTestFakeKeyEvent(dpy, kc, 1, 0)
    libx11.XSync(dpy, 0)
    time.sleep(0.015)
    libxtst.XTestFakeKeyEvent(dpy, kc, 0, 0)
    libx11.XSync(dpy, 0)
    if mod_ks:
        time.sleep(0.01)
        libxtst.XTestFakeKeyEvent(dpy, mkc, 0, 0)
        libx11.XSync(dpy, 0)
    time.sleep(0.05)

def button(btn, down):
    libxtst.XTestFakeButtonEvent(dpy, int(btn), 1 if down else 0, 0)
    libx11.XSync(dpy, 0)

{script}
libx11.XCloseDisplay(dpy)
"#,
        disp = display,
        script = script,
    );
    let out = Command::new("python3")
        .args(["-c", &full])
        .output()
        .expect("run xtest helper");
    assert!(
        out.status.success(),
        "xtest script failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn make_test_images(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    fs::create_dir_all(dir).unwrap();
    let p1 = dir.join("01_wide.png");
    let p2 = dir.join("02_tall.png");
    let p3 = dir.join("03_jpg.jpg");
    // 1400x900 image so we can verify zoom + drag-pan cleanly on 1100x720 logical (2200x1440 phys)
    image::RgbaImage::from_fn(1400, 900, |x, y| {
        image::Rgba([(x % 256) as u8, (y % 256) as u8, 180, 255])
    })
    .save(&p1)
    .unwrap();
    image::RgbaImage::from_fn(600, 900, |x, y| {
        image::Rgba([200, (x % 256) as u8, (y % 256) as u8, 255])
    })
    .save(&p2)
    .unwrap();
    image::RgbImage::from_fn(800, 500, |x, y| {
        image::Rgb([(x % 256) as u8, 120, (y % 256) as u8])
    })
    .save(&p3)
    .unwrap();
    (p1, p2, p3)
}

#[test]
fn test_photoviewer_opens_png_and_cli_hooks() {
    let env = XvfbEnv::start("cli");
    let bin = env!("CARGO_BIN_EXE_nfua-photoviewer-rs");
    let (p1, _, _) = make_test_images(&env.tmp.join("pics"));

    // Offline CLI hooks: --keys, --set, --get, --status
    let out = env.base_cmd(bin).args(["--keys", "--json"]).output().unwrap();
    assert!(out.status.success());
    let keys_v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(keys_v.get("info_panel").is_some());
    assert!(keys_v.get("transparency").is_some());

    let out = env
        .base_cmd(bin)
        .args(["--set", "transparency", "dark"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = env
        .base_cmd(bin)
        .args(["--get", "transparency"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "\"dark\"");

    // --bench-json quick open
    let out = env
        .base_cmd(bin)
        .args(["--standalone", "--bench-json", "--hold-ms", "60"])
        .arg(&p1)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["width"], 1400);
    assert_eq!(v["height"], 900);
    assert_eq!(v["format"], "PNG");
}

#[test]
fn test_live_xtest_nav_wheel_burst_pan_rotate_info_and_geometry_restore() {
    let env = XvfbEnv::start("xtest");
    let bin = env!("CARGO_BIN_EXE_nfua-photoviewer-rs");
    let (p1, p2, p3) = make_test_images(&env.tmp.join("pics"));
    let ready = env.tmp.join("ready.txt");

    // Start viewer at explicit geometry 1000x680+80+60 (logical)
    let mut child = env
        .base_cmd(bin)
        .env("NFUA_PHOTOVIEWER_READY_FILE", &ready)
        .args(["--geometry", "1000x680+80+60"])
        .arg(&p1)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer");

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && !ready.exists() {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(ready.exists(), "viewer did not signal ready");
    std::thread::sleep(Duration::from_millis(100));

    let st0 = env.query_status(bin);
    assert_eq!(st0["running"], true);
    assert_eq!(st0["index"], 0);
    assert_eq!(st0["total"], 3);
    assert_eq!(st0["image_size"], serde_json::json!([1400, 900]));
    let z0 = st0["zoom"].as_f64().unwrap();
    assert!((z0 - 1.0).abs() < 0.01, "expected 100% initial fit for 1400x900 in 2000x1360, got {z0}");

    // 1. Live XTest: Folder Next (Right) -> index 1, then Prev (Left) -> index 0
    send_xtest_script(
        &env.display,
        r#"
move(900, 700)
key(0xff53) # Right
"#,
    );
    let st_next = env.query_status(bin);
    assert_eq!(st_next["index"], 1, "Right key should move to 02_tall.png");
    assert_eq!(st_next["file"], p2.to_string_lossy().as_ref());

    send_xtest_script(
        &env.display,
        r#"
key(0xff51) # Left
"#,
    );
    let st_prev = env.query_status(bin);
    assert_eq!(st_prev["index"], 0, "Left key should return to 01_wide.png");

    // 2. Live XTest: 3-event wheel burst (Button4 x3 within 5 ms) MUST produce EXACTLY 1 zoom step (1.0 -> 1.25)!
    send_xtest_script(
        &env.display,
        r#"
move(900, 700)
for _ in range(3):
    button(4, True)
    button(4, False)
    time.sleep(0.002)
time.sleep(0.08)
"#,
    );
    let st_wheel = env.query_status(bin);
    let z_after_burst = st_wheel["zoom"].as_f64().unwrap();
    assert!(
        (z_after_burst - 1.25).abs() < 0.03,
        "3-event wheel burst MUST coalesce to 1 step (~1.25x), got {z_after_burst}"
    );

    // Wait > WHEEL_BURST_MS (60ms) and send 2 more well-spaced wheel-up ticks so image exceeds viewport and becomes pannable
    send_xtest_script(
        &env.display,
        r#"
time.sleep(0.07)
button(4, True); button(4, False)
time.sleep(0.07)
button(4, True); button(4, False)
time.sleep(0.07)
button(4, True); button(4, False)
time.sleep(0.08)
"#,
    );
    let st_zoomed = env.query_status(bin);
    let z_big = st_zoomed["zoom"].as_f64().unwrap();
    assert!(z_big > 2.0, "expected zoomed > 2.0x, got {z_big}");
    let cx_before = st_zoomed["cx"].as_f64().unwrap();
    let cy_before = st_zoomed["cy"].as_f64().unwrap();

    // 3. Live XTest: Drag-pan across canvas!
    send_xtest_script(
        &env.display,
        r#"
move(900, 700)
button(1, True)
for i in range(1, 9):
    move(900 - i * 25, 700 - i * 18)
    time.sleep(0.01)
button(1, False)
time.sleep(0.08)
"#,
    );
    let st_pan = env.query_status(bin);
    let cx_after = st_pan["cx"].as_f64().unwrap();
    let cy_after = st_pan["cy"].as_f64().unwrap();
    assert!(
        cx_after > cx_before + 10.0 && cy_after > cy_before + 10.0,
        "drag-pan failed: before=({cx_before},{cy_before}), after=({cx_after},{cy_after})"
    );

    // 4. Live XTest: Rotate CW (R key) on JPEG (index 2 -> 03_jpg.jpg: 800x500 -> 500x800)
    send_xtest_script(
        &env.display,
        r#"
key(0xff57) # End -> 03_jpg.jpg
time.sleep(0.06)
key(0x0072) # 'r' -> Rotate CW
time.sleep(0.08)
"#,
    );
    let st_rot = env.query_status(bin);
    assert_eq!(st_rot["file"], p3.to_string_lossy().as_ref());
    assert_eq!(
        st_rot["image_size"],
        serde_json::json!([500, 800]),
        "Rotate CW should swap 800x500 -> 500x800"
    );

    // 5. Live XTest: Toggle Info panel ('i'), Filmstrip ('f'), Properties modal (Alt+Return -> Esc), Help/About (F1 -> Esc)
    send_xtest_script(
        &env.display,
        r#"
key(0x0069) # 'i'
key(0x0066) # 'f'
"#,
    );
    let st_panels = env.query_status(bin);
    assert_eq!(st_panels["info_panel"], true);
    assert_eq!(st_panels["filmstrip"], true);

    send_xtest_script(
        &env.display,
        r#"
key(0xff0d, mod_ks=0xffe9) # Alt+Return -> Properties modal
"#,
    );
    let st_props = env.query_status(bin);
    assert_eq!(st_props["modal"], "properties");

    send_xtest_script(
        &env.display,
        r#"
key(0xff1b) # Esc -> close modal
key(0xffbe) # F1 -> Help/About modal
"#,
    );
    let st_help = env.query_status(bin);
    assert_eq!(st_help["modal"], "help_about");

    send_xtest_script(
        &env.display,
        r#"
key(0xff1b) # Esc -> close Help/About
"#,
    );

    // 6. Clean quit via --quit -> persists exact window geometry to config.json!
    let q_out = env.base_cmd(bin).arg("--quit").output().unwrap();
    assert!(q_out.status.success());
    let wait_dl = Instant::now() + Duration::from_secs(3);
    while Instant::now() < wait_dl {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();

    let cfg_text = fs::read_to_string(env.tmp.join("home/.config/nfua/photoviewer/config.json"))
        .expect("config.json written on close");
    let cfg_json: Value = serde_json::from_str(&cfg_text).unwrap();
    let saved_geo = cfg_json["geometry"].as_array().expect("geometry array saved");
    assert_eq!(saved_geo.len(), 4);
    assert_eq!(saved_geo[0], 80);
    assert_eq!(saved_geo[1], 60);
    assert_eq!(saved_geo[2], 1000);
    assert_eq!(saved_geo[3], 680);

    // 7. Reopen WITHOUT --geometry -> must restore exact [80, 60, 1000, 680] with ZERO drift!
    let _ = fs::remove_file(&ready);
    let mut child2 = env
        .base_cmd(bin)
        .env("NFUA_PHOTOVIEWER_READY_FILE", &ready)
        .arg(&p1)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("reopen viewer");
    let dl2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl2 && !ready.exists() {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(ready.exists(), "reopened viewer did not signal ready");
    std::thread::sleep(Duration::from_millis(80));
    let st_reopen = env.query_status(bin);
    assert_eq!(
        st_reopen["geometry"],
        serde_json::json!([80, 60, 1000, 680]),
        "geometry must restore with zero drift"
    );
    let _ = env.base_cmd(bin).arg("--quit").output();
    let _ = child2.wait();
}

#[test]
fn test_delete_confirm_and_undo_and_animated_gif() {
    let env = XvfbEnv::start("delgif");
    let bin = env!("CARGO_BIN_EXE_nfua-photoviewer-rs");
    let pics = env.tmp.join("pics");
    let (p1, p2, _) = make_test_images(&pics);

    // Create a 2-frame animated GIF fixture
    let gif_path = pics.join("04_anim.gif");
    {
        let f = fs::File::create(&gif_path).unwrap();
        let mut enc = image::codecs::gif::GifEncoder::new(f);
        let f1 = image::Frame::from_parts(
            image::RgbaImage::from_pixel(64, 64, image::Rgba([255, 0, 0, 255])),
            0,
            0,
            image::Delay::from_numer_denom_ms(50, 1),
        );
        let f2 = image::Frame::from_parts(
            image::RgbaImage::from_pixel(64, 64, image::Rgba([0, 255, 0, 255])),
            0,
            0,
            image::Delay::from_numer_denom_ms(50, 1),
        );
        enc.encode_frames([f1, f2]).unwrap();
    }

    // Verify animated GIF opens cleanly via --bench-json
    let out = env
        .base_cmd(bin)
        .args(["--standalone", "--bench-json", "--hold-ms", "120"])
        .arg(&gif_path)
        .output()
        .unwrap();
    assert!(out.status.success());
    let gv: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(gv["format"], "GIF");
    assert_eq!(gv["width"], 64);
    assert_eq!(gv["height"], 64);

    // Live XTest: Delete confirmation -> Cancel keeps file, Delete -> Enter trashes file, Ctrl+Z restores it!
    let ready = env.tmp.join("ready_del.txt");
    let mut child = env
        .base_cmd(bin)
        .env("NFUA_PHOTOVIEWER_READY_FILE", &ready)
        .args(["--geometry", "900x600+40+40"])
        .arg(&p1)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer");
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && !ready.exists() {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(ready.exists());
    std::thread::sleep(Duration::from_millis(80));

    // Press Delete -> confirmation modal opens -> Esc cancels -> file still exists!
    send_xtest_script(
        &env.display,
        r#"
move(500, 500)
key(0xffff) # Delete
"#,
    );
    let st_confirm = env.query_status(bin);
    assert_eq!(st_confirm["modal"], "delete_confirm");
    send_xtest_script(&env.display, "key(0xff1b) # Esc\n");
    assert!(p1.exists(), "Esc on delete confirmation must keep file");

    // Press Delete -> Return confirms -> file moves to Trash & viewer advances to p2!
    send_xtest_script(
        &env.display,
        r#"
key(0xffff) # Delete
time.sleep(0.05)
key(0xff0d) # Return -> confirm delete
time.sleep(0.08)
"#,
    );
    assert!(!p1.exists(), "confirmed Delete must move file to Trash");
    let st_after_del = env.query_status(bin);
    assert_eq!(st_after_del["file"], p2.to_string_lossy().as_ref());

    // Press Ctrl+Z -> restores file from Trash!
    send_xtest_script(
        &env.display,
        r#"
key(0x007a, mod_ks=0xffe3) # Ctrl+Z
time.sleep(0.08)
"#,
    );
    assert!(p1.exists(), "Ctrl+Z must restore file from Trash");

    let _ = env.base_cmd(bin).arg("--quit").output();
    let _ = child.wait();
}

#[test]
fn test_media_discovery_24_of_24_parity_and_toggle_videos() {
    let env = XvfbEnv::start("parity24");
    let bin = env!("CARGO_BIN_EXE_nfua-photoviewer-rs");
    let dir = env.tmp.join("mixed_media");
    fs::create_dir_all(&dir).unwrap();

    let first_png = dir.join("01_first.png");
    image::RgbaImage::from_pixel(128, 96, image::Rgba([40, 120, 220, 255]))
        .save(&first_png)
        .unwrap();

    let extra_imgs = [
        "02.jpg", "03.jpeg", "04.gif", "05.webp", "06.svg", "07.bmp", "08.tif", "09.avif",
        "10.heic", "11.jxl", "12.psd", "13.cr2", "14.exr",
    ];
    let extra_vids = [
        "15.mov", "16.mp4", "17.mkv", "18.webm", "19.avi", "20.m4v", "21.wmv", "22.flv", "23.ts",
        "24.ogv",
    ];
    let non_media = ["notes.txt", "data.json"];
    for f in extra_imgs.iter().chain(extra_vids.iter()).chain(non_media.iter()) {
        fs::write(dir.join(f), b"fixture").unwrap();
    }

    let ready = env.tmp.join("ready_24.txt");
    let mut child = env
        .base_cmd(bin)
        .env("NFUA_PHOTOVIEWER_READY_FILE", &ready)
        .args(["--geometry", "900x600+40+40"])
        .arg(&first_png)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer");

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && !ready.exists() {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(ready.exists(), "viewer did not signal ready");
    std::thread::sleep(Duration::from_millis(80));

    let st_all = env.query_status(bin);
    assert_eq!(st_all["total"], 24, "must discover all 24/24 media files (14 images + 10 videos)");

    // Live toggle show_videos = false -> drops 10 videos immediately -> total == 14
    let out = env.base_cmd(bin).args(["--set", "show_videos", "false"]).output().unwrap();
    assert!(out.status.success());
    std::thread::sleep(Duration::from_millis(60));
    let st_imgs = env.query_status(bin);
    assert_eq!(st_imgs["total"], 14, "show_videos=false must list only the 14 images");

    // Live toggle show_videos = true -> restores 24/24
    let out = env.base_cmd(bin).args(["--set", "show_videos", "true"]).output().unwrap();
    assert!(out.status.success());
    std::thread::sleep(Duration::from_millis(60));
    let st_back = env.query_status(bin);
    assert_eq!(st_back["total"], 24, "show_videos=true must restore all 24 media files");

    let _ = env.base_cmd(bin).arg("--quit").output();
    let _ = child.wait();
}

#[test]
fn test_xdnd_v5_drag_and_drop_file_and_folder() {
    let env = XvfbEnv::start("xdnd");
    let bin = env!("CARGO_BIN_EXE_nfua-photoviewer-rs");
    let dir_a = env.tmp.join("folder_a");
    let dir_b = env.tmp.join("folder_b");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();

    let a1 = dir_a.join("a1.png");
    let b1 = dir_b.join("My Photo 2.png");
    let b2 = dir_b.join("b2.png");
    image::RgbaImage::from_pixel(160, 120, image::Rgba([220, 40, 40, 255])).save(&a1).unwrap();
    image::RgbaImage::from_pixel(320, 240, image::Rgba([40, 220, 60, 255])).save(&b1).unwrap();
    image::RgbaImage::from_pixel(200, 200, image::Rgba([40, 60, 220, 255])).save(&b2).unwrap();

    let ready = env.tmp.join("ready_xdnd.txt");
    let mut child = env
        .base_cmd(bin)
        .env("NFUA_PHOTOVIEWER_READY_FILE", &ready)
        .args(["--geometry", "900x600+50+50"])
        .arg(&a1)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer");

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && !ready.exists() {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(ready.exists());
    std::thread::sleep(Duration::from_millis(80));

    let send_xdnd_drop = |display: &str, path_to_drop: &Path| {
        let uri_encoded = path_to_drop
            .to_string_lossy()
            .replace(' ', "%20");
        let payload = format!("file://{uri_encoded}\r\n");
        let script = format!(
            r#"
import ctypes, time

libx11 = ctypes.CDLL("libX11.so.6")
libx11.XOpenDisplay.restype = ctypes.c_void_p
libx11.XOpenDisplay.argtypes = [ctypes.c_char_p]
libx11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
libx11.XDefaultRootWindow.restype = ctypes.c_ulong
libx11.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
libx11.XInternAtom.restype = ctypes.c_ulong
libx11.XCreateSimpleWindow.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int,
    ctypes.c_uint, ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_ulong
]
libx11.XCreateSimpleWindow.restype = ctypes.c_ulong
libx11.XQueryTree.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong,
    ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.c_ulong),
    ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)), ctypes.POINTER(ctypes.c_uint)
]
libx11.XGetWindowProperty.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_long, ctypes.c_long,
    ctypes.c_int, ctypes.c_ulong,
    ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.c_int),
    ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.c_ulong),
    ctypes.POINTER(ctypes.c_void_p)
]
libx11.XSetSelectionOwner.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong]
libx11.XChangeProperty.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong,
    ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_int
]
libx11.XSendEvent.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_long, ctypes.c_void_p]
libx11.XPending.argtypes = [ctypes.c_void_p]
libx11.XNextEvent.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
libx11.XFlush.argtypes = [ctypes.c_void_p]
libx11.XDestroyWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
libx11.XCloseDisplay.argtypes = [ctypes.c_void_p]

class XClientMessageEvent(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_int),
        ("serial", ctypes.c_ulong),
        ("send_event", ctypes.c_int),
        ("display", ctypes.c_void_p),
        ("window", ctypes.c_ulong),
        ("message_type", ctypes.c_ulong),
        ("format", ctypes.c_int),
        ("l", ctypes.c_long * 5),
    ]

class XSelectionRequestEvent(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_int),
        ("serial", ctypes.c_ulong),
        ("send_event", ctypes.c_int),
        ("display", ctypes.c_void_p),
        ("owner", ctypes.c_ulong),
        ("requestor", ctypes.c_ulong),
        ("selection", ctypes.c_ulong),
        ("target", ctypes.c_ulong),
        ("property", ctypes.c_ulong),
        ("time", ctypes.c_ulong),
    ]

class XSelectionEvent(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_int),
        ("serial", ctypes.c_ulong),
        ("send_event", ctypes.c_int),
        ("display", ctypes.c_void_p),
        ("requestor", ctypes.c_ulong),
        ("selection", ctypes.c_ulong),
        ("target", ctypes.c_ulong),
        ("property", ctypes.c_ulong),
        ("time", ctypes.c_ulong),
    ]

class XEvent(ctypes.Union):
    _fields_ = [
        ("type", ctypes.c_int),
        ("xclient", XClientMessageEvent),
        ("xselectionrequest", XSelectionRequestEvent),
        ("xselection", XSelectionEvent),
        ("pad", ctypes.c_long * 24),
    ]

dpy = libx11.XOpenDisplay(b"{disp}")
assert dpy, "XOpenDisplay failed"
root = libx11.XDefaultRootWindow(dpy)

def atom(name):
    return libx11.XInternAtom(dpy, name.encode(), 0)

XA_ATOM = 4
xdnd_aware = atom("XdndAware")
xdnd_enter = atom("XdndEnter")
xdnd_pos = atom("XdndPosition")
xdnd_status = atom("XdndStatus")
xdnd_drop = atom("XdndDrop")
xdnd_fin = atom("XdndFinished")
xdnd_sel = atom("XdndSelection")
xdnd_copy = atom("XdndActionCopy")
uri_list = atom("text/uri-list")

# Find Photo Viewer window advertising XdndAware == 5
r_ret = ctypes.c_ulong()
p_ret = ctypes.c_ulong()
children = ctypes.POINTER(ctypes.c_ulong)()
nchildren = ctypes.c_uint()
libx11.XQueryTree(dpy, root, ctypes.byref(r_ret), ctypes.byref(p_ret), ctypes.byref(children), ctypes.byref(nchildren))

target_win = 0
for i in range(nchildren.value):
    w = children[i]
    at = ctypes.c_ulong()
    af = ctypes.c_int()
    ni = ctypes.c_ulong()
    ba = ctypes.c_ulong()
    prop = ctypes.c_void_p()
    libx11.XGetWindowProperty(dpy, w, xdnd_aware, 0, 1, 0, XA_ATOM,
        ctypes.byref(at), ctypes.byref(af), ctypes.byref(ni), ctypes.byref(ba), ctypes.byref(prop))
    if ni.value >= 1 and prop.value:
        ver = ctypes.cast(prop, ctypes.POINTER(ctypes.c_ulong))[0]
        if ver == 5:
            target_win = w
            break
assert target_win != 0, "no window advertising XdndAware v5 found!"

src_win = libx11.XCreateSimpleWindow(dpy, root, 0, 0, 10, 10, 0, 0, 0)
libx11.XSetSelectionOwner(dpy, xdnd_sel, src_win, 0)
libx11.XFlush(dpy)

def send_cm(msg_type, l0, l1, l2, l3, l4):
    ev = XEvent()
    ev.xclient.type = 33 # ClientMessage
    ev.xclient.window = target_win
    ev.xclient.message_type = msg_type
    ev.xclient.format = 32
    ev.xclient.l[0] = l0
    ev.xclient.l[1] = l1
    ev.xclient.l[2] = l2
    ev.xclient.l[3] = l3
    ev.xclient.l[4] = l4
    libx11.XSendEvent(dpy, target_win, 0, 0, ctypes.byref(ev))
    libx11.XFlush(dpy)

# 1. XdndEnter (v5, offering text/uri-list)
send_cm(xdnd_enter, src_win, (5 << 24), uri_list, 0, 0)
# 2. XdndPosition
send_cm(xdnd_pos, src_win, 0, (200 << 16) | 200, 0, xdnd_copy)

got_status = False
dl = time.time() + 3.0
while time.time() < dl and not got_status:
    if libx11.XPending(dpy):
        ev = XEvent()
        libx11.XNextEvent(dpy, ctypes.byref(ev))
        if ev.type == 33 and ev.xclient.message_type == xdnd_status:
            assert (ev.xclient.l[1] & 1) == 1, f"XdndStatus did not accept drop: {{ev.xclient.l[1]}}"
            assert ev.xclient.l[4] == xdnd_copy, "XdndStatus action must be XdndActionCopy"
            got_status = True
    else:
        time.sleep(0.01)
assert got_status, "did not receive XdndStatus reply!"

# 3. XdndDrop
send_cm(xdnd_drop, src_win, 0, 0, 0, 0)

payload_bytes = {payload:?}.encode("utf-8")
got_finished = False
dl = time.time() + 3.0
while time.time() < dl and not got_finished:
    if libx11.XPending(dpy):
        ev = XEvent()
        libx11.XNextEvent(dpy, ctypes.byref(ev))
        if ev.type == 30: # SelectionRequest
            req = ev.xselectionrequest
            prop = req.property if req.property else req.target
            buf = ctypes.create_string_buffer(payload_bytes, len(payload_bytes))
            libx11.XChangeProperty(dpy, req.requestor, prop, req.target, 8, 0, buf, len(payload_bytes))
            sn = XEvent()
            sn.xselection.type = 31 # SelectionNotify
            sn.xselection.requestor = req.requestor
            sn.xselection.selection = req.selection
            sn.xselection.target = req.target
            sn.xselection.property = prop
            sn.xselection.time = req.time
            libx11.XSendEvent(dpy, req.requestor, 0, 0, ctypes.byref(sn))
            libx11.XFlush(dpy)
        elif ev.type == 33 and ev.xclient.message_type == xdnd_fin:
            assert (ev.xclient.l[1] & 1) == 1, "XdndFinished must report accepted=1"
            got_finished = True
    else:
        time.sleep(0.01)
assert got_finished, "did not receive XdndFinished reply!"

libx11.XDestroyWindow(dpy, src_win)
libx11.XCloseDisplay(dpy)
"#,
            disp = display,
            payload = payload,
        );
        let out = Command::new("python3")
            .args(["-c", &script])
            .output()
            .expect("run xdnd source");
        assert!(
            out.status.success(),
            "XDND source script failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };

    // Drop Folder B's image (with spaces -> %20) onto Photo Viewer!
    send_xdnd_drop(&env.display, &b1);
    std::thread::sleep(Duration::from_millis(120));
    let st_b = env.query_status(bin);
    assert_eq!(st_b["file"], b1.to_string_lossy().as_ref());
    assert_eq!(st_b["total"], 2);
    assert_eq!(st_b["image_size"], serde_json::json!([320, 240]));

    // Drop Folder A directory itself -> opens Folder A's first media file (`a1.png`)!
    send_xdnd_drop(&env.display, &dir_a);
    std::thread::sleep(Duration::from_millis(120));
    let st_a = env.query_status(bin);
    assert_eq!(st_a["file"], a1.to_string_lossy().as_ref());
    assert_eq!(st_a["total"], 1);

    let _ = env.base_cmd(bin).arg("--quit").output();
    let _ = child.wait();
}

#[test]
fn test_fast_held_right_left_navigation_never_sticks() {
    let env = XvfbEnv::start("fastnav");
    let bin = env!("CARGO_BIN_EXE_nfua-photoviewer-rs");
    let dir = env.tmp.join("burst20");
    fs::create_dir_all(&dir).unwrap();

    for i in 0..20u8 {
        let p = dir.join(format!("{i:02}_img.png"));
        image::RgbaImage::from_fn(640, 480, |x, y| {
            image::Rgba([
                ((x + i as u32 * 13) % 256) as u8,
                ((y + i as u32 * 7) % 256) as u8,
                i * 12,
                255,
            ])
        })
        .save(&p)
        .unwrap();
    }

    let first = dir.join("00_img.png");
    let ready = env.tmp.join("ready_fast.txt");
    let mut child = env
        .base_cmd(bin)
        .env("NFUA_PHOTOVIEWER_READY_FILE", &ready)
        .args(["--geometry", "900x600+40+40"])
        .arg(&first)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer");

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && !ready.exists() {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(ready.exists());
    std::thread::sleep(Duration::from_millis(80));

    // Simulate real X11 held Right auto-repeat wire sequence (initial KeyPress, then 14x
    // immediate KeyRelease+KeyPress auto-repeat pairs at ~66 Hz, then final KeyRelease)!
    let t0 = Instant::now();
    send_xtest_script(
        &env.display,
        r#"
move(400, 400)
kc_r = libx11.XKeysymToKeycode(dpy, 0xff53) # Right
libxtst.XTestFakeKeyEvent(dpy, kc_r, 1, 0)
libx11.XSync(dpy, 0)
for _ in range(14):
    time.sleep(0.015)
    libxtst.XTestFakeKeyEvent(dpy, kc_r, 0, 0)
    libxtst.XTestFakeKeyEvent(dpy, kc_r, 1, 0)
    libx11.XSync(dpy, 0)
libxtst.XTestFakeKeyEvent(dpy, kc_r, 0, 0)
libx11.XSync(dpy, 0)
time.sleep(0.15)
"#,
    );
    let elapsed_r = t0.elapsed();
    let st_r = env.query_status(bin);
    assert_eq!(st_r["index"], 15, "15 rapid Right presses must reach index 15 cleanly");
    assert_eq!(st_r["image_size"], serde_json::json!([640, 480]));
    assert!(
        elapsed_r < Duration::from_secs(3),
        "held Right navigation took too long: {elapsed_r:?}"
    );

    // Simulate real X11 held Left auto-repeat: 10 rapid consecutive Left presses back to index 5!
    send_xtest_script(
        &env.display,
        r#"
kc_l = libx11.XKeysymToKeycode(dpy, 0xff51) # Left
libxtst.XTestFakeKeyEvent(dpy, kc_l, 1, 0)
libx11.XSync(dpy, 0)
for _ in range(9):
    time.sleep(0.015)
    libxtst.XTestFakeKeyEvent(dpy, kc_l, 0, 0)
    libxtst.XTestFakeKeyEvent(dpy, kc_l, 1, 0)
    libx11.XSync(dpy, 0)
libxtst.XTestFakeKeyEvent(dpy, kc_l, 0, 0)
libx11.XSync(dpy, 0)
time.sleep(0.15)
"#,
    );
    let st_l = env.query_status(bin);
    assert_eq!(st_l["index"], 5, "10 rapid Left presses must return cleanly to index 5");
    assert_eq!(st_l["image_size"], serde_json::json!([640, 480]));

    let _ = env.base_cmd(bin).arg("--quit").output();
    let _ = child.wait();
}

#[test]
fn test_embedded_mpv_wid_video_lifecycle_and_reap() {
    let env = XvfbEnv::start("mpvvid");
    let bin = env!("CARGO_BIN_EXE_nfua-photoviewer-rs");
    let dir = env.tmp.join("vidfolder");
    fs::create_dir_all(&dir).unwrap();

    let img1 = dir.join("01_img.png");
    let vid2 = dir.join("02_clip.mov");
    let img3 = dir.join("03_img.png");
    image::RgbaImage::from_pixel(200, 150, image::Rgba([200, 80, 40, 255])).save(&img1).unwrap();
    fs::write(&vid2, b"mock quicktime video bytes").unwrap();
    image::RgbaImage::from_pixel(200, 150, image::Rgba([40, 180, 90, 255])).save(&img3).unwrap();

    // Deterministic mock mpv executable that records --wid & IPC commands
    let mpv_log = env.tmp.join("mpv_log.txt");
    let mock_mpv = env.tmp.join("mock_mpv.py");
    let mock_script = format!(
        r#"#!/usr/bin/env python3
import json, os, signal, socket, sys, time

log_path = {log:?}
with open(log_path, "a") as f:
    f.write("SPAWN " + " ".join(sys.argv[1:]) + "\n")

ipc_path = None
for a in sys.argv[1:]:
    if a.startswith("--input-ipc-server="):
        ipc_path = a.split("=", 1)[1]

running = True
def on_term(*_):
    global running
    running = False
signal.signal(signal.SIGTERM, on_term)

srv = None
if ipc_path:
    try:
        os.unlink(ipc_path)
    except OSError:
        pass
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(ipc_path)
    srv.listen(4)
    srv.settimeout(0.05)

paused = False
while running:
    if srv is None:
        time.sleep(0.05)
        continue
    try:
        conn, _ = srv.accept()
    except socket.timeout:
        continue
    except OSError:
        break
    with conn:
        data = conn.recv(4096).decode("utf-8", "ignore")
        for line in data.splitlines():
            line = line.strip()
            if not line:
                continue
            with open(log_path, "a") as f:
                f.write("IPC " + line + "\n")
            try:
                obj = json.loads(line)
            except Exception:
                continue
            cmd = obj.get("command") or []
            rid = obj.get("request_id")
            if cmd and cmd[0] == "quit":
                running = False
            elif len(cmd) >= 3 and cmd[0] == "set_property" and cmd[1] == "pause":
                paused = bool(cmd[2])
            elif len(cmd) >= 2 and cmd[0] == "get_property":
                val = 3.5 if cmd[1] == "time-pos" else (24.0 if cmd[1] == "duration" else paused)
                resp = json.dumps({{"data": val, "request_id": rid, "error": "success"}}) + "\n"
                try:
                    conn.sendall(resp.encode("utf-8"))
                except OSError:
                    pass
"#,
        log = mpv_log.to_string_lossy().as_ref(),
    );
    fs::write(&mock_mpv, mock_script).unwrap();
    fs::set_permissions(&mock_mpv, fs::Permissions::from_mode(0o755)).unwrap();

    let ready = env.tmp.join("ready_mpv.txt");
    let mut child = env
        .base_cmd(bin)
        .env("NFUA_PHOTOVIEWER_READY_FILE", &ready)
        .env("NFUA_PHOTOVIEWER_MPV", &mock_mpv)
        .args(["--geometry", "900x600+40+40"])
        .arg(&img1)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer");

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && !ready.exists() {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(ready.exists());
    std::thread::sleep(Duration::from_millis(80));

    let st0 = env.query_status(bin);
    assert_eq!(st0["total"], 3);
    assert_eq!(st0["is_video"], false);
    assert!(st0["mpv_pid"].is_null());

    // Press Right -> lands on 02_clip.mov -> spawns embedded mpv --wid!
    send_xtest_script(&env.display, "move(400, 400)\nkey(0xff53)\ntime.sleep(0.15)\n");
    let st_vid = env.query_status(bin);
    assert_eq!(st_vid["index"], 1);
    assert_eq!(st_vid["is_video"], true);
    assert_eq!(st_vid["mpv_alive"], true);
    let mpv_pid1 = st_vid["mpv_pid"].as_u64().expect("mpv_pid must be set on video");
    let mpv_wid1 = st_vid["mpv_wid"].as_u64().expect("mpv_wid must be set on video");
    assert!(mpv_wid1 > 0);
    assert!(Path::new(&format!("/proc/{mpv_pid1}")).exists(), "mock mpv PID must be alive");

    // Press Space (pause) and M (mute) -> sent via mpv JSON IPC!
    send_xtest_script(&env.display, "key(0x0020)\nkey(0x006d)\ntime.sleep(0.1)\n");
    let st_ctrl = env.query_status(bin);
    assert_eq!(st_ctrl["video_paused"], true);
    assert_eq!(st_ctrl["video_muted"], true);

    // Press Right -> leaves video onto 03_img.png -> mpv_pid1 MUST be killed & reaped!
    send_xtest_script(&env.display, "key(0xff53)\ntime.sleep(0.12)\n");
    let st_after = env.query_status(bin);
    assert_eq!(st_after["index"], 2);
    assert_eq!(st_after["is_video"], false);
    assert!(st_after["mpv_pid"].is_null());
    assert!(
        !Path::new(&format!("/proc/{mpv_pid1}")).exists(),
        "leaving video MUST kill and reap mpv PID {mpv_pid1} with 0 leaks!"
    );

    // Verify mock mpv received exact --wid and IPC commands
    let log_txt = fs::read_to_string(&mpv_log).expect("mock mpv log");
    assert!(
        log_txt.contains(&format!("--wid={mpv_wid1}")),
        "mock mpv must receive --wid={mpv_wid1}, got:\n{log_txt}"
    );
    assert!(log_txt.contains(r#""pause",true"#), "expected pause IPC in:\n{log_txt}");
    assert!(log_txt.contains(r#""mute",true"#), "expected mute IPC in:\n{log_txt}");

    // Navigate back onto video, then --quit -> second mpv PID MUST also be reaped!
    send_xtest_script(&env.display, "key(0xff51)\ntime.sleep(0.15)\n");
    let st_vid2 = env.query_status(bin);
    let mpv_pid2 = st_vid2["mpv_pid"].as_u64().expect("second mpv_pid");
    assert!(Path::new(&format!("/proc/{mpv_pid2}")).exists());

    let _ = env.base_cmd(bin).arg("--quit").output();
    let _ = child.wait();
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        !Path::new(&format!("/proc/{mpv_pid2}")).exists(),
        "quitting Photo Viewer MUST reap active mpv PID {mpv_pid2} with 0 leaks!"
    );
}

#[test]
fn test_menubar_flyover_file_open_view() {
    let env = XvfbEnv::start("flyover");
    let bin = env!("CARGO_BIN_EXE_nfua-photoviewer-rs");
    let (p1, _, _) = make_test_images(&env.tmp.join("pics"));
    let ready = env.tmp.join("ready_fly.txt");

    // Explicit logical 1000x680+80+60 -> at 200% scale on bare Xvfb, client origin is (160, 120)
    let mut child = env
        .base_cmd(bin)
        .env("NFUA_PHOTOVIEWER_READY_FILE", &ready)
        .args(["--geometry", "1000x680+80+60"])
        .arg(&p1)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer");

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && !ready.exists() {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(ready.exists());
    std::thread::sleep(Duration::from_millis(100));

    assert_eq!(env.query_status(bin)["info_panel"], false);

    // Click File ▾ -> glide horizontally over Open ▾ -> glide over View ▾ (ZERO extra clicks!)
    // -> move down into View dropdown row 0 ("Info panel") and click!
    // At 200% scale: TopBar y = 120..184 (center y=152).
    // Buttons: bx=12 (172..268 File), Open (~272..386), View (~390..498).
    // View dropdown opens at y = 120 + 6 + 52 = 178; row 0 ("Info panel") is at y ~ 188..240!
    send_xtest_script(
        &env.display,
        r#"
move(210, 152)
time.sleep(0.04)
button(1, True)
button(1, False)
time.sleep(0.08)
# Fly horizontally across Open -> View without clicking!
move(320, 152)
time.sleep(0.08)
move(440, 152)
time.sleep(0.08)
# Move down into View dropdown row 0 ("Info panel") and click!
move(440, 212)
time.sleep(0.06)
button(1, True)
button(1, False)
time.sleep(0.1)
"#,
    );

    let st_after = env.query_status(bin);
    assert_eq!(
        st_after["info_panel"], true,
        "Flying File -> Open -> View and clicking row 0 must toggle Info panel!"
    );

    let _ = env.base_cmd(bin).arg("--quit").output();
    let _ = child.wait();
}

#[test]
fn test_vanished_file_message_delete_skips_it_and_keypad_zoom() {
    // Manual-QA regressions (2026-12-03): a picture deleted by another program while its
    // folder is open is reported as missing (not "damaged"); Delete on it drops it from the
    // list and shows the next picture instead of failing; keypad +/- zoom like +/-.
    let env = XvfbEnv::start("vanish");
    let bin = env!("CARGO_BIN_EXE_nfua-photoviewer-rs");
    let pics = env.tmp.join("pics");
    let (p1, p2, p3) = make_test_images(&pics);

    let ready = env.tmp.join("ready_vanish.txt");
    let mut child = env
        .base_cmd(bin)
        .env("NFUA_PHOTOVIEWER_READY_FILE", &ready)
        .args(["--geometry", "900x600+40+40"])
        .arg(&p1)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer");
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && !ready.exists() {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(ready.exists());
    std::thread::sleep(Duration::from_millis(80));

    // Keypad + zooms in from fit, keypad - goes back.
    let st0 = env.query_status(bin);
    assert_eq!(st0["is_fit"], true);
    let fit = st0["zoom"].as_f64().unwrap();
    send_xtest_script(&env.display, "move(500, 500)\nkey(0xffab) # KP_Add\ntime.sleep(0.08)\n");
    let st_in = env.query_status(bin);
    assert!(
        st_in["zoom"].as_f64().unwrap() > fit + 0.01,
        "keypad + must zoom in: {st_in}"
    );
    send_xtest_script(&env.display, "key(0xffad) # KP_Subtract\ntime.sleep(0.08)\n");
    let st_out = env.query_status(bin);
    assert!(st_out["zoom"].as_f64().unwrap() < st_in["zoom"].as_f64().unwrap());
    send_xtest_script(&env.display, "key(0x0030) # 0 = fit\ntime.sleep(0.05)\n");

    // Another program deletes p2; navigate onto it.
    fs::remove_file(&p2).unwrap();
    send_xtest_script(&env.display, "key(0xff53) # Right\ntime.sleep(0.25)\n");
    let st_gone = env.query_status(bin);
    assert_eq!(st_gone["file"], p2.to_string_lossy().as_ref());
    assert!(st_gone["image_size"].is_null());
    assert_eq!(st_gone["total"], 3);

    // Delete -> Return on the vanished file drops it and shows p3.
    send_xtest_script(
        &env.display,
        r#"
key(0xffff) # Delete
time.sleep(0.05)
key(0xff0d) # Return -> confirm
time.sleep(0.25)
"#,
    );
    let st_after = env.query_status(bin);
    assert_eq!(st_after["modal"], "none");
    assert_eq!(st_after["total"], 2, "vanished file must leave the list: {st_after}");
    assert_eq!(st_after["file"], p3.to_string_lossy().as_ref());
    assert!(p1.exists() && p3.exists());

    let _ = env.base_cmd(bin).arg("--quit").output();
    let _ = child.wait();
}

#[test]
fn test_missing_broken_link_and_fifo_show_their_own_error_never_a_neighbour() {
    // Regression: asked to open a missing file, a dangling symlink or a FIFO, the
    // viewer showed `00_corrupt.png` from the same folder under the requested name.
    let env = XvfbEnv::start("requested");
    let bin = env!("CARGO_BIN_EXE_nfua-photoviewer-rs");
    let pics = env.tmp.join("pics");
    let (p1, _, _) = make_test_images(&pics);
    fs::write(pics.join("00_corrupt.png"), b"\x89PNG\r\n\x1a\n broken").unwrap();
    let missing = pics.join("missing.png");
    let dangling = pics.join("dangling.png");
    std::os::unix::fs::symlink(pics.join("nowhere.png"), &dangling).unwrap();
    let fifo = pics.join("fifo.png");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: valid C string.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);

    for (req, words) in [(&missing, "can't find"), (&dangling, "no longer exists"), (&fifo, "not a file")] {
        let ready = env.tmp.join("ready_requested.txt");
        let _ = fs::remove_file(&ready);
        let mut child = env
            .base_cmd(bin)
            .env("NFUA_PHOTOVIEWER_READY_FILE", &ready)
            .args(["--geometry", "900x600+40+40"])
            .arg(req)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn viewer");
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl && !ready.exists() {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(ready.exists(), "{req:?}: the viewer starts at once (never blocks on a FIFO)");
        std::thread::sleep(Duration::from_millis(80));
        let st = env.query_status(bin);
        assert_eq!(st["file"], req.to_string_lossy().as_ref(), "{st}");
        assert!(st["image_size"].is_null(), "{st}");
        assert!(st["error"].as_str().unwrap_or("").contains(words), "{req:?}: {st}");
        // Arrows still walk the folder afterwards.
        send_xtest_script(&env.display, "move(500, 500)\nkey(0xff53) # Right\ntime.sleep(0.3)\n");
        let st2 = env.query_status(bin);
        assert_ne!(st2["file"], st["file"], "Right moves on: {st2}");
        let _ = env.base_cmd(bin).arg("--quit").output();
        let _ = child.wait();
    }
    assert!(p1.exists());
}

#[test]
fn test_annotate_highlight_per_slide_persistence_save_overwrite_and_close_guard() {
    let env = XvfbEnv::start("annotate");
    let bin = env!("CARGO_BIN_EXE_nfua-photoviewer-rs");
    let pics = env.tmp.join("pics");
    fs::create_dir_all(&pics).unwrap();

    // Two distinct 800x600 solid-color PNG slides inside `/tmp/nfua-rust-lab-*`
    let p1 = pics.join("slide1.png");
    let p2 = pics.join("slide2.png");
    let img1 = image::RgbaImage::from_pixel(800, 600, image::Rgba([36, 48, 72, 255]));
    let img2 = image::RgbaImage::from_pixel(800, 600, image::Rgba([44, 62, 54, 255]));
    img1.save(&p1).unwrap();
    img2.save(&p2).unwrap();
    let p2_orig_bytes = fs::read(&p2).unwrap();

    let ready = env.tmp.join("ready_annot.txt");
    // Logical 1000x700+80+60 at 200% scale -> physical 2000x1400 at (160, 120).
    // TopBar: y=120..184 (64px). MarkupBar (when ON): y=184..260 (76px, center y=222).
    // BottomBar: y=1412..1520 (108px).
    // Canvas (when Markup ON): x=160..2160, y=260..1412 (2000x1152).
    // 800x600 image in 2000x1152 canvas at fit=1.0: ox=160+600=760, oy=260+276=536 -> (760..1560, 536..1136).
    let mut child = env
        .base_cmd(bin)
        .env("NFUA_PHOTOVIEWER_READY_FILE", &ready)
        .args(["--geometry", "1000x700+80+60"])
        .arg(&p1)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer");

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && !ready.exists() {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(ready.exists(), "viewer ready");
    std::thread::sleep(Duration::from_millis(100));

    let st0 = env.query_status(bin);
    assert_eq!(st0["annotate_mode"], false);
    assert_eq!(st0["annot_dirty"], false);
    assert_eq!(st0["annot_dirty_slides"], 0);

    // 1. Toggle Markup ON via 'H' -> default Highlighter (Yellow), draw horizontal highlight across slide1
    send_xtest_script(
        &env.display,
        r#"
move(1160, 836)
key(0x0068) # 'h' toggles annotate mode ON
time.sleep(0.08)
# Draw yellow highlighter stroke across center of slide1 (img y ~ 200 -> screen y ~ 736)
move(860, 736)
button(1, True)
for x in range(860, 1461, 40):
    move(x, 736)
    time.sleep(0.01)
button(1, False)
time.sleep(0.08)
"#,
    );
    let st_hl = env.query_status(bin);
    assert_eq!(st_hl["annotate_mode"], true, "{st_hl}");
    assert_eq!(st_hl["annot_tool"], "highlighter", "{st_hl}");
    assert_eq!(st_hl["annot_strokes"], 1, "{st_hl}");
    assert_eq!(st_hl["annot_dirty"], true, "{st_hl}");
    assert_eq!(st_hl["annot_dirty_slides"], 1, "{st_hl}");

    // 2. Click Arrow tool on MarkupBar (index 2 of 5 tools), draw red arrow on slide1
    // MarkupBar width at 200% (~1300px centered in 2000px starting at x=160 -> bar center x=1160).
    // Let's compute exact tool click x dynamically or click via tool layout:
    // Actually we can verify tool switched via IPC! Let's probe Arrow button x:
    // At 200% scale: tool_w=60, gap=6 -> tools_w=324, sep=22, colors_w=7*48+6*4=360, sep=22,
    // sizes_w=3*52+4=160, sep=22, acts_w=56*2+12+clear(~92)+12+save(~136) ~= 364.
    // inner_w ~= 324+22+360+22+160+22+364 = 1274 -> start_x = 160 + (2000-1274)/2 = 523.
    // Tool 0 (Highlighter): 523..583, Tool 1 (Pen): 589..649, Tool 2 (Arrow): 655..715, Tool 3 (Rect): 721..781.
    send_xtest_script(
        &env.display,
        r#"
move(685, 222) # Arrow tool button
time.sleep(0.04)
button(1, True)
button(1, False)
time.sleep(0.06)
# Draw red arrow on slide1 (img y ~ 400 -> screen y ~ 936)
move(900, 936)
button(1, True)
move(1360, 936)
time.sleep(0.04)
button(1, False)
time.sleep(0.08)
"#,
    );
    let st_s1 = env.query_status(bin);
    assert_eq!(st_s1["annot_tool"], "arrow", "{st_s1}");
    assert_eq!(st_s1["annot_strokes"], 2, "slide1 should have highlight + arrow: {st_s1}");
    assert_eq!(st_s1["annot_dirty_slides"], 1);

    // 3. Navigate Next -> slide2.png, pick Rect tool + Green swatch (swatch index 2), draw green rect
    // Tool 3 (Rect): 721..781 (center ~751).
    // Colors start at 523 + 324 + 22 = 869: swatch 0 (Red) 869..917, swatch 1 (Yellow) 921..969, swatch 2 (Green) 973..1021 (center ~997).
    send_xtest_script(
        &env.display,
        r#"
key(0xff53) # Right -> slide2.png
time.sleep(0.22)
move(751, 222) # Rect tool
time.sleep(0.04)
button(1, True)
button(1, False)
time.sleep(0.05)
move(997, 222) # Green color swatch
time.sleep(0.04)
button(1, True)
button(1, False)
time.sleep(0.05)
# Draw green rectangle on slide2
move(920, 680)
button(1, True)
move(1320, 980)
time.sleep(0.04)
button(1, False)
time.sleep(0.08)
"#,
    );
    let st_s2 = env.query_status(bin);
    assert_eq!(st_s2["file"], p2.to_string_lossy().as_ref(), "{st_s2}");
    assert_eq!(st_s2["annot_tool"], "rect", "{st_s2}");
    assert_eq!(st_s2["annot_strokes"], 1, "slide2 should have 1 rect stroke: {st_s2}");
    assert_eq!(st_s2["annot_dirty"], true);
    assert_eq!(st_s2["annot_dirty_slides"], 2, "both slides dirty: {st_s2}");

    // 4. Back & forth navigation: slide2 -> slide1 -> slide2 -> slide1 preserves EVERY slide's strokes!
    send_xtest_script(&env.display, "key(0xff51) # Left -> slide1\ntime.sleep(0.18)\n");
    let st_back1 = env.query_status(bin);
    assert_eq!(st_back1["file"], p1.to_string_lossy().as_ref());
    assert_eq!(st_back1["annot_strokes"], 2, "slide1 sketches preserved: {st_back1}");
    assert_eq!(st_back1["annot_dirty"], true);
    assert_eq!(st_back1["annot_dirty_slides"], 2);

    send_xtest_script(&env.display, "key(0xff53) # Right -> slide2\ntime.sleep(0.18)\n");
    let st_back2 = env.query_status(bin);
    assert_eq!(st_back2["file"], p2.to_string_lossy().as_ref());
    assert_eq!(st_back2["annot_strokes"], 1, "slide2 sketches preserved: {st_back2}");
    assert_eq!(st_back2["annot_dirty"], true);

    // 5. Back to slide1 -> Ctrl+S overwrites slide1.png on disk while slide2.png stays untouched on disk & dirty in memory!
    send_xtest_script(
        &env.display,
        r#"
key(0xff51) # Left -> slide1
time.sleep(0.18)
key(0x0073, 0xffe3) # Ctrl+S
time.sleep(0.25)
"#,
    );
    let st_saved = env.query_status(bin);
    assert_eq!(st_saved["file"], p1.to_string_lossy().as_ref());
    assert_eq!(st_saved["annot_dirty"], false, "slide1 cleared after save: {st_saved}");
    assert_eq!(st_saved["annot_strokes"], 0);
    assert_eq!(st_saved["annot_dirty_slides"], 1, "slide2 MUST remain dirty in memory: {st_saved}");

    // Verify slide1.png pixels on disk have BOTH yellow highlight (at img y=200) and red arrow (at img y=400)
    let saved_img1 = image::open(&p1).expect("reopen saved slide1.png").to_rgba8();
    let hl_px = saved_img1.get_pixel(400, 200);
    assert!(
        hl_px[0] > 100 && hl_px[1] > 100 && hl_px[2] < 100,
        "slide1.png on disk must contain translucent yellow highlight at (400,200), got {hl_px:?}"
    );
    let arr_px = saved_img1.get_pixel(350, 400);
    assert!(
        arr_px[0] > 200 && arr_px[1] < 40 && arr_px[2] < 60,
        "slide1.png on disk must contain opaque red arrow at (350,400), got {arr_px:?}"
    );
    // Verify slide2.png on disk is still byte-for-byte untouched!
    assert_eq!(fs::read(&p2).unwrap(), p2_orig_bytes, "slide2.png on disk must remain untouched");

    // 6. Navigate to slide2 -> verify unsaved green rect is STILL intact, test Undo/Redo, and test Unsaved Close Guard!
    send_xtest_script(&env.display, "key(0xff53) # Right -> slide2\ntime.sleep(0.18)\n");
    let st_s2_still = env.query_status(bin);
    assert_eq!(st_s2_still["annot_strokes"], 1);
    assert_eq!(st_s2_still["annot_dirty"], true);

    // Ctrl+Z undoes sketch stroke; Ctrl+Y redoes it
    send_xtest_script(&env.display, "key(0x007a, 0xffe3) # Ctrl+Z\ntime.sleep(0.08)\n");
    let st_undone = env.query_status(bin);
    assert_eq!(st_undone["annot_strokes"], 0, "Ctrl+Z must undo sketch stroke: {st_undone}");
    assert_eq!(st_undone["annot_can_redo"], true);

    send_xtest_script(&env.display, "key(0x0079, 0xffe3) # Ctrl+Y\ntime.sleep(0.08)\n");
    let st_redone = env.query_status(bin);
    assert_eq!(st_redone["annot_strokes"], 1, "Ctrl+Y must redo sketch stroke: {st_redone}");
    assert_eq!(st_redone["annot_dirty"], true);

    // Ctrl+W with dirty slide2 must open UnsavedAnnotations modal instead of losing data!
    send_xtest_script(&env.display, "key(0x0077, 0xffe3) # Ctrl+W\ntime.sleep(0.12)\n");
    let st_modal = env.query_status(bin);
    assert_eq!(
        st_modal["modal"], "unsaved_annotations",
        "closing with dirty slide must open unsaved_annotations guard modal: {st_modal}"
    );
    // Esc dismisses modal cleanly without quitting
    send_xtest_script(&env.display, "key(0xff1b) # Esc\ntime.sleep(0.08)\n");
    let st_dismissed = env.query_status(bin);
    assert_eq!(st_dismissed["modal"], "none");

    let _ = env.base_cmd(bin).arg("--quit").output();
    let _ = child.wait();
}
