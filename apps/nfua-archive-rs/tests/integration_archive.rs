//! The viewer on private Xvfb displays `:210`–`:214` at 100 %, 150 % and 200 %: window size,
//! hard-pixel text, uniform borders, seamless bands, keyboard navigation and a clean exit.
//!
//! Every process gets a cleared environment with a private `HOME` / `XDG_RUNTIME_DIR` and a
//! 1-byte core limit; only our own child PIDs are ever signalled.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nfua_archive_core::job::{self, CompressJob};
use nfua_archive_core::{ArchiveFormat, JobControl, Level};
use nfua_common_rs::shm_surface::PhysicalKeys;
use nfua_common_rs::snap::{snap, snap_border};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, ImageFormat, InputFocus, MapState, Window, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;

const XK_DOWN: u32 = 0xff54;
const XK_RETURN: u32 = 0xff0d;
const XK_BACKSPACE: u32 = 0xff08;
const XK_ESCAPE: u32 = 0xff1b;

/// Only one test at a time picks and starts an Xvfb display.
static DISPLAY_PICK: Mutex<()> = Mutex::new(());

/// Our own child: SIGTERM, then SIGKILL, always reaped.
struct ProcGuard(Option<Child>);

impl ProcGuard {
    fn wait_exit(&mut self, limit: Duration) -> Option<std::process::ExitStatus> {
        let c = self.0.as_mut()?;
        let t0 = Instant::now();
        while t0.elapsed() < limit {
            if let Ok(Some(st)) = c.try_wait() {
                self.0 = None;
                return Some(st);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            // SAFETY: signalling our own child by PID.
            unsafe { libc::kill(c.id() as libc::pid_t, libc::SIGTERM) };
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(800) {
                if let Ok(Some(_)) = c.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct DirGuard(PathBuf);
impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn display_free(d: u32) -> bool {
    !Path::new(&format!("/tmp/.X{d}-lock")).exists() && !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
}

/// Start Xvfb on the first free display of `:210`–`:214`.
fn spawn_xvfb(dpi: u32) -> (u32, ProcGuard) {
    let _pick = DISPLAY_PICK.lock().unwrap_or_else(|e| e.into_inner());
    let d = (210..=214).find(|&d| display_free(d)).expect("no free Xvfb display in :210..:214");
    let child = Command::new("prlimit")
        .args(["--core=1:1", "--", "Xvfb", &format!(":{d}"), "-screen", "0", "3840x2160x24", "-dpi", &dpi.to_string(), "-noreset", "-nolisten", "tcp"])
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn Xvfb");
    let guard = ProcGuard(Some(child));
    let sock = PathBuf::from(format!("/tmp/.X11-unix/X{d}"));
    let t0 = Instant::now();
    while !sock.exists() && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(sock.exists(), "Xvfb :{d} did not start");
    (d, guard)
}

/// A tar.zst with a Ukrainian folder and a file next to it.
fn make_fixture(tmp: &Path) -> PathBuf {
    let src = tmp.join("src");
    let folder = src.join("Звіт_2026");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("їжак ґанок є.txt"), "Добрий день, світе!\n".repeat(200)).unwrap();
    fs::write(folder.join("дані.csv"), "a,b,c\n1,2,3\n".repeat(50)).unwrap();
    fs::write(src.join("readme.txt"), "hello\n").unwrap();
    let out = tmp.join("fixture.tar.zst");
    let job = CompressJob {
        sources: vec![folder, src.join("readme.txt")],
        output: out.clone(),
        format: ArchiveFormat::TarZst,
        level: Level::Normal,
        threads: 1,
        password: None,
        encrypt_names: false,
        store_symlinks: true,
        one_file_system: true,
    };
    job::compress(&job, &JobControl::new()).expect("compress fixture")
}

fn atom(conn: &RustConnection, name: &str) -> u32 {
    conn.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom
}

fn title(conn: &RustConnection, win: Window) -> String {
    let (net, utf8) = (atom(conn, "_NET_WM_NAME"), atom(conn, "UTF8_STRING"));
    conn.get_property(false, win, net, utf8, 0, 1024)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| String::from_utf8_lossy(&r.value).into_owned())
        .unwrap_or_default()
}

/// The viewer's top-level window, once it is mapped.
fn find_viewer(conn: &RustConnection, root: Window) -> Option<Window> {
    let kids = conn.query_tree(root).ok()?.reply().ok()?.children;
    kids.into_iter().find(|&w| {
        let class = conn
            .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.value)
            .unwrap_or_default();
        let mapped = conn.get_window_attributes(w).ok().and_then(|c| c.reply().ok()).is_some_and(|a| a.map_state == MapState::VIEWABLE);
        mapped && class.starts_with(b"nfua-archive\0")
    })
}

fn wait_for<T>(what: &str, limit: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let t0 = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(t0.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// Window pixels as `(r, g, b)` rows.
struct Shot {
    w: i32,
    h: i32,
    px: Vec<(u8, u8, u8)>,
}

impl Shot {
    fn take(conn: &RustConnection, win: Window) -> Self {
        let g = conn.get_geometry(win).unwrap().reply().unwrap();
        let (w, h) = (i32::from(g.width), i32::from(g.height));
        let img = conn.get_image(ImageFormat::Z_PIXMAP, win, 0, 0, g.width, g.height, !0).unwrap().reply().unwrap();
        let px = img.data.as_chunks::<4>().0.iter().map(|p| (p[2], p[1], p[0])).collect();
        Self { w, h, px }
    }

    fn at(&self, x: i32, y: i32) -> (u8, u8, u8) {
        self.px[(y * self.w + x) as usize]
    }

    fn colours(&self, x0: i32, y0: i32, x1: i32, y1: i32) -> HashSet<(u8, u8, u8)> {
        let mut s = HashSet::new();
        for y in y0..y1 {
            for x in x0..x1 {
                s.insert(self.at(x, y));
            }
        }
        s
    }

    fn save_ppm(&self, path: &Path) {
        let mut out = format!("P6\n{} {}\n255\n", self.w, self.h).into_bytes();
        for p in &self.px {
            out.extend([p.0, p.1, p.2]);
        }
        let _ = fs::write(path, out);
    }
}

fn press(conn: &RustConnection, keys: &PhysicalKeys, keysym: u32) {
    let code = keys.code_for_keysym(keysym).expect("keycode");
    let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, code, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, code, 0, x11rb::NONE, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(40));
}

/// Check one band boundary on a pixel column: `b` rows of `line` ending at `edge`.
fn assert_line(shot: &Shot, x: i32, edge: i32, b: i32, what: &str) {
    let line = shot.at(x, edge - 1);
    for k in 0..b {
        assert_eq!(shot.at(x, edge - 1 - k), line, "{what}: line row {k} at y={}", edge - 1 - k);
    }
    assert_ne!(shot.at(x, edge - 1 - b), line, "{what}: line is thicker than {b} px");
    assert_ne!(shot.at(x, edge), line, "{what}: line runs past y={edge}");
}

fn run_viewer_at(scale: f32, dpi: u32, lang: &str, theme: &str) {
    let tmp = std::env::temp_dir().join(format!("nfua-archive-test-{}-{}", std::process::id(), dpi));
    let _ = fs::remove_dir_all(&tmp);
    let _dir = DirGuard(tmp.clone());
    for d in ["home/.config", "home/.local/share", "home/.cache", "rt"] {
        fs::create_dir_all(tmp.join(d)).unwrap();
    }
    fs::set_permissions(tmp.join("rt"), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let archive = make_fixture(&tmp);
    let (d, _xvfb) = spawn_xvfb(dpi);
    let disp = format!(":{d}");

    let mut viewer_cmd = Command::new("prlimit");
    viewer_cmd
        .args(["--core=1:1", "--", env!("CARGO_BIN_EXE_nfua-archive-rs")])
        .arg(&archive)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("DISPLAY", &disp)
        .env("HOME", tmp.join("home"))
        .env("XDG_CONFIG_HOME", tmp.join("home/.config"))
        .env("XDG_DATA_HOME", tmp.join("home/.local/share"))
        .env("XDG_CACHE_HOME", tmp.join("home/.cache"))
        .env("XDG_RUNTIME_DIR", tmp.join("rt"));
    nfua_common_rs::test_env::command_with_scale(&mut viewer_cmd, &scale.to_string())
        .env("NFUA_SHELL_FONT_SMOOTHING", "off")
        .env("NFUA_LANG", lang)
        .env("NFUA_SHELL_THEME", theme)
        .env("LANG", "C.UTF-8")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut viewer = ProcGuard(Some(viewer_cmd.spawn().expect("spawn viewer")));

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("connect to the private display");
    let root = conn.setup().roots[screen_num].root;
    let keys = PhysicalKeys::from_connection(&conn);
    // Pointer out of the way so no hover highlight shows.
    let _ = conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, 0, 0, 0);
    let _ = conn.flush();

    let win = wait_for("the viewer window", Duration::from_secs(10), || find_viewer(&conn, root));
    let root_title = wait_for("the archive to load", Duration::from_secs(10), || {
        let t = title(&conn, win);
        t.starts_with("fixture.tar.zst").then_some(t)
    });
    assert!(!root_title.contains('\u{203a}'), "starts at the archive root: {root_title}");
    std::thread::sleep(Duration::from_millis(250));

    // 1. Size: 900 x 600 logical, snapped.
    let shot = Shot::take(&conn, win);
    assert_eq!((shot.w, shot.h), (snap(900.0, scale), snap(600.0, scale)), "window size at {scale}");
    if let Some(dir) = std::env::var_os("NFUA_ARCHIVE_TEST_SHOTS") {
        shot.save_ppm(&PathBuf::from(dir).join(format!("viewer-{}-{theme}.ppm", (scale * 100.0) as u32)));
    }

    // 2. Bands down the right edge: toolbar, address bar, list header, list, status bar. Each
    //    pixel belongs to its band, and every separator is exactly one border wide.
    let b = snap_border(1.0, scale);
    let (w, h) = (shot.w, shot.h);
    let hl = h as f32 / scale;
    let t_edge = snap(40.0, scale);
    let a_edge = snap(68.0, scale);
    let h_edge = snap(92.0, scale);
    let s_edge = snap(hl - 24.0, scale);
    let x = w - 2;
    assert_line(&shot, x, t_edge, b, "toolbar bottom");
    assert_line(&shot, x, a_edge, b, "address bar bottom");
    assert_line(&shot, x, h_edge, b, "list header bottom");
    let status_line = shot.at(x, s_edge);
    for k in 0..b {
        assert_eq!(shot.at(x, s_edge + k), status_line, "status bar top line row {k}");
    }
    assert_ne!(shot.at(x, s_edge + b), status_line, "status line thicker than {b}");
    assert_ne!(shot.at(x, s_edge - 1), status_line, "status line starts early");
    let bands = [
        (0, t_edge - b),
        (t_edge - b, t_edge),
        (t_edge, a_edge - b),
        (a_edge - b, a_edge),
        (a_edge, h_edge - b),
        (h_edge - b, h_edge),
        (h_edge, s_edge),
        (s_edge, s_edge + b),
        (s_edge + b, h),
    ];
    for (y0, y1) in bands {
        let c = shot.at(x, y0);
        for y in y0..y1 {
            assert_eq!(shot.at(x, y), c, "seam or stray pixel at y={y} (band {y0}..{y1}) at {scale}");
        }
    }

    // 3. The splitter: tree, then a border-wide line, then splitter fill, then the list.
    let ys = s_edge - snap(6.0, scale);
    let (sx0, sx1) = (snap(220.0, scale), snap(224.0, scale));
    let tree_bg = shot.at(sx0 - 1, ys);
    let split_line = shot.at(sx0, ys);
    assert_ne!(tree_bg, split_line);
    for k in 0..b {
        assert_eq!(shot.at(sx0 + k, ys), split_line);
    }
    for xx in sx0 + b..sx1 {
        assert_ne!(shot.at(xx, ys), split_line, "splitter line wider than {b}");
    }
    assert_ne!(shot.at(sx1, ys), shot.at(sx1 - 1, ys), "list starts right after the splitter");

    // 4. Hard pixels: the list rows hold only a handful of flat colours (no antialiasing).
    let list_colours = shot.colours(sx1, h_edge, w, s_edge);
    assert!(list_colours.len() >= 3, "rows are drawn: {list_colours:?}");
    assert!(list_colours.len() <= 8, "no antialiased text in the list at {scale}: {} colours {list_colours:?}", list_colours.len());
    let status_colours = shot.colours(0, s_edge + b, w, h);
    assert!(status_colours.len() <= 3, "status bar text is hard-pixel: {status_colours:?}");

    // 5. Keyboard: ↓ selects the Ukrainian folder, Enter opens it.
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    press(&conn, &keys, XK_DOWN);
    press(&conn, &keys, XK_RETURN);
    let inner = wait_for("the folder to open", Duration::from_secs(5), || {
        let t = title(&conn, win);
        t.contains("Звіт_2026").then_some(t)
    });
    assert!(inner.starts_with("fixture.tar.zst \u{203a} Звіт_2026"), "breadcrumb: {inner}");
    std::thread::sleep(Duration::from_millis(150));
    let shot2 = Shot::take(&conn, win);
    let changed = (a_edge - snap(28.0, scale)..a_edge).any(|y| (0..w).any(|xx| shot.at(xx, y) != shot2.at(xx, y)));
    assert!(changed, "the address bar shows the new breadcrumb");

    // Backspace goes back up.
    press(&conn, &keys, XK_BACKSPACE);
    wait_for("the root again", Duration::from_secs(5), || (title(&conn, win) == root_title).then_some(()));

    // 6. Esc closes through the viewer's own path.
    press(&conn, &keys, XK_ESCAPE);
    let st = viewer.wait_exit(Duration::from_secs(5)).expect("the viewer exits on Esc");
    assert!(st.success(), "clean exit: {st}");
    drop(conn);
}

#[test]
fn archive_viewer_at_100_percent_light() {
    run_viewer_at(1.0, 96, "en", "light");
}

#[test]
fn archive_viewer_at_150_percent_ukrainian() {
    run_viewer_at(1.5, 144, "uk", "dark");
}

#[test]
fn archive_viewer_at_200_percent() {
    run_viewer_at(2.0, 192, "en", "dark");
}

/// The viewer without X, in a cleared environment: a private `HOME` and a `PATH` without
/// `~/.local/bin`, so it lists through the worker built with it (its own `--arcworker` mode)
/// and never through an installed one.
fn headless(tmp: &Path) -> Command {
    let home = tmp.join("home");
    fs::create_dir_all(&home).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-archive-rs"));
    c.env_clear().env("HOME", &home).env("XDG_CONFIG_HOME", home.join(".config")).env("PATH", "/usr/bin:/bin").env("LANG", "C.UTF-8");
    c
}

#[test]
fn archive_headless_list_shows_the_ukrainian_names() {
    let tmp = std::env::temp_dir().join(format!("nfua-archive-test-list-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let _dir = DirGuard(tmp.clone());
    let archive = make_fixture(&tmp);
    // The binary lists through its own sandboxed worker mode (`--arcworker`).
    let out = headless(&tmp).arg("--list").arg(&archive).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("Звіт_2026/їжак ґанок є.txt\t"), "{text}");
    assert!(text.contains("readme.txt"));
    assert!(text.contains("tar.zst"));
}

#[test]
fn headless_list_takes_relative_paths_and_names_a_bad_one_once() {
    let tmp = std::env::temp_dir().join(format!("nfua-archive-test-rel-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let _dir = DirGuard(tmp.clone());
    make_fixture(&tmp);
    let run = |arg: &str| headless(&tmp).arg("--list").arg(arg).current_dir(&tmp).output().unwrap();
    let out = run("fixture.tar.zst");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("readme.txt"));
    let up = format!("../{}/./fixture.tar.zst", tmp.file_name().unwrap().to_str().unwrap());
    let out = run(&up);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // A named pipe fails at once, and the error names it exactly once.
    let fifo = tmp.join("fifo.txt");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: valid C string.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let t0 = Instant::now();
    let out = run("fifo.txt");
    assert!(t0.elapsed() < Duration::from_secs(5), "took {:?}", t0.elapsed());
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(err.matches("fifo.txt").count(), 1, "{err}");
    assert!(err.contains("named pipe"), "{err}");
    let out = run("missing.zip");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert_eq!(err.matches("missing.zip").count(), 1, "{err}");
}
