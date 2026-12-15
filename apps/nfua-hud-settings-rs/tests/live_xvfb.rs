//! Live test on a private hidden Xvfb (`:146`, falls back to `:147`-`:149`): the window is driven
//! with XTEST like a user would and every result is read back from the window's own pixels and
//! from the config files.
//!
//! - Scrollbar: thumb drag down and back up (also while the pointer drifts off the window),
//!   track clicks page, Page Down / Page Up / Home / End scroll.
//! - Capture settings: an outside `mic=0` / `mic_muted=1` edit survives a click on H.264.
//! - Hotkeys: a refused (clashing) combination keeps the rebind waiting, and Esc then cancels
//!   without closing the window.
//! - Controls fire on release: pressing a preset and dragging off cancels it.
//! - Ctrl+W closes; destroying the window ends the process.
//!
//! The app runs with private `HOME` / `XDG_*` dirs under `/var/tmp`, a 1-byte core limit and
//! its own user + network namespace (so it can never reach the real capture daemon's abstract
//! socket). Every process the test starts is ended by its own PID.

#[allow(dead_code)]
#[path = "../src/layout.rs"]
mod layout;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, ImageFormat, MapState, Window};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const BIN: &str = env!("CARGO_BIN_EXE_nfua-hud-settings");
/// One live test at a time (own display, own pointer, no CPU contention between them).
static LIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());
const THUMB_COLORS: [(u8, u8, u8); 3] = [(88, 104, 132), (122, 140, 172), (156, 176, 210)];

struct Proc(Option<Child>);

impl Proc {
    fn pid(&self) -> i32 {
        self.0.as_ref().map(|c| c.id() as i32).unwrap_or(0)
    }

    fn alive(&mut self) -> bool {
        self.0.as_mut().is_some_and(|c| c.try_wait().ok().flatten().is_none())
    }

    /// Exit status once the process ends within `secs`.
    fn wait_exit(&mut self, secs: u64) -> Option<std::process::ExitStatus> {
        let dl = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < dl {
            if let Some(st) = self.0.as_mut()?.try_wait().ok().flatten() {
                self.0 = None;
                return Some(st);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            // Our own child, by its exact PID.
            unsafe {
                libc::kill(c.id() as libc::pid_t, libc::SIGTERM);
            }
            let dl = Instant::now() + Duration::from_secs(2);
            while Instant::now() < dl && c.try_wait().ok().flatten().is_none() {
                std::thread::sleep(Duration::from_millis(20));
            }
            if c.try_wait().ok().flatten().is_none() {
                unsafe {
                    libc::kill(c.id() as libc::pid_t, libc::SIGKILL);
                }
            }
            let _ = c.wait();
        }
    }
}

fn start_xvfb(screen: &str) -> Option<(Proc, String)> {
    for d in 146..=149 {
        if Path::new(&format!("/tmp/.X{d}-lock")).exists() || Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
            continue;
        }
        let Ok(ch) = Command::new("prlimit")
            .args(["--core=1:1", "--", "Xvfb", &format!(":{d}"), "-screen", "0", screen, "-nolisten", "tcp", "-noreset"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return None;
        };
        let mut p = Proc(Some(ch));
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                // The socket must be our server's: one that lost the race exits at once.
                std::thread::sleep(Duration::from_millis(150));
                if !p.alive() {
                    break;
                }
                return Some((p, format!(":{d}")));
            }
            if !p.alive() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    None
}

/// The app must never reach the real session's capture daemon: no private network namespace,
/// no live test.
fn netns_works() -> bool {
    Command::new("unshare")
        .args(["--user", "--map-current-user", "--net", "--", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let root = PathBuf::from(format!("/var/tmp/nfua-hud-settings-live-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["home", "config", "cache", "data", "state", "run", "bin"] {
            fs::create_dir_all(root.join(d)).unwrap();
            fs::set_permissions(root.join(d), fs::Permissions::from_mode(0o700)).unwrap();
        }
        // Folder openers are logging stubs.
        for stub in ["nfua-explorer", "xdg-open"] {
            let p = root.join("bin").join(stub);
            fs::write(&p, format!("#!/bin/sh\necho \"$@\" >> '{}'\n", root.join("opened.log").display())).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { root }
    }

    fn hud_conf(&self) -> PathBuf {
        self.root.join("config/nfua/hud/config.conf")
    }

    fn cap_conf(&self) -> PathBuf {
        self.root.join("config/nfua/capture/config.conf")
    }

    fn launch(&self, display: &str, scale: &str) -> Proc {
        let path = format!("{}:/usr/local/bin:/usr/bin:/bin", self.root.join("bin").display());
        let mut cmd = Command::new("prlimit");
        cmd.args(["--core=1:1", "--", "unshare", "--user", "--map-current-user", "--net", "--", BIN])
            .env_clear()
            .env("PATH", path)
            .env("DISPLAY", display)
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("LANG", "en_US.UTF-8")
            .env("LANGUAGE", "en");
        nfua_common_rs::test_env::command_with_scale(&mut cmd, scale)
            .env("GPUI_X11_SCALE_FACTOR", scale)
            .env("NFUA_SHELL_FONT_SMOOTHING", "off")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let ch = cmd.spawn().expect("launch nfua-hud-settings");
        Proc(Some(ch))
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn wait_until(secs: f32, mut f: impl FnMut() -> bool) -> bool {
    let dl = Instant::now() + Duration::from_secs_f32(secs);
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= dl {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Ui {
    conn: RustConnection,
    root: Window,
    win: Window,
    /// Window origin on the root.
    ox: i32,
    oy: i32,
    w: i32,
    h: i32,
    s: f32,
    f: layout::Frame,
}

impl Ui {
    fn find(display: &str, s: f32) -> Option<Ui> {
        let (conn, sn) = RustConnection::connect(Some(display)).ok()?;
        let root = conn.setup().roots[sn].root;
        let mut found = None;
        wait_until(10.0, || {
            let Ok(tree) = conn.query_tree(root).map(|c| c.reply()) else { return false };
            let Ok(tree) = tree else { return false };
            for &c in &tree.children {
                let class = conn
                    .get_property(false, c, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)
                    .ok()
                    .and_then(|r| r.reply().ok())
                    .map(|r| String::from_utf8_lossy(&r.value).into_owned())
                    .unwrap_or_default();
                let viewable = conn.get_window_attributes(c).ok().and_then(|r| r.reply().ok()).is_some_and(|a| a.map_state == MapState::VIEWABLE);
                if class.contains("nfua-hud-settings") && viewable {
                    found = Some(c);
                    return true;
                }
            }
            false
        });
        let win = found?;
        let g = conn.get_geometry(win).ok()?.reply().ok()?;
        let t = conn.translate_coordinates(win, root, 0, 0).ok()?.reply().ok()?;
        let (w, h) = (g.width as i32, g.height as i32);
        Some(Ui { conn, root, win, ox: t.dst_x as i32, oy: t.dst_y as i32, w, h, s, f: layout::frame(w, h, s) })
    }

    fn xtest(&self, kind: u8, detail: u8, x: i32, y: i32) {
        self.conn.xtest_fake_input(kind, detail, 0, self.root, x as i16, y as i16, 0).unwrap();
        self.conn.sync().unwrap();
        std::thread::sleep(Duration::from_millis(15));
    }

    /// Pointer to window coordinates (may lie outside the window).
    fn move_to(&self, x: i32, y: i32) {
        self.xtest(6, 0, self.ox + x, self.oy + y);
    }

    fn press(&self) {
        self.xtest(4, 1, 0, 0);
    }

    fn release(&self) {
        self.xtest(5, 1, 0, 0);
    }

    fn click(&self, x: i32, y: i32) {
        self.move_to(x, y);
        self.press();
        self.release();
    }

    fn keycode(&self, keysym: u32) -> u8 {
        let s = self.conn.setup();
        let (min, max) = (s.min_keycode, s.max_keycode);
        let m = self.conn.get_keyboard_mapping(min, max - min + 1).unwrap().reply().unwrap();
        let per = m.keysyms_per_keycode as usize;
        let i = m.keysyms.chunks(per).position(|c| c[0] == keysym).unwrap_or_else(|| panic!("no keycode for {keysym:#x}"));
        min + i as u8
    }

    /// Raw keycodes (no xdotool: it adds a phantom Alt on Xvfb).
    fn key(&self, mods: &[u32], keysym: u32) {
        let mods: Vec<u8> = mods.iter().map(|&m| self.keycode(m)).collect();
        let k = self.keycode(keysym);
        for &m in &mods {
            self.xtest(2, m, 0, 0);
        }
        self.xtest(2, k, 0, 0);
        self.xtest(3, k, 0, 0);
        for &m in mods.iter().rev() {
            self.xtest(3, m, 0, 0);
        }
    }

    /// RGB pixels of a window rectangle.
    fn grab(&self, x: i32, y: i32, w: i32, h: i32) -> Vec<(u8, u8, u8)> {
        let img = self.conn.get_image(ImageFormat::Z_PIXMAP, self.win, x as i16, y as i16, w as u16, h as u16, !0).unwrap().reply().unwrap();
        img.data.chunks(4).map(|p| (p[2], p[1], p[0])).collect()
    }

    fn body_r(&self) -> i32 {
        self.f.body.x + self.f.body.w
    }

    fn b1(&self) -> i32 {
        layout::sc(1.0, self.s).max(1)
    }

    fn track(&self) -> (i32, i32) {
        (self.f.body.y + self.b1(), self.f.body.y + self.f.body.h - self.b1())
    }

    /// A pixel column inside both the slim and the widened thumb.
    fn bar_x(&self) -> i32 {
        self.body_r() - 2 * self.b1() - layout::sc(2.0, self.s)
    }

    /// Painted thumb `(top, bottom)` in window coordinates.
    fn thumb(&self) -> Option<(i32, i32)> {
        let (t0, t1) = self.track();
        let col = self.grab(self.bar_x(), t0, 1, t1 - t0);
        let top = col.iter().position(|p| THUMB_COLORS.contains(p))?;
        let len = col[top..].iter().take_while(|p| THUMB_COLORS.contains(p)).count();
        Some((t0 + top as i32, t0 + (top + len) as i32))
    }

    fn wait_thumb(&self, f: impl Fn((i32, i32)) -> bool) -> Option<(i32, i32)> {
        let mut last = None;
        wait_until(3.0, || {
            last = self.thumb();
            last.is_some_and(&f)
        });
        last
    }

    /// Fingerprint of the tab body left of the scrollbar.
    fn body_pixels(&self) -> Vec<(u8, u8, u8)> {
        let b = self.f.body;
        let m = layout::sc(20.0, self.s);
        self.grab(b.x + 2, b.y + 2, b.w - m, b.h - 4)
    }

    fn tab_center(&self, i: i32) -> (i32, i32) {
        let x = layout::sc(14.0, self.s) + i * (self.f.tab_w + layout::sc(6.0, self.s)) + self.f.tab_w / 2;
        (x, self.f.tab_y + self.f.tab_h / 2)
    }
}

const XK_SHIFT_L: u32 = 0xffe1;
const XK_CONTROL_L: u32 = 0xffe3;
const XK_ESCAPE: u32 = 0xff1b;
const XK_HOME: u32 = 0xff50;
const XK_PRIOR: u32 = 0xff55;
const XK_NEXT: u32 = 0xff56;
const XK_END: u32 = 0xff57;
const XK_DOWN: u32 = 0xff54;
const XK_F8: u32 = 0xffc5;
const XK_F11: u32 = 0xffc8;

fn read(p: &Path) -> String {
    fs::read_to_string(p).unwrap_or_default()
}

#[test]
fn live_scrollbar_keys_capture_safety_rebind_and_release_semantics() {
    let _one = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    if !netns_works() {
        eprintln!("unshare --user --net is not available: live test skipped");
        return;
    }
    let Some((_xvfb, display)) = start_xvfb("1920x1080x24") else {
        eprintln!("no free Xvfb display in :146-:149: live test skipped");
        return;
    };
    let sb = Sandbox::new();
    let mut app = sb.launch(&display, "1");
    let ui = Ui::find(&display, 1.0).expect("settings window appears");
    assert!(app.alive());
    let (t0, t1) = ui.track();
    let x_bar = ui.bar_x();

    // ---- Capture tab: tall enough to scroll at the default size ----
    let (tx, ty) = ui.tab_center(4);
    ui.click(tx, ty);
    let first = ui.wait_thumb(|(top, _)| top == t0).expect("Capture tab shows a scrollbar");
    let thumb_h = first.1 - first.0;
    assert!(thumb_h >= 18 && thumb_h < t1 - t0, "thumb {first:?} in track {t0}..{t1}");
    let at_top = ui.body_pixels();

    // ---- 1. Thumb drag: down, sideways off the window, past both ends, back ----
    ui.move_to(x_bar, first.0 + 5);
    ui.press();
    ui.move_to(x_bar, first.0 + 65);
    let d1 = ui.wait_thumb(|(top, _)| (top - (t0 + 60)).abs() <= 2).expect("thumb follows the drag");
    assert!((d1.0 - (t0 + 60)).abs() <= 2, "thumb at {d1:?}, wanted top {}", t0 + 60);
    assert!(wait_until(2.0, || ui.body_pixels() != at_top), "content scrolls with the thumb");
    // Sideways drift far off the right edge keeps tracking.
    ui.move_to(ui.w + 300, first.0 + 105);
    let d2 = ui.wait_thumb(|(top, _)| (top - (t0 + 100)).abs() <= 2).expect("drag tracks off the window");
    assert!((d2.0 - (t0 + 100)).abs() <= 2, "{d2:?}");
    // Past the bottom of the screen: clamped at max scroll, thumb exactly at the track end.
    ui.move_to(ui.w + 300, 1079 - ui.oy);
    let d3 = ui.wait_thumb(|(_, bot)| bot == t1).expect("clamped at the bottom");
    assert_eq!(d3.1, t1, "thumb reaches the exact track end at max scroll");
    // Above the window: clamped at 0.
    ui.move_to(x_bar - 200, -ui.oy);
    let d4 = ui.wait_thumb(|(top, _)| top == t0).expect("clamped at the top");
    assert_eq!(d4.0, t0);
    assert!(wait_until(2.0, || ui.body_pixels() == at_top), "back at the top, same content");
    // Middle again, released off the window: the drag ends there.
    ui.move_to(ui.w + 200, first.0 + 85);
    let d5 = ui.wait_thumb(|(top, _)| (top - (t0 + 80)).abs() <= 2).expect("drag back down");
    ui.release();
    ui.move_to(ui.w / 2, ui.f.body.y + 20);
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(ui.thumb(), Some(d5), "after the release the pointer no longer drags");

    // ---- 2. Track clicks page, and stop at the ends ----
    ui.key(&[], XK_HOME);
    let top = ui.wait_thumb(|(t, _)| t == t0).expect("Home");
    let mut cur = top;
    let mut steps = 0;
    while cur.1 < t1 {
        ui.click(x_bar, (cur.1 + t1) / 2 + 1);
        let next = ui.wait_thumb(|t| t != cur).expect("track click below the thumb pages down");
        assert!(next.0 > cur.0, "{cur:?} -> {next:?}");
        cur = next;
        steps += 1;
        assert!(steps < 10, "paging never reached the end");
    }
    assert_eq!(cur.1, t1);
    ui.click(x_bar, t1 - 1);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(ui.thumb(), Some(cur), "no scrolling past the end");
    while cur.0 > t0 {
        ui.click(x_bar, (t0 + cur.0) / 2);
        let next = ui.wait_thumb(|t| t != cur).expect("track click above the thumb pages up");
        assert!(next.0 < cur.0);
        cur = next;
    }
    assert_eq!(cur.0, t0);

    // ---- 3. Keyboard: Page Down / Page Up / End / Home / Down ----
    ui.move_to(ui.w / 2, ui.f.body.y + ui.f.body.h / 2);
    ui.key(&[], XK_NEXT);
    let pd = ui.wait_thumb(|(t, _)| t > t0).expect("Page Down");
    ui.key(&[], XK_PRIOR);
    ui.wait_thumb(|(t, _)| t == t0).expect("Page Up");
    ui.key(&[], XK_END);
    let end = ui.wait_thumb(|(_, b)| b == t1).expect("End");
    assert!(end.0 >= pd.0);
    ui.key(&[], XK_HOME);
    ui.wait_thumb(|(t, _)| t == t0).expect("Home");
    ui.key(&[], XK_DOWN);
    ui.wait_thumb(|(t, _)| t > t0).expect("Down arrow");
    ui.key(&[], XK_HOME);
    ui.wait_thumb(|(t, _)| t == t0).expect("Home");

    // ---- 4. An outside mic mute survives a click on H.264 ----
    let cap = sb.cap_conf();
    fs::create_dir_all(cap.parent().unwrap()).unwrap();
    let outside = "codec=hevc\nfps=144\nmic=0\nmic_muted=1\naudio=1\n";
    fs::write(&cap, outside).unwrap();
    // Clicked at once (before the 1 Hz watch could see it): the click itself reads the file.
    let b = ui.f.body;
    ui.click(b.x + 16 + 2 * 98 + 46, b.y + 114);
    assert!(wait_until(3.0, || read(&cap).contains("codec=h264")), "H.264 saved: {}", read(&cap));
    let saved = read(&cap);
    for kv in ["fps=144\n", "mic=0\n", "mic_muted=1\n"] {
        assert!(saved.contains(kv), "{kv:?} lost after the click:\n{saved}");
    }

    // ---- 5. Hotkeys: a refused combination keeps waiting; Esc never closes the window ----
    ui.move_to(ui.w / 2, ui.f.body.y + 10);
    ui.key(&[], u32::from(b'4'));
    let conf = sb.hud_conf();
    let rebind = (b.x + 16 + 170 + 8 + 230 + 8 + 40, b.y + 16 + 26 + 16);
    std::thread::sleep(Duration::from_millis(200));
    ui.click(rebind.0, rebind.1);
    std::thread::sleep(Duration::from_millis(200));
    let before = read(&conf);
    // Shift+F11 is the preset key: refused.
    ui.key(&[XK_SHIFT_L], XK_F11);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(read(&conf), before, "a clash never saves");
    // Still waiting: the next combination is taken.
    ui.key(&[XK_SHIFT_L], XK_F8);
    assert!(wait_until(3.0, || read(&conf).contains("hotkey_toggle=<Shift>F8")), "rebind kept waiting after the clash:\n{}", read(&conf));
    // Again, this time cancelled with Esc after the refusal.
    ui.click(rebind.0, rebind.1);
    std::thread::sleep(Duration::from_millis(200));
    let before = read(&conf);
    ui.key(&[XK_SHIFT_L], XK_F11);
    std::thread::sleep(Duration::from_millis(200));
    ui.key(&[], XK_ESCAPE);
    std::thread::sleep(Duration::from_millis(400));
    assert!(app.alive(), "Esc after a refused combination closed the window");
    ui.key(&[], XK_ESCAPE);
    std::thread::sleep(Duration::from_millis(400));
    assert!(app.alive(), "Esc closed the window");
    // Esc cancelled the rebind: a later key binds nothing.
    ui.key(&[XK_SHIFT_L], XK_F11);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(read(&conf), before, "Esc cancelled the rebind");

    // ---- 6. Controls fire on release; dragging off cancels ----
    ui.key(&[], u32::from(b'1'));
    std::thread::sleep(Duration::from_millis(200));
    let preset_w = (b.w - 28 + 8) / 6 - 8;
    let minimal = (b.x + 14 + preset_w / 2, b.y + 14 + 18 + 14);
    let before = read(&conf);
    assert!(!before.contains("preset=minimal\n"), "{before}");
    ui.move_to(minimal.0, minimal.1);
    ui.press();
    ui.move_to(6, ui.h - 4);
    ui.release();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(read(&conf), before, "dragging off the button before the release changed config.conf");
    ui.click(minimal.0, minimal.1);
    assert!(wait_until(3.0, || read(&conf).contains("preset=minimal\n")), "a normal click applies the preset");

    // ---- 7. Ctrl+W closes cleanly ----
    ui.move_to(ui.w / 2, ui.h / 2);
    ui.key(&[XK_CONTROL_L], u32::from(b'w'));
    let st = app.wait_exit(3).expect("Ctrl+W closes the window");
    assert!(st.success(), "{st:?}");

    // ---- 8. A destroyed window ends the process ----
    let mut app2 = sb.launch(&display, "1");
    let ui2 = Ui::find(&display, 1.0).expect("second window");
    assert!(app2.pid() > 0 && app2.alive());
    ui2.conn.destroy_window(ui2.win).unwrap();
    ui2.conn.sync().unwrap();
    assert!(app2.wait_exit(3).is_some(), "process kept running without its window");
}

/// The same thumb drag, clamping and paging at a fractional scale (150%: 2 px borders, 6 px
/// slim / 12 px wide thumb, rounded edges).
#[test]
fn live_scrollbar_at_150_percent() {
    let _one = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    if !netns_works() {
        eprintln!("unshare --user --net is not available: live test skipped");
        return;
    }
    let Some((_xvfb, display)) = start_xvfb("2880x1620x24") else {
        eprintln!("no free Xvfb display in :146-:149: live test skipped");
        return;
    };
    let sb = Sandbox::new();
    let mut app = sb.launch(&display, "1.5");
    let ui = Ui::find(&display, 1.5).expect("settings window appears");
    let (t0, t1) = ui.track();
    let x_bar = ui.bar_x();
    let (tx, ty) = ui.tab_center(4);
    ui.click(tx, ty);
    let first = ui.wait_thumb(|(top, _)| top == t0).expect("Capture tab shows a scrollbar");
    let at_top = ui.body_pixels();
    // The whole 14 logical px zone takes the press, also its part outside the body border.
    ui.move_to(ui.body_r() + 1, first.0 + 4);
    ui.press();
    ui.move_to(ui.w + 200, first.0 + 94);
    let d = ui.wait_thumb(|(top, _)| (top - (t0 + 90)).abs() <= 2).expect("drag at 150%");
    assert!((d.0 - (t0 + 90)).abs() <= 2, "{d:?}");
    assert!(wait_until(2.0, || ui.body_pixels() != at_top));
    ui.move_to(ui.w + 200, 1619 - ui.oy);
    assert_eq!(ui.wait_thumb(|(_, b)| b == t1).map(|t| t.1), Some(t1), "exact track end at 150%");
    ui.move_to(x_bar, -ui.oy);
    assert_eq!(ui.wait_thumb(|(t, _)| t == t0).map(|t| t.0), Some(t0));
    ui.release();
    ui.click(x_bar, t1 - 2);
    ui.wait_thumb(|(t, _)| t > t0).expect("track click pages at 150%");
    ui.key(&[], XK_HOME);
    ui.wait_thumb(|(t, _)| t == t0).expect("Home at 150%");
    ui.key(&[], XK_END);
    ui.wait_thumb(|(_, b)| b == t1).expect("End at 150%");
    assert!(app.alive());
}
