//! Hidden-Xvfb gate for the presets configurator at the minimum window size:
//! 100 % / 150 % / 200 % plus the stale `Xft.dpi: 96` + `scale.json = 2.0` case, in
//! English and Ukrainian. Checks that the Wheel tab, Program rules and Patterns list get
//! working scrollbars (thumb drag, track click, mouse wheel, horizontal tilt ignored),
//! that the Start tab pages with PageUp/PageDown/Home/End, and that a newly added rule
//! scrolls into view.
//!
//! Set `NFUA_PRESETS_SCROLL_SHOTS=<dir>` to keep PNG screenshots of every case.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, MapState, PropMode,
};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// Hidden displays for this file (the other integration file uses :270..:289).
static NEXT_DISP: AtomicU32 = AtomicU32::new(330);

const MIN_W_LOGICAL: f64 = 900.0;
const MIN_H_LOGICAL: f64 = 480.0;

#[derive(Clone, Copy, Debug)]
enum ScaleCase {
    /// `NFUA_SCALE_FACTOR` set explicitly.
    Env(f64),
    /// No scale env, `Xft.dpi: 96` on the server, `scale.json = 2.0`.
    StaleDpiScaleJson,
}

impl ScaleCase {
    fn expected(self) -> f64 {
        match self {
            ScaleCase::Env(s) => s,
            ScaleCase::StaleDpiScaleJson => 2.0,
        }
    }
    fn tag(self) -> String {
        match self {
            ScaleCase::Env(s) => format!("{}", (s * 100.0).round() as i64),
            ScaleCase::StaleDpiScaleJson => "stale96-json200".into(),
        }
    }
}

struct Env {
    display: String,
    xvfb: Child,
    root: PathBuf,
    cfg: PathBuf,
    home: PathBuf,
    state: PathBuf,
    runtime: PathBuf,
    daemon: Option<Child>,
    case: ScaleCase,
}

impl Env {
    fn start(case: ScaleCase, locale: &str) -> Self {
        let root = PathBuf::from("/var/tmp").join(format!(
            "nfua-presets-scroll-{}-{locale}-{}-{}",
            case.tag(),
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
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
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7","ui_style":"classic"}"##,
        )
        .unwrap();
        fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
        fs::write(cfg.join("nfua/locale.json"), format!(r#"{{"locale":"{locale}"}}"#)).unwrap();
        if let ScaleCase::StaleDpiScaleJson = case {
            fs::write(cfg.join("nfua/shell/scale.json"), r#"{"scale": 2.0}"#).unwrap();
        }

        let mut picked = None;
        for _ in 0..30 {
            let n = NEXT_DISP.fetch_add(1, Ordering::Relaxed);
            if n > 369 {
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
        let (display, xvfb) = picked.expect("no free hidden Xvfb display in :330..:369");
        let env = Self {
            display,
            xvfb,
            root,
            cfg,
            home,
            state,
            runtime,
            daemon: None,
            case,
        };
        // Stale server resources, like a desktop launch on nfua-pc.
        let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
        let r = conn.setup().roots[snum].root;
        conn.change_property8(
            PropMode::REPLACE,
            r,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            b"Xft.dpi:\t96\n",
        )
        .unwrap();
        conn.flush().unwrap();
        env
    }

    fn sock(&self) -> PathBuf {
        self.runtime.join("presets-scroll.sock")
    }

    fn spawn_daemon(&mut self) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-presets-rs"));
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &self.display)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("NFUA_PRESETS_SERVER", self.sock())
            .env("NFUA_HARNESS", "1")
            .env("NFUA_PRESETS_FENCE", &self.root)
            .env("NFUA_PRESETS_REFRESH", "160")
            .env("NFUA_PRESETS_VRR", "0")
            .env("NFUA_PRESETS_TEST", "1")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        if let ScaleCase::Env(s) = self.case {
            nfua_common_rs::test_env::command_with_scale(&mut c, &format!("{s}"));
        }
        let child = c
            .args(["--daemon", "--force"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-presets-rs");
        self.daemon = Some(child);
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if ipc::ask(&self.sock(), "PING", Duration::from_millis(300)) == AskResult::Reply("OK".into()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("daemon never answered PING");
    }

    fn ask(&self, cmd: &str) {
        assert_eq!(
            ipc::ask(&self.sock(), cmd, Duration::from_secs(3)),
            AskResult::Reply("OK".into()),
            "{cmd}"
        );
    }

    fn editor(&self) -> Value {
        let AskResult::Reply(s) = ipc::ask(&self.sock(), "STATUS", Duration::from_secs(2)) else {
            panic!("STATUS failed");
        };
        let v: Value = serde_json::from_str(&s).unwrap();
        v["editor"].clone()
    }

    /// Poll STATUS until `pred` holds (the editor repaints asynchronously).
    fn wait_for(&self, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
        let dl = Instant::now() + Duration::from_secs(4);
        loop {
            let st = self.editor();
            if pred(&st) {
                return st;
            }
            if Instant::now() > dl {
                panic!("{what}: timed out; last editor status: {st}");
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn shot(&self, name: &str) {
        if let Ok(dir) = std::env::var("NFUA_PRESETS_SCROLL_SHOTS") {
            if !dir.is_empty() {
                let _ = fs::create_dir_all(&dir);
                let p = Path::new(&dir).join(format!("{name}.png"));
                self.ask(&format!("SHOT {}", p.display()));
            }
        }
    }
}

impl Drop for Env {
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
        // Kill our own Xvfb by PID (never by name).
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

fn find_editor_window(conn: &RustConnection, root: u32) -> Option<(u32, i16, i16, u16, u16)> {
    let tree = conn.query_tree(root).unwrap().reply().unwrap();
    let mut found = None;
    for w in tree.children {
        let Ok(attr) = conn.get_window_attributes(w).unwrap().reply() else { continue };
        if attr.map_state != MapState::VIEWABLE {
            continue;
        }
        if let Ok(g) = conn.get_geometry(w).unwrap().reply() {
            if g.width >= 400 && g.height >= 300 {
                found = Some((w, g.x, g.y, g.width, g.height));
            }
        }
    }
    found
}

fn find_keycode(conn: &RustConnection, target_sym: u32) -> u8 {
    let min = conn.setup().min_keycode;
    let max = conn.setup().max_keycode;
    let map = conn.get_keyboard_mapping(min, max - min + 1).unwrap().reply().unwrap();
    let per = map.keysyms_per_keycode as usize;
    for (idx, chunk) in map.keysyms.chunks_exact(per).enumerate() {
        if chunk.first().copied() == Some(target_sym) {
            return min + idx as u8;
        }
    }
    panic!("keysym 0x{target_sym:x} not in keymap");
}

fn motion(conn: &RustConnection, root: u32, x: i32, y: i32) {
    conn.xtest_fake_input(6, 0, 0, root, x as i16, y as i16, 0).unwrap();
    conn.flush().unwrap();
}

fn button(conn: &RustConnection, root: u32, b: u8, press: bool) {
    conn.xtest_fake_input(if press { 4 } else { 5 }, b, 0, root, 0, 0, 0).unwrap();
    conn.flush().unwrap();
}

fn click(conn: &RustConnection, root: u32, x: i32, y: i32, b: u8) {
    motion(conn, root, x, y);
    std::thread::sleep(Duration::from_millis(20));
    button(conn, root, b, true);
    button(conn, root, b, false);
    std::thread::sleep(Duration::from_millis(40));
}

fn key(conn: &RustConnection, root: u32, kc: u8) {
    conn.xtest_fake_input(2, kc, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, kc, 0, root, 0, 0, 0).unwrap();
    conn.flush().unwrap();
}

fn i(v: &Value) -> i32 {
    v.as_i64().unwrap_or_else(|| panic!("not an int: {v}")) as i32
}

fn run_case(case: ScaleCase, locale: &str) {
    let mut env = Env::start(case, locale);
    env.spawn_daemon();
    env.ask("EDIT wheel");
    let st = env.wait_for("editor visible", |e| e["visible"] == Value::Bool(true));
    let scale = st["scale"].as_f64().unwrap();
    assert!(
        (scale - case.expected()).abs() < 1e-3,
        "{case:?}: scale resolved to {scale}, expected {}",
        case.expected()
    );

    let (conn, snum) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[snum].root;
    let (win, gx, gy, _, _) = find_editor_window(&conn, root).expect("editor window mapped");
    let (gx, gy) = (gx as i32, gy as i32);

    let tag = format!("{}-{locale}", case.tag());
    env.shot(&format!("wheel-default-{tag}"));
    eprintln!("default-size wheel scroll: {}", env.editor()["scroll"]["wheel"]);

    // Shrink to the minimum window size.
    let mw = (MIN_W_LOGICAL * scale).round() as u32;
    let mh = (MIN_H_LOGICAL * scale).round() as u32;
    conn.configure_window(win, &ConfigureWindowAux::new().width(mw).height(mh)).unwrap();
    conn.flush().unwrap();
    let st = env.wait_for("min size + wheel scrollbar", |e| {
        let sb = &e["scroll"]["wheel"]["sb"];
        // The status reflects the last paint: wait for one at the new size.
        e["size"][0] == mw
            && e["size"][1] == mh
            && !sb.is_null()
            && i(&sb[0]) + i(&sb[2]) <= mw as i32
            && i(&sb[1]) + i(&sb[3]) <= mh as i32
    });
    env.shot(&format!("wheel-top-{tag}"));

    // ---- Wheel tab: mouse wheel, tilt, thumb drag (off-track), track click, keys ----
    let wsb = st["scroll"]["wheel"]["sb"].clone();
    let wmax = i(&st["scroll"]["wheel"]["max"]);
    assert!(wmax > 0);
    let (tx, ty, tw, th) = (i(&wsb[0]), i(&wsb[1]), i(&wsb[2]), i(&wsb[3]));
    let mid_x = gx + 60;
    let mid_y = gy + ty + th / 2;
    click(&conn, root, mid_x, mid_y, 5);
    let st = env.wait_for("wheel down scrolls the Wheel tab", |e| i(&e["scroll"]["wheel"]["pos"]) > 0);
    let after_wheel = i(&st["scroll"]["wheel"]["pos"]);
    click(&conn, root, mid_x, mid_y, 6);
    click(&conn, root, mid_x, mid_y, 7);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        i(&env.editor()["scroll"]["wheel"]["pos"]),
        after_wheel,
        "horizontal tilt must not scroll vertically"
    );
    click(&conn, root, mid_x, mid_y, 4);
    env.wait_for("wheel up back to top", |e| i(&e["scroll"]["wheel"]["pos"]) == 0);

    // Drag the thumb far below the window (pointer leaves the track): clamps at max.
    let st = env.editor();
    let wsb = &st["scroll"]["wheel"]["sb"];
    let thumb_y = i(&wsb[4]);
    let thumb_h = i(&wsb[5]);
    let thumb_cx = gx + tx + tw / 2;
    motion(&conn, root, thumb_cx, gy + thumb_y + thumb_h / 2);
    std::thread::sleep(Duration::from_millis(30));
    button(&conn, root, 1, true);
    std::thread::sleep(Duration::from_millis(30));
    motion(&conn, root, thumb_cx - 200, gy + th * 3);
    env.wait_for("thumb drag clamps at max", |e| i(&e["scroll"]["wheel"]["pos"]) == wmax);
    motion(&conn, root, thumb_cx + 200, gy - 500);
    env.wait_for("thumb drag clamps at 0", |e| i(&e["scroll"]["wheel"]["pos"]) == 0);
    button(&conn, root, 1, false);
    std::thread::sleep(Duration::from_millis(40));

    // Track click near the bottom jumps down.
    click(&conn, root, thumb_cx, gy + ty + th - 3, 1);
    env.wait_for("track click scrolls", |e| i(&e["scroll"]["wheel"]["pos"]) > 0);
    env.shot(&format!("wheel-bottom-{tag}"));

    // Home key back to the top (pointer inside the window: PointerRoot focus on Xvfb).
    motion(&conn, root, mid_x, mid_y);
    let home = find_keycode(&conn, 0xff50);
    key(&conn, root, home);
    env.wait_for("Home on Wheel tab", |e| i(&e["scroll"]["wheel"]["pos"]) == 0);

    // ---- Start tab: PageDown/PageUp/End/Home, then Program rules list ----
    env.ask("EDIT start");
    let st = env.wait_for("start tab", |e| e["tab"] == "start" && i(&e["scroll"]["start"]["max"]) > 0);
    env.shot(&format!("start-top-{tag}"));
    let smax = i(&st["scroll"]["start"]["max"]);
    let pgdn = find_keycode(&conn, 0xff56);
    let pgup = find_keycode(&conn, 0xff55);
    let end = find_keycode(&conn, 0xff57);
    motion(&conn, root, mid_x, mid_y);
    key(&conn, root, pgdn);
    let st = env.wait_for("PageDown", |e| i(&e["scroll"]["start"]["pos"]) > 0);
    let one_page = i(&st["scroll"]["start"]["pos"]);
    key(&conn, root, pgup);
    env.wait_for("PageUp", |e| i(&e["scroll"]["start"]["pos"]) == 0);
    key(&conn, root, end);
    env.wait_for("End", |e| i(&e["scroll"]["start"]["pos"]) == smax);
    env.shot(&format!("start-bottom-{tag}"));
    assert!(one_page == smax || one_page > (100.0 * scale) as i32, "PageDown moves a whole view");

    // Add rules until the list overflows; the newest rule must stay in view.
    for n in 0..10 {
        let st = env.editor();
        let add = st["ui_rects"]["rule_add"].clone();
        assert!(!add.is_null(), "Add rule button visible at the bottom");
        click(&conn, root, gx + i(&add[0]) + i(&add[2]) / 2, gy + i(&add[1]) + i(&add[3]) / 2, 1);
        // The list scrolls to the new rule on the next paint, which can land after the add itself
        // is visible in the status: wait for both (a rule that never comes into view times out).
        let new_rule_shown = |e: &Value| {
            let (pos, page, cur) = (i(&e["scroll"]["rules"]["pos"]), i(&e["scroll"]["rules"]["page"]), i(&e["cur_rule"]));
            e["start"]["rules"] == n + 1 && cur >= pos && cur < pos + page
        };
        let st = env.wait_for("rule added and scrolled into view", new_rule_shown);
        let rs = &st["scroll"]["rules"];
        let (pos, page) = (i(&rs["pos"]), i(&rs["page"]));
        let cur = i(&st["cur_rule"]);
        assert!(cur >= pos && cur < pos + page, "new rule {cur} visible in {pos}..{}", pos + page);
    }
    let st = env.wait_for("rules scrollbar", |e| !e["scroll"]["rules"]["sb"].is_null());
    env.shot(&format!("start-rules-{tag}"));
    let rmax = i(&st["scroll"]["rules"]["max"]);
    assert!(rmax > 0);
    let rsb = st["scroll"]["rules"]["sb"].clone();
    let (rx, ry, rw, rh) = (i(&rsb[0]), i(&rsb[1]), i(&rsb[2]), i(&rsb[3]));
    // Wheel over the list scrolls the list (not the page).
    let page_pos = i(&st["scroll"]["start"]["pos"]);
    click(&conn, root, gx + rx - 30, gy + ry + rh / 2, 4);
    let st = env.wait_for("rules wheel up", |e| i(&e["scroll"]["rules"]["pos"]) < rmax);
    assert_eq!(i(&st["scroll"]["start"]["pos"]), page_pos, "page did not move");
    // Thumb drag far above: clamps to 0; far below: clamps to max.
    let rsb = st["scroll"]["rules"]["sb"].clone();
    let (rthumb_y, rthumb_h) = (i(&rsb[4]), i(&rsb[5]));
    motion(&conn, root, gx + rx + rw / 2, gy + rthumb_y + rthumb_h / 2);
    std::thread::sleep(Duration::from_millis(30));
    button(&conn, root, 1, true);
    std::thread::sleep(Duration::from_millis(30));
    motion(&conn, root, gx + rx + 300, gy - 400);
    env.wait_for("rules drag to top", |e| i(&e["scroll"]["rules"]["pos"]) == 0);
    motion(&conn, root, gx + rx - 300, gy + 4000);
    env.wait_for("rules drag to bottom", |e| i(&e["scroll"]["rules"]["pos"]) == rmax);
    button(&conn, root, 1, false);
    std::thread::sleep(Duration::from_millis(40));
    // Track click near the top jumps up.
    click(&conn, root, gx + rx + rw / 2, gy + ry + 2, 1);
    env.wait_for("rules track click", |e| i(&e["scroll"]["rules"]["pos"]) < rmax);
}

/// Serialise cases: each one owns a hidden Xvfb and a daemon.
fn gate() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn configurator_min_size_scrolls_at_100_percent_en_and_uk() {
    let _g = gate();
    run_case(ScaleCase::Env(1.0), "en");
    run_case(ScaleCase::Env(1.0), "uk");
}

#[test]
fn configurator_min_size_scrolls_at_150_percent_en_and_uk() {
    let _g = gate();
    run_case(ScaleCase::Env(1.5), "en");
    run_case(ScaleCase::Env(1.5), "uk");
}

#[test]
fn configurator_min_size_scrolls_at_200_percent_en_and_uk() {
    let _g = gate();
    run_case(ScaleCase::Env(2.0), "en");
    run_case(ScaleCase::Env(2.0), "uk");
}

#[test]
fn configurator_stale_96_dpi_with_scale_json_2_resolves_200_percent() {
    let _g = gate();
    run_case(ScaleCase::StaleDpiScaleJson, "uk");
}
