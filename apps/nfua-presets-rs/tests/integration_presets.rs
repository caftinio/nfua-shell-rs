use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static NEXT_DISP: AtomicU32 = AtomicU32::new(270);

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, SK};
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, GrabStatus, MapState};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

struct HiddenXvfb {
    display: String,
    xvfb: Child,
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    state: PathBuf,
    runtime: PathBuf,
    daemon: Option<Child>,
}

impl HiddenXvfb {
    fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "nfua-rust-lab-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = root.join("config");
        let state = root.join("state");
        let runtime = root.join("runtime");
        fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
        fs::create_dir_all(cfg.join("nfua/presets")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            cfg.join("nfua/shell/theme.json"),
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

        let mut picked = None;
        for _ in 0..20 {
            let n = NEXT_DISP.fetch_add(1, Ordering::Relaxed);
            if n > 289 {
                break;
            }
            let lock = format!("/tmp/.X{n}-lock");
            let sock = format!("/tmp/.X11-unix/X{n}");
            if Path::new(&lock).exists() || Path::new(&sock).exists() {
                continue;
            }
            let disp = format!(":{n}");
            let mut child = Command::new("prlimit")
                .args([
                    "--core=1:1",
                    "Xvfb",
                    &disp,
                    "-noreset",
                    "-screen",
                    "0",
                    "3840x2160x24",
                    "-dpi",
                    "96",
                    "-nolisten",
                    "tcp",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn Xvfb");
            let dl = Instant::now() + Duration::from_secs(3);
            let mut ready = false;
            while Instant::now() < dl {
                if Path::new(&sock).exists() {
                    ready = true;
                    break;
                }
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if ready {
                picked = Some((disp, child));
                break;
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let (display, xvfb) = picked.expect("no free Xvfb display in :270..:274");
        Self {
            display,
            xvfb,
            root,
            home,
            cfg,
            state,
            runtime,
            daemon: None,
        }
    }

    fn sock(&self) -> PathBuf {
        self.runtime.join("presets-test.sock")
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-presets-rs"));
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &self.display)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_RUNTIME_DIR", &self.runtime);
        nfua_common_rs::test_env::command_with_scale(&mut c, "2")
            .env("QT_SCALE_FACTOR", "2")
            .env("NFUA_PRESETS_SERVER", self.sock())
            .env("NFUA_HARNESS", "1")
            .env("NFUA_PRESETS_FENCE", &self.root)
            .env("NFUA_PRESETS_REFRESH", "160")
            .env("NFUA_PRESETS_VRR", "0")
            .env("NFUA_PRESETS_TEST", "1")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c
    }

    fn spawn_daemon(&mut self) {
        let child = self
            .cmd()
            .args(["--daemon", "--force"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-presets-rs");
        self.daemon = Some(child);
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if ipc::ask(&self.sock(), "PING", Duration::from_millis(300))
                == AskResult::Reply("OK".into())
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("daemon never answered PING");
    }

    fn status(&self) -> Value {
        let AskResult::Reply(s) = ipc::ask(&self.sock(), "STATUS", Duration::from_secs(2)) else {
            panic!("STATUS failed");
        };
        serde_json::from_str(&s).unwrap()
    }
}

impl Drop for HiddenXvfb {
    fn drop(&mut self) {
        if let Some(mut d) = self.daemon.take() {
            let _ = ipc::ask(&self.sock(), "QUIT", Duration::from_secs(1));
            let dl = Instant::now() + Duration::from_secs(1);
            while Instant::now() < dl {
                if d.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            let _ = d.kill();
            let _ = d.wait();
        }
        let xpid = self.xvfb.id() as libc::pid_t;
        if xpid > 1 {
            unsafe {
                libc::kill(xpid, libc::SIGTERM);
            }
            let dl = Instant::now() + Duration::from_secs(1);
            while Instant::now() < dl {
                if self.xvfb.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        let _ = self.xvfb.kill();
        let _ = self.xvfb.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn find_keycode(conn: &RustConnection, target_sym: u32) -> u8 {
    let min = conn.setup().min_keycode;
    let max = conn.setup().max_keycode;
    let map = conn
        .get_keyboard_mapping(min, max - min + 1)
        .unwrap()
        .reply()
        .unwrap();
    let per = map.keysyms_per_keycode as usize;
    for (idx, chunk) in map.keysyms.chunks_exact(per).enumerate() {
        if chunk.first().copied() == Some(target_sym) {
            return min + idx as u8;
        }
    }
    panic!("keysym 0x{target_sym:x} not found in keymap");
}

fn xtest_click(conn: &RustConnection, root: u32, x: i16, y: i16) {
    conn.xtest_fake_input(6, 0, 0, root, x, y, 0).unwrap(); // MotionNotify
    conn.xtest_fake_input(4, 1, 0, root, x, y, 0).unwrap(); // ButtonPress 1
    conn.xtest_fake_input(5, 1, 0, root, x, y, 0).unwrap(); // ButtonRelease 1
    conn.flush().unwrap();
}

fn xtest_key(conn: &RustConnection, root: u32, kc: u8) {
    conn.xtest_fake_input(2, kc, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, kc, 0, root, 0, 0, 0).unwrap();
    conn.flush().unwrap();
}

fn xtest_ctrl_key(conn: &RustConnection, root: u32, ctrl_kc: u8, kc: u8) {
    conn.xtest_fake_input(2, ctrl_kc, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(2, kc, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, kc, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, ctrl_kc, 0, root, 0, 0, 0).unwrap();
    conn.flush().unwrap();
}

fn rect_center_screen(gx: i16, gy: i16, r: &Value) -> (i16, i16) {
    let rx = r[0].as_i64().expect("rect x") as i16;
    let ry = r[1].as_i64().expect("rect y") as i16;
    let rw = r[2].as_i64().expect("rect w") as i16;
    let rh = r[3].as_i64().expect("rect h") as i16;
    (gx + rx + rw / 2, gy + ry + rh / 2)
}

fn find_mapped_window(
    conn: &RustConnection,
    root: u32,
    min_w: u16,
    min_h: u16,
) -> Option<(u32, i16, i16, u16, u16)> {
    let tree = conn.query_tree(root).unwrap().reply().unwrap();
    let mut found = None;
    for w in tree.children {
        if let Ok(ck) = conn.get_window_attributes(w) {
            if let Ok(attr) = ck.reply() {
                if attr.map_state == MapState::VIEWABLE {
                    if let Ok(g) = conn.get_geometry(w).unwrap().reply() {
                        if g.width >= min_w && g.height >= min_h {
                            found = Some((w, g.x, g.y, g.width, g.height));
                        }
                    }
                }
            }
        }
    }
    found
}

fn rects_contain(rects: &[x11rb::protocol::xproto::Rectangle], x: i16, y: i16) -> bool {
    rects
        .iter()
        .any(|r| x >= r.x && y >= r.y && x < r.x + r.width as i16 && y < r.y + r.height as i16)
}

#[test]
fn test_presets_wheel_xshape_raii_ungrab_and_xtest_keys() {
    let mut env = HiddenXvfb::start("presets-wheel");
    env.spawn_daemon();

    // 1. Open wheel & verify grab + paint + circular XShape mask (zero dark corners!)
    assert_eq!(
        ipc::ask(&env.sock(), "WHEEL", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    let st = env.status();
    assert_eq!(st["wheel"]["visible"], Value::Bool(true));
    assert_eq!(st["wheel"]["grab_keyboard"], Value::Bool(true));
    assert!(st["wheel"]["paints"].as_u64().unwrap_or(0) >= 1);

    let (c2, s2) = RustConnection::connect(Some(&env.display)).unwrap();
    let root2 = c2.setup().roots[s2].root;
    let (wheel_win, _wx, _wy, ww, wh) =
        find_mapped_window(&c2, root2, 600, 600).expect("wheel window must be mapped");
    assert_eq!((ww, wh), (720, 720), "200% HiDPI wheel must be 720x720");
    let sr = shape::get_rectangles(&c2, wheel_win, SK::BOUNDING)
        .unwrap()
        .reply()
        .unwrap();
    assert!(
        rects_contain(&sr.rectangles, 360, 360),
        "circular XShape mask must cover wheel center"
    );
    for &(cx, cy) in &[(0i16, 0i16), (719, 0), (0, 719), (719, 719)] {
        assert!(
            !rects_contain(&sr.rectangles, cx, cy),
            "corner ({cx},{cy}) must be clipped out by circular XShape mask"
        );
    }

    // 2. Live X11 XTest key '1' selects Max FPS and releases grab via RAII Drop
    let kc_1 = find_keycode(&c2, b'1' as u32);
    xtest_key(&c2, root2, kc_1);
    std::thread::sleep(Duration::from_millis(120));

    let st2 = env.status();
    assert_eq!(st2["wheel"]["visible"], Value::Bool(false));
    assert_eq!(st2["wheel"]["last"], json!(["chosen", "max-fps"]));

    // Verify keyboard grab is truly released
    let g = c2
        .grab_keyboard(false, root2, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(g.status, GrabStatus::SUCCESS, "RAII WheelGrabGuard must release grab");
    let _ = c2.ungrab_keyboard(x11rb::CURRENT_TIME);

    // 2b. MouseUp: a press on one blade released on another drops the click
    //     (wheel stays open); press + release on the same blade chooses it.
    //     The wheel opens centred on the pointer (screen centre here).
    let (c3, s3) = RustConnection::connect(Some(&env.display)).unwrap();
    let root3 = c3.setup().roots[s3].root;
    c3.xtest_fake_input(6, 0, 0, root3, 1920, 1080, 0).unwrap();
    c3.flush().unwrap();
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        ipc::ask(&env.sock(), "WHEEL", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    std::thread::sleep(Duration::from_millis(80));
    // Press on the bottom blade (Normal), drag to the top-left blade, release there.
    c3.xtest_fake_input(6, 0, 0, root3, 1920, 1280, 0).unwrap();
    c3.xtest_fake_input(4, 1, 0, root3, 1920, 1280, 0).unwrap();
    c3.xtest_fake_input(6, 0, 0, root3, 1760, 980, 0).unwrap();
    c3.xtest_fake_input(5, 1, 0, root3, 1760, 980, 0).unwrap();
    c3.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let st_drag = env.status();
    assert_eq!(st_drag["wheel"]["visible"], Value::Bool(true), "drag-off keeps the wheel open");
    assert_eq!(st_drag["wheel"]["last"], json!(["drag-off", ""]));
    // A clean click on the bottom blade chooses Normal on the release.
    c3.xtest_fake_input(6, 0, 0, root3, 1920, 1280, 0).unwrap();
    c3.xtest_fake_input(4, 1, 0, root3, 1920, 1280, 0).unwrap();
    c3.flush().unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(env.status()["wheel"]["visible"], Value::Bool(true), "nothing happens on the press");
    c3.xtest_fake_input(5, 1, 0, root3, 1920, 1280, 0).unwrap();
    c3.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let st_click = env.status();
    assert_eq!(st_click["wheel"]["visible"], Value::Bool(false));
    assert_eq!(st_click["wheel"]["last"], json!(["chosen", "normal"]));
    // --status reports state.json (nothing applied in test mode), not the daemon's guess.
    assert_eq!(st_click["active"], Value::Null);
    assert_eq!(st_click["wheel_active"], json!("normal"));

    // 3. Re-open wheel at screen center & click the center hub Edit pill -> opens Visual Customizer
    c3.xtest_fake_input(6, 0, 0, root3, 1920, 1080, 0).unwrap();
    c3.flush().unwrap();
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        ipc::ask(&env.sock(), "WHEEL", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    std::thread::sleep(Duration::from_millis(80));
    // Hub Edit pill sits at (center_x, center_y + 23 * 2 = 1080 + 46 = 1126)
    xtest_click(&c3, root3, 1920, 1126);
    std::thread::sleep(Duration::from_millis(200));
    let st_edit = env.status();
    assert_eq!(st_edit["wheel"]["visible"], Value::Bool(false), "Edit click closes wheel");
    assert_eq!(st_edit["visible"], Value::Bool(true), "Edit click opens Configurator");
    assert_eq!(st_edit["editor"]["tab"], json!("wheel"));
    assert_eq!(
        ipc::ask(&env.sock(), "CLOSE-EDITOR", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );

    // 4. Re-open wheel & CANCEL
    assert_eq!(
        ipc::ask(&env.sock(), "WHEEL", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "CANCEL", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    assert_eq!(env.status()["wheel"]["visible"], Value::Bool(false));

    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

#[test]
fn test_configurator_live_xtest_interactions_and_geom_save() {
    let mut env = HiddenXvfb::start("presets-cfg");
    env.spawn_daemon();

    // Open Configurator on Wheel tab
    assert_eq!(
        ipc::ask(&env.sock(), "EDIT wheel", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    std::thread::sleep(Duration::from_millis(150));
    let st = env.status();
    assert_eq!(st["visible"], Value::Bool(true));
    assert_eq!(st["editor"]["tab"], json!("wheel"));
    assert_eq!(st["editor"]["presets"].as_array().unwrap().len(), 3);

    // Locate the Configurator window on Xvfb to compute exact screen coordinates
    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;
    let (_ed_win, gx, gy, gw, gh) =
        find_mapped_window(&conn, root, 1500, 1000).expect("Configurator window must be mapped");
    assert_eq!(gw, 2280, "Default 200% HiDPI width = 1140 * 2");
    assert_eq!(gh, 1480, "Default 200% HiDPI height = 740 * 2");

    if let Ok(dir) = std::env::var("NFUA_PRESETS_CFG_PREVIEW_DIR") {
        if !dir.is_empty() {
            let p = Path::new(&dir);
            let _ = fs::create_dir_all(p);
            let shot_cmd = format!("SHOT {}", p.join("presets_cfg_wheel.png").display());
            assert_eq!(
                ipc::ask(&env.sock(), &shot_cmd, Duration::from_secs(3)),
                AskResult::Reply("OK".into())
            );
        }
    }

    // Click "+ Add Slice" pill button in right slice bar using live ui_rects
    let add_r = &st["editor"]["ui_rects"]["add_slice"];
    let (ax, ay) = rect_center_screen(gx, gy, add_r);
    xtest_click(&conn, root, ax, ay);
    std::thread::sleep(Duration::from_millis(150));
    let st_add = env.status();
    assert_eq!(
        st_add["editor"]["presets"].as_array().unwrap().len(),
        4,
        "Clicking + Add Slice via XTest must append Slice 4"
    );
    assert_eq!(st_add["editor"]["changed"], Value::Bool(true));

    // Click Neon Cyan rim swatch (#00e5ff), FPS 60 pill, and V-Sync On pill visually via XTest!
    let (sw_x, sw_y) = rect_center_screen(gx, gy, &st_add["editor"]["ui_rects"]["swatch_2"]);
    xtest_click(&conn, root, sw_x, sw_y);
    std::thread::sleep(Duration::from_millis(100));
    let st_sw = env.status();
    assert_eq!(st_sw["editor"]["current_preset"]["colour"], json!("#00e5ff"));

    let (fx, fy) = rect_center_screen(gx, gy, &st_sw["editor"]["ui_rects"]["fps_60"]);
    xtest_click(&conn, root, fx, fy);
    std::thread::sleep(Duration::from_millis(100));
    let st_fps = env.status();
    assert_eq!(st_fps["editor"]["current_preset"]["settings"]["fps_cap"], json!(60));

    let (vx, vy) = rect_center_screen(gx, gy, &st_fps["editor"]["ui_rects"]["vsync_on"]);
    xtest_click(&conn, root, vx, vy);
    std::thread::sleep(Duration::from_millis(100));
    let st_vs = env.status();
    assert_eq!(st_vs["editor"]["current_preset"]["settings"]["vsync"], Value::Bool(true));

    // Press Ctrl+S or Save & Apply via XTest to save settings.json cleanly inside test fence
    let (sax, say) = rect_center_screen(gx, gy, &st_vs["editor"]["ui_rects"]["save_apply"]);
    xtest_click(&conn, root, sax, say);
    std::thread::sleep(Duration::from_millis(150));
    let st_saved = env.status();
    assert_eq!(st_saved["editor"]["changed"], Value::Bool(false));
    assert!(
        st_saved["editor"]["status"].as_str().unwrap_or("").starts_with("Saved"),
        "expected Saved status, got {:?}",
        st_saved["editor"]["status"]
    );
    let saved_txt = fs::read_to_string(env.cfg.join("nfua/presets/settings.json")).unwrap();
    let saved_json: Value = serde_json::from_str(&saved_txt).unwrap();
    assert_eq!(saved_json["presets"].as_array().unwrap().len(), 4);

    // Verify Ctrl+S also saves cleanly after making another change
    let (u_x, u_y) = rect_center_screen(gx, gy, &st_saved["editor"]["ui_rects"]["fps_uncapped"]);
    xtest_click(&conn, root, u_x, u_y);
    std::thread::sleep(Duration::from_millis(80));
    let kc_ctrl = find_keycode(&conn, 0xffe3); // XK_Control_L
    let kc_s = find_keycode(&conn, b's' as u32);
    xtest_ctrl_key(&conn, root, kc_ctrl, kc_s);
    std::thread::sleep(Duration::from_millis(150));
    let st_saved2 = env.status();
    assert_eq!(st_saved2["editor"]["changed"], Value::Bool(false));
    assert_eq!(st_saved2["editor"]["status"], json!("Saved"));

    // Switch to Start button tab
    assert_eq!(
        ipc::ask(&env.sock(), "EDIT start", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    std::thread::sleep(Duration::from_millis(150));
    let st_start = env.status();
    assert_eq!(st_start["editor"]["tab"], json!("start"));
    assert_eq!(st_start["editor"]["start"]["patterns"].as_array().unwrap().len(), 5);
    if let Ok(dir) = std::env::var("NFUA_PRESETS_CFG_PREVIEW_DIR") {
        if !dir.is_empty() {
            let p = Path::new(&dir);
            let shot_cmd = format!("SHOT {}", p.join("presets_cfg_start.png").display());
            assert_eq!(
                ipc::ask(&env.sock(), &shot_cmd, Duration::from_secs(3)),
                AskResult::Reply("OK".into())
            );
        }
    }

    // Close editor and verify WindowGeomStore persisted windows.json
    assert_eq!(
        ipc::ask(&env.sock(), "CLOSE-EDITOR", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    std::thread::sleep(Duration::from_millis(80));
    let win_json = env.cfg.join("nfua/presets/windows.json");
    assert!(win_json.is_file(), "WindowGeomStore must write windows.json on close");
    let wdata: Value = serde_json::from_str(&fs::read_to_string(&win_json).unwrap()).unwrap();
    assert!(wdata.get("configurator").is_some());

    assert_eq!(
        ipc::ask(&env.sock(), "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

#[test]
fn test_cli_contract_safety_gate_and_apply_restore() {
    let env = HiddenXvfb::start("presets-cli");

    // 0. --help mentions both --edit and --configure aliases
    let help = env.cmd().arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_txt = String::from_utf8_lossy(&help.stdout);
    assert!(help_txt.contains("--edit") && help_txt.contains("--configure"), "{help_txt}");

    // 0b. --daemon without --force exits 0 immediately when no presets config exists yet
    let t0 = Instant::now();
    let idle = env.cmd().arg("--daemon").output().unwrap();
    assert!(idle.status.success(), "--daemon without config must idle-exit 0");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "--daemon idle-exit took too long: {:?}",
        t0.elapsed()
    );

    // 1. --list --json contract
    let out = env.cmd().args(["--list", "--json"]).output().unwrap();
    assert!(out.status.success());
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list["presets"].as_array().unwrap().len(), 3);
    assert_eq!(list["may_apply"], Value::Bool(true));

    // 2. CLAUDE* dry-run safety gate refuses --apply and --set, allows --plan and --list
    let gated = env
        .cmd()
        .env("CLAUDECODE", "1")
        .args(["--apply", "max-fps"])
        .output()
        .unwrap();
    assert_eq!(gated.status.code(), Some(1), "CLAUDE* gate must refuse --apply");
    let gated_set = env
        .cmd()
        .env("CLAUDECODE", "1")
        .args(["--set", "osd=false"])
        .output()
        .unwrap();
    assert_eq!(gated_set.status.code(), Some(1), "CLAUDE* gate must refuse --set");

    let plan = env
        .cmd()
        .env("CLAUDECODE", "1")
        .args(["--apply", "max-fps", "--plan"])
        .output()
        .unwrap();
    assert!(plan.status.success(), "--plan must succeed under CLAUDE* gate");
    let pl_json: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(pl_json["id"], json!("max-fps"));
    assert!(pl_json["gate"].is_string());

    // 3. Fenced --apply writes MangoHud.conf & state.json snapshot; --restore reverts it
    let apply = env
        .cmd()
        .args(["--apply", "max-fps", "--quiet"])
        .output()
        .unwrap();
    assert!(
        apply.status.success(),
        "fenced --apply failed: {}",
        String::from_utf8_lossy(&apply.stderr)
    );
    let mh = env.cfg.join("MangoHud/MangoHud.conf");
    assert!(mh.is_file(), "MangoHud.conf written inside test fence");
    let mh_txt = fs::read_to_string(&mh).unwrap();
    assert!(mh_txt.contains("fps_limit=0"));
    assert!(mh_txt.contains("vsync=1"));

    // --game-env --json reflects active vsync=false
    let genv = env.cmd().args(["--game-env", "--json"]).output().unwrap();
    assert!(genv.status.success());
    let gmap: Value = serde_json::from_slice(&genv.stdout).unwrap();
    assert!(gmap.as_object().is_some_and(|m| !m.is_empty()));

    // --restore reverts MangoHud.conf cleanly
    let rest = env.cmd().args(["--restore", "--quiet"]).output().unwrap();
    assert!(rest.status.success());
    assert!(!mh.exists(), "created MangoHud.conf removed on restore");

    // 3b. Max smoothness always caps at monitor Hz - 3 (160 -> 157) via a single authoritative
    //     limiter (never double-capping both MangoHud/NFUA HUD and DXVK/VKD3D_FRAME_RATE).
    let proton_dir = env.home.join(".local/share/Steam/compatibilitytools.d/test-proton");
    fs::create_dir_all(&proton_dir).unwrap();
    let py = proton_dir.join("user_settings.py");
    fs::write(&py, "user_settings = {\n    \"DXVK_FRAME_RATE\": \"60\",\n}\n").unwrap();
    let smooth_fixed = env.cmd().args(["--apply", "smooth", "--quiet"]).output().unwrap();
    assert!(
        smooth_fixed.status.success(),
        "fenced --apply smooth (VRR off) failed: {}",
        String::from_utf8_lossy(&smooth_fixed.stderr)
    );
    let mh_txt = fs::read_to_string(&mh).unwrap_or_default();
    let py_txt = fs::read_to_string(&py).unwrap();
    let mh_caps_157 = mh_txt.contains("fps_limit=157");
    let py_caps_157 =
        py_txt.contains("\"DXVK_FRAME_RATE\": \"157\"") && py_txt.contains("\"VKD3D_FRAME_RATE\": \"157\"");
    assert!(
        mh_caps_157 ^ py_caps_157,
        "exactly one authoritative limiter must cap at 157 (mh={mh_caps_157}, py={py_caps_157})\nmh:\n{mh_txt}\npy:\n{py_txt}"
    );
    let rest = env.cmd().args(["--restore", "--quiet"]).output().unwrap();
    assert!(rest.status.success());
    let py_txt = fs::read_to_string(&py).unwrap();
    assert!(py_txt.contains("\"DXVK_FRAME_RATE\": \"60\""), "{py_txt}");

    // 3c. Native NFUA HUD authoritative: writes nfua/hud/config.conf (157 FPS, vsync=on),
    //     disarms Proton to 0, invokes `nfua-hud-ctl reload`, and --restore puts everything back.
    let hud_dir = env.cfg.join("nfua/hud");
    fs::create_dir_all(&hud_dir).unwrap();
    let hud_conf = hud_dir.join("config.conf");
    fs::write(&hud_conf, "# NFUA HUD\npreset=minimalist\nfps_limit=0\nvsync=off\n").unwrap();
    let fake_bin = env.root.join("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let reload_log = env.root.join("hud-reload.log");
    let fake_ctl = fake_bin.join("nfua-hud-ctl");
    fs::write(
        &fake_ctl,
        format!("#!/bin/sh\necho \"$@\" >> \"{}\"\n", reload_log.display()),
    )
    .unwrap();
    fs::set_permissions(&fake_ctl, fs::Permissions::from_mode(0o755)).unwrap();

    let smooth_hud = env
        .cmd()
        .env("PATH", format!("{}:/usr/bin:/bin", fake_bin.display()))
        .args(["--apply", "smooth", "--quiet"])
        .output()
        .unwrap();
    assert!(
        smooth_hud.status.success(),
        "fenced --apply smooth (NFUA HUD) failed: {}",
        String::from_utf8_lossy(&smooth_hud.stderr)
    );
    let hud_txt = fs::read_to_string(&hud_conf).unwrap();
    assert!(hud_txt.contains("fps_limit=157\n"), "hud conf:\n{hud_txt}");
    assert!(hud_txt.contains("vsync=on\n"), "hud conf:\n{hud_txt}");
    assert!(hud_txt.contains("preset=minimalist\n"), "hud conf preserved:\n{hud_txt}");
    let py_txt = fs::read_to_string(&py).unwrap();
    assert!(py_txt.contains("\"DXVK_FRAME_RATE\": \"0\""), "Proton disarmed:\n{py_txt}");
    assert!(py_txt.contains("\"VKD3D_FRAME_RATE\": \"0\""), "Proton disarmed:\n{py_txt}");
    let rlog = fs::read_to_string(&reload_log).unwrap_or_default();
    assert!(rlog.lines().any(|l| l == "reload"), "nfua-hud-ctl reload not called: {rlog:?}");

    let st_out = env.cmd().args(["--status"]).output().unwrap();
    let st_json: Value = serde_json::from_slice(&st_out.stdout).unwrap_or(Value::Null);
    assert_eq!(st_json["active"], json!("smooth"), "{st_json}");
    let rest = env
        .cmd()
        .env("PATH", format!("{}:/usr/bin:/bin", fake_bin.display()))
        .args(["--restore", "--quiet"])
        .output()
        .unwrap();
    assert!(rest.status.success());
    let hud_restored = fs::read_to_string(&hud_conf).unwrap();
    assert!(hud_restored.contains("fps_limit=0\n"), "restored hud conf:\n{hud_restored}");
    assert!(hud_restored.contains("vsync=off\n"), "restored hud conf:\n{hud_restored}");
    let py_txt = fs::read_to_string(&py).unwrap();
    assert!(py_txt.contains("\"DXVK_FRAME_RATE\": \"60\""), "{py_txt}");

    // 4. --keys / --status / --get / --set
    let keys_out = env.cmd().args(["--keys", "--json"]).output().unwrap();
    assert!(keys_out.status.success());
    let st_out = env.cmd().args(["--status"]).output().unwrap();
    assert!(st_out.status.success());
    let set_out = env.cmd().args(["--set", "osd=false"]).output().unwrap();
    assert!(set_out.status.success());
    let get_out = env.cmd().args(["--get", "osd"]).output().unwrap();
    assert!(get_out.status.success());
    assert_eq!(String::from_utf8_lossy(&get_out.stdout).trim(), "false");
}
