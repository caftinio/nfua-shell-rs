//! Live tests against the real `nfua-wm` binary on a private hidden Xvfb (`:252` and up, 3840x2160, 200 %).
//!
//! Every test gets its own server, home, config and runtime folder; the tests take turns on the
//! display. Processes are ended by pid only and die with the test thread; core dumps are off.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::thread::sleep;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::properties::{WmHints, WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::CURRENT_TIME;

#[path = "features/mod.rs"]
mod features;

static TURN: Mutex<()> = Mutex::new(());
const DISPLAYS: std::ops::RangeInclusive<u32> = 252..=259;

/// Private displays to use: `NFUA_WM_TEST_DISPLAYS=<first>-<last>` (both at least 100) overrides the
/// default range, so parallel runs on one machine never share a server.
fn displays() -> std::ops::RangeInclusive<u32> {
    let parsed = std::env::var("NFUA_WM_TEST_DISPLAYS").ok().and_then(|v| {
        let (a, b) = v.split_once('-')?;
        let (a, b) = (a.trim().parse::<u32>().ok()?, b.trim().parse::<u32>().ok()?);
        (100 <= a && a <= b).then_some(a..=b)
    });
    parsed.unwrap_or(DISPLAYS)
}

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        UTF8_STRING, WM_S0, WM_PROTOCOLS, WM_DELETE_WINDOW, WM_TAKE_FOCUS, WM_STATE, WM_CHANGE_STATE,
        _MOTIF_WM_HINTS, _NET_SUPPORTED, _NET_SUPPORTING_WM_CHECK, _NET_WM_NAME, _NET_CLIENT_LIST,
        _NET_CLIENT_LIST_STACKING, _NET_ACTIVE_WINDOW, _NET_NUMBER_OF_DESKTOPS, _NET_CURRENT_DESKTOP,
        _NET_WORKAREA, _NET_DESKTOP_GEOMETRY, _NET_SHOWING_DESKTOP, _NET_CLOSE_WINDOW,
        _NET_MOVERESIZE_WINDOW, _NET_WM_MOVERESIZE, _NET_FRAME_EXTENTS, _NET_REQUEST_FRAME_EXTENTS,
        _NET_WM_DESKTOP, _NET_WM_PID, _NET_WM_USER_TIME, _NET_WM_STRUT, _NET_WM_STRUT_PARTIAL,
        _NET_WM_WINDOW_TYPE, _NET_WM_WINDOW_TYPE_DESKTOP, _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_WINDOW_TYPE_DIALOG, _NET_WM_WINDOW_TYPE_NORMAL, _NET_WM_WINDOW_TYPE_SPLASH,
        _NET_WM_WINDOW_TYPE_NOTIFICATION, _NET_WM_WINDOW_TYPE_TOOLTIP, _NET_WM_WINDOW_TYPE_POPUP_MENU,
        _NET_WM_WINDOW_TYPE_DROPDOWN_MENU, _NET_WM_WINDOW_TYPE_DND, _NET_WM_WINDOW_TYPE_UTILITY,
        _NET_WM_STATE, _NET_WM_STATE_FULLSCREEN, _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_MAXIMIZED_VERT, _NET_WM_STATE_HIDDEN, _NET_WM_STATE_ABOVE, _NET_WM_STATE_BELOW,
        _NET_WM_STATE_FOCUSED, _NET_WM_STATE_SKIP_TASKBAR, _NET_WM_STATE_SKIP_PAGER,
        _NFUA_CSD_RADIUS, _NFUA_SHELL_POPUP, _NFUA_WM_SNAP_RECT, _NFUA_FULLSCREEN_ACTIVE, _NFUA_FULLSCREEN_PID,
        _NFUA_WALLPAPER_BLUR_SEQ,
    }
}

/// Child process with no core dumps that cannot outlive the test thread.
fn spawn(cmd: &mut Command) -> Child {
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            let lim = libc::rlimit { rlim_cur: 1, rlim_max: 1 };
            libc::setrlimit(libc::RLIMIT_CORE, &lim);
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    cmd.spawn().expect("spawn")
}

fn wait_exit(child: &mut Child, limit: Duration) -> Option<i32> {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if let Ok(Some(st)) = child.try_wait() {
            return Some(st.code().unwrap_or(-1));
        }
        sleep(Duration::from_millis(5));
    }
    None
}

fn signal(child: &Child, sig: i32) {
    // SAFETY: our own child, not reaped yet.
    unsafe { libc::kill(child.id() as libc::pid_t, sig) };
}

struct Lab {
    xvfb: Child,
    wms: Vec<Child>,
    display: String,
    dir: PathBuf,
    conn: RustConnection,
    root: Window,
    a: Atoms,
    _turn: MutexGuard<'static, ()>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        for c in self.wms.iter_mut().chain([&mut self.xvfb]) {
            signal(c, libc::SIGTERM);
            if wait_exit(c, Duration::from_secs(3)).is_none() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Lab {
    /// Server only, no window manager yet.
    fn bare(tag: &str) -> Self {
        Self::server(tag, &[])
    }

    /// The same with more server options.
    fn server(tag: &str, options: &[&str]) -> Self {
        let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("nfua-wm-it-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for d in ["home", "config/nfua/shell", "config/nfua/wm", "cache", "run"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        fs::set_permissions(dir.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(dir.join("config/nfua/shell/theme.json"), r##"{"apps":"dark","shell":"dark"}"##).unwrap();
        fs::write(dir.join("config/nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
        // Default non-physics integration tests to immediate geometry/opacity; physics tests
        // opt back in explicitly via `Lab::with` or `lab.frames_config`.
        fs::write(dir.join("config/nfua/wm/config.json"), r#"{"window_physics":"off"}"#).unwrap();
        // Stand-in for the Shut Down box that Alt+F4 on the desktop starts: it only writes down its call.
        let stand_in = dir.join("shutdown-dialog.sh");
        let log = dir.join("shutdown-dialog.log");
        fs::write(&stand_in, format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display())).unwrap();
        fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755)).unwrap();
        let n = displays()
            .into_iter()
            .find(|n| {
                !Path::new(&format!("/tmp/.X{n}-lock")).exists()
                    && !Path::new(&format!("/tmp/.X11-unix/X{n}")).exists()
            })
            .expect("a free private display");
        let display = format!(":{n}");
        let xvfb = spawn(
            Command::new("Xvfb")
                .args([&display, "-noreset", "-screen", "0", "3840x2160x24", "-nolisten", "tcp"])
                .args(options)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("XDG_RUNTIME_DIR", dir.join("run"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        );
        let end = Instant::now() + Duration::from_secs(10);
        let conn = loop {
            match x11rb::connect(Some(&display)) {
                Ok((c, _)) => break c,
                Err(e) => assert!(Instant::now() < end, "Xvfb {display}: {e}"),
            }
            sleep(Duration::from_millis(20));
        };
        let root = conn.setup().roots[0].root;
        let a = Atoms::new(&conn).unwrap().reply().unwrap();
        Self { xvfb, wms: Vec::new(), display, dir, conn, root, a, _turn: turn }
    }

    /// Server with a running window manager.
    fn new(tag: &str) -> Self {
        let mut lab = Self::bare(tag);
        lab.start_wm(&[]);
        lab
    }

    /// Server with a running window manager and these settings.
    fn with(tag: &str, config: Value) -> Self {
        let mut lab = Self::bare(tag);
        lab.configure(config);
        lab.start_wm(&[]);
        lab
    }

    /// Settings for the next window manager.
    fn configure(&self, mut config: Value) {
        if let Some(obj) = config.as_object_mut() {
            obj.entry("window_physics").or_insert_with(|| serde_json::json!("off"));
        }
        fs::create_dir_all(self.dir.join("config/nfua/wm")).unwrap();
        fs::write(self.dir.join("config/nfua/wm/config.json"), config.to_string()).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-wm"));
        c.args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &self.display)
            .env("HOME", self.dir.join("home"))
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env("XDG_RUNTIME_DIR", self.dir.join("run"))
            .env("NFUA_HARNESS", "1")
            .env("NFUA_WM_SHUTDOWN_CMD", format!("{} --shutdown-dialog", self.dir.join("shutdown-dialog.sh").display()))
            .stdin(Stdio::null());
        nfua_common_rs::test_env::command_with_scale(&mut c, "2");
        c
    }

    /// Calls of the Shut Down box stand-in so far.
    fn shutdown_dialog_calls(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("shutdown-dialog.log"))
            .map(|t| t.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn cli(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn status(&self) -> Value {
        let out = self.cli(&["--status"]);
        serde_json::from_slice(&out.stdout).expect("status json")
    }

    fn ask(&self, line: &str) -> nfua_common_rs::ipc::AskResult {
        let uid = nfua_common_rs::paths::real_uid();
        let disp = nfua_common_rs::ipc::display_id(Some(&self.display));
        let sock = self.dir.join("run").join(format!("nfua-wm-{uid}-{disp}.sock"));
        nfua_common_rs::ipc::ask(&sock, line, Duration::from_secs(2))
    }

    /// Start a WM and wait until it answers. Returns its index in `wms`.
    fn start_wm(&mut self, args: &[&str]) -> usize {
        let child = spawn(&mut self.command(args));
        let pid = child.id();
        self.wms.push(child);
        until("the WM to answer", || self.status()["pid"] == pid);
        self.wms.len() - 1
    }

    fn stop_wm(&mut self, i: usize) {
        signal(&self.wms[i], libc::SIGTERM);
        assert_eq!(wait_exit(&mut self.wms[i], Duration::from_secs(5)), Some(0), "clean exit");
    }

    /// Wait until the WM has handled everything sent so far.
    fn settle(&self) {
        self.conn.sync().unwrap();
        // A status round trip only answers after the pending X events are drained.
        for _ in 0..2 {
            self.status();
            self.conn.sync().unwrap();
        }
    }

    // ---- windows ----

    /// Unmapped top-level window.
    fn raw_window(&self, x: i16, y: i16, w: u16, h: u16) -> Window {
        let win = self.conn.generate_id().unwrap();
        let mask = EventMask::STRUCTURE_NOTIFY | EventMask::BUTTON_PRESS | EventMask::PROPERTY_CHANGE;
        self.conn
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT, win, self.root, x, y, w, h, 0,
                WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(0x00_80_00).event_mask(mask),
            )
            .unwrap();
        win
    }

    fn typed(&self, kind: u32, x: i16, y: i16, w: u16, h: u16) -> Window {
        let win = self.raw_window(x, y, w, h);
        self.conn
            .change_property32(PropMode::REPLACE, win, self.a._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, &[kind])
            .unwrap();
        win
    }

    fn title(&self, win: Window, t: &str) {
        self.conn
            .change_property8(PropMode::REPLACE, win, self.a._NET_WM_NAME, self.a.UTF8_STRING, t.as_bytes())
            .unwrap();
    }

    fn user_position(&self, win: Window, x: i32, y: i32) {
        let mut h = WmSizeHints::new();
        h.position = Some((WmSizeHintsSpecification::UserSpecified, x, y));
        h.set_normal_hints(&self.conn, win).unwrap();
    }

    fn map(&self, win: Window) {
        self.conn.map_window(win).unwrap();
        self.conn.flush().unwrap();
    }

    fn map_managed(&self, win: Window) {
        self.map(win);
        until("the window to be managed", || self.client_list().contains(&win));
        self.settle();
    }

    /// A placed, mapped, titled normal window.
    fn normal(&self, x: i16, y: i16, w: u16, h: u16) -> Window {
        let win = self.raw_window(x, y, w, h);
        self.user_position(win, x.into(), y.into());
        self.title(win, "Test window");
        self.map_managed(win);
        win
    }

    // ---- reading ----

    fn prop32(&self, win: Window, prop: u32) -> Vec<u32> {
        let r = self.conn.get_property(false, win, prop, AtomEnum::ANY, 0, 1024).unwrap().reply().unwrap();
        r.value32().map(Iterator::collect).unwrap_or_default()
    }

    fn client_list(&self) -> Vec<u32> {
        self.prop32(self.root, self.a._NET_CLIENT_LIST)
    }

    fn stacking(&self) -> Vec<u32> {
        self.prop32(self.root, self.a._NET_CLIENT_LIST_STACKING)
    }

    fn active(&self) -> u32 {
        self.prop32(self.root, self.a._NET_ACTIVE_WINDOW).first().copied().unwrap_or(0)
    }

    fn workarea(&self) -> Vec<u32> {
        self.prop32(self.root, self.a._NET_WORKAREA)[..4].to_vec()
    }

    fn states(&self, win: Window) -> Vec<u32> {
        self.prop32(win, self.a._NET_WM_STATE)
    }

    fn extents(&self, win: Window) -> Vec<u32> {
        self.prop32(win, self.a._NET_FRAME_EXTENTS)
    }

    fn parent(&self, win: Window) -> Window {
        self.conn.query_tree(win).unwrap().reply().unwrap().parent
    }

    /// Client area in root coordinates.
    fn inner(&self, win: Window) -> (i32, i32, i32, i32) {
        let g = self.conn.get_geometry(win).unwrap().reply().unwrap();
        let t = self.conn.translate_coordinates(win, self.root, 0, 0).unwrap().reply().unwrap();
        (t.dst_x.into(), t.dst_y.into(), g.width.into(), g.height.into())
    }

    /// Frame (parent) geometry.
    fn outer(&self, win: Window) -> (i32, i32, i32, i32) {
        self.inner(self.parent(win))
    }

    fn viewable(&self, win: Window) -> bool {
        self.conn.get_window_attributes(win).unwrap().reply().unwrap().map_state == MapState::VIEWABLE
    }

    fn pixel(&self, x: i32, y: i32) -> u32 {
        let img = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, self.root, x as i16, y as i16, 1, 1, !0)
            .unwrap()
            .reply()
            .unwrap();
        u32::from_le_bytes(img.data[..4].try_into().unwrap()) & 0xff_ff_ff
    }

    fn input_focus(&self) -> Window {
        self.conn.get_input_focus().unwrap().reply().unwrap().focus
    }

    /// Real server stacking of root children, bottom to top, reduced to `wins` (or their frames).
    fn real_stack(&self, wins: &[Window]) -> Vec<Window> {
        let kids = self.conn.query_tree(self.root).unwrap().reply().unwrap().children;
        kids.iter()
            .filter_map(|k| wins.iter().copied().find(|&w| w == *k || self.parent(w) == *k))
            .collect()
    }

    // ---- requests ----

    fn message(&self, win: Window, kind: u32, data: [u32; 5]) {
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        self.conn.send_event(false, self.root, mask, ClientMessageEvent::new(32, win, kind, data)).unwrap();
        self.settle();
    }

    /// action: 0 remove, 1 add, 2 toggle
    fn change_state(&self, win: Window, action: u32, one: u32, two: u32) {
        self.message(win, self.a._NET_WM_STATE, [action, one, two, 1, 0]);
    }

    fn strut(&self, win: Window, v: [u32; 12]) {
        self.conn
            .change_property32(PropMode::REPLACE, win, self.a._NET_WM_STRUT_PARTIAL, AtomEnum::CARDINAL, &v)
            .unwrap();
    }

    /// 80 px dock along the bottom edge.
    fn dock(&self) -> Window {
        let win = self.typed(self.a._NET_WM_WINDOW_TYPE_DOCK, 0, 2080, 3840, 80);
        self.strut(win, [0, 0, 0, 80, 0, 0, 0, 0, 0, 0, 0, 3839]);
        self.map_managed(win);
        win
    }

    fn pointer(&self, x: i32, y: i32) {
        xtest::fake_input(&self.conn, MOTION_NOTIFY_EVENT, 0, CURRENT_TIME, self.root, x as i16, y as i16, 0)
            .unwrap();
        self.conn.sync().unwrap();
    }

    fn button(&self, b: u8, down: bool) {
        let kind = if down { BUTTON_PRESS_EVENT } else { BUTTON_RELEASE_EVENT };
        xtest::fake_input(&self.conn, kind, b, CURRENT_TIME, self.root, 0, 0, 0).unwrap();
        self.conn.sync().unwrap();
    }

    fn click(&self, x: i32, y: i32) {
        self.pointer(x, y);
        self.button(1, true);
        self.button(1, false);
        self.settle();
    }

    fn drag(&self, from: (i32, i32), to: (i32, i32)) {
        self.pointer(from.0, from.1);
        self.button(1, true);
        self.settle();
        for i in 1..=8 {
            self.pointer(from.0 + (to.0 - from.0) * i / 8, from.1 + (to.1 - from.1) * i / 8);
        }
        self.settle();
        self.button(1, false);
        self.settle();
    }

    fn events(&self) -> Vec<Event> {
        self.conn.sync().unwrap();
        std::iter::from_fn(|| self.conn.poll_for_event().unwrap()).collect()
    }
}

#[track_caller]
fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(8);
    while !ok() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        sleep(Duration::from_millis(5));
    }
}

// -------------------------------------------------------------------------------------------------
// Ownership, takeover, exit
// -------------------------------------------------------------------------------------------------

#[test]
fn owns_wm_s0_and_publishes_identity() {
    let lab = Lab::new("identity");
    let owner = lab.conn.get_selection_owner(lab.a.WM_S0).unwrap().reply().unwrap().owner;
    assert_ne!(owner, x11rb::NONE);
    let check = lab.prop32(lab.root, lab.a._NET_SUPPORTING_WM_CHECK);
    assert_eq!(check, [owner]);
    assert_eq!(lab.prop32(owner, lab.a._NET_SUPPORTING_WM_CHECK), check);
    let name = lab.conn.get_property(false, owner, lab.a._NET_WM_NAME, lab.a.UTF8_STRING, 0, 64);
    assert_eq!(name.unwrap().reply().unwrap().value, b"nfua-wm");
    let supported = lab.prop32(lab.root, lab.a._NET_SUPPORTED);
    for at in [lab.a._NET_WM_STATE_FULLSCREEN, lab.a._NET_WM_STRUT_PARTIAL, lab.a._NET_WM_MOVERESIZE] {
        assert!(supported.contains(&at));
    }
    assert_eq!(lab.prop32(lab.root, lab.a._NET_NUMBER_OF_DESKTOPS), [4]);
    assert_eq!(lab.prop32(lab.root, lab.a._NET_CURRENT_DESKTOP), [0]);
    assert_eq!(lab.prop32(lab.root, lab.a._NET_DESKTOP_GEOMETRY), [3840, 2160]);
    assert_eq!(lab.workarea(), [0, 0, 3840, 2160]);
    let st = lab.status();
    assert_eq!(st["running"], true);
    assert_eq!(st["scale"], 2.0);
    assert_eq!(st["monitors"], serde_json::json!([[0, 0, 3840, 2160]]));
}

#[test]
fn second_wm_is_refused_and_replace_takes_over() {
    let mut lab = Lab::new("replace");
    let win = lab.normal(400, 300, 800, 600);
    let before = lab.inner(win);

    let mut second = spawn(lab.command(&[]).stderr(Stdio::null()));
    assert_eq!(wait_exit(&mut second, Duration::from_secs(5)), Some(1), "must refuse without --replace");
    assert!(lab.status()["running"] == true);

    let old_owner = lab.conn.get_selection_owner(lab.a.WM_S0).unwrap().reply().unwrap().owner;
    lab.start_wm(&["--replace"]);
    assert_eq!(wait_exit(&mut lab.wms[0], Duration::from_secs(5)), Some(0), "old WM exits cleanly");
    let owner = lab.conn.get_selection_owner(lab.a.WM_S0).unwrap().reply().unwrap().owner;
    assert!(owner != x11rb::NONE && owner != old_owner);
    until("the window to be adopted", || lab.client_list() == [win]);
    lab.settle();
    assert!(lab.viewable(win));
    assert_ne!(lab.parent(win), lab.root);
    assert_eq!(lab.inner(win), before, "no drift across the takeover");
    assert_eq!(lab.active(), win);
}

#[test]
fn exit_returns_every_window_to_the_root() {
    let mut lab = Lab::new("exit");
    let shown = lab.normal(400, 300, 800, 600);
    let minimized = lab.normal(500, 400, 700, 500);
    let elsewhere = lab.normal(600, 500, 600, 400);
    lab.message(minimized, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    lab.message(elsewhere, lab.a._NET_WM_DESKTOP, [2, 1, 0, 0, 0]);
    assert!(!lab.viewable(minimized) && !lab.viewable(elsewhere));

    lab.stop_wm(0);
    for w in [shown, minimized, elsewhere] {
        assert_eq!(lab.parent(w), lab.root);
        assert!(lab.viewable(w), "window lost on exit");
    }
    // NorthWest gravity: the client takes the frame's outer corner.
    assert_eq!(lab.inner(shown), (400, 300, 800, 600));
    assert_eq!(lab.conn.get_selection_owner(lab.a.WM_S0).unwrap().reply().unwrap().owner, x11rb::NONE);
    assert!(lab.client_list().is_empty());
    assert!(lab.prop32(lab.root, lab.a._NET_SUPPORTING_WM_CHECK).is_empty());

    // The next WM picks everything up again, with the remembered states.
    lab.start_wm(&[]);
    until("all windows adopted", || lab.client_list().len() == 3);
    lab.settle();
    assert_eq!(lab.outer(shown), (400, 300, 804, 664));
    assert!(!lab.viewable(minimized) && !lab.viewable(elsewhere) && lab.viewable(shown));
    assert_eq!(lab.prop32(elsewhere, lab.a._NET_WM_DESKTOP), [2]);
}

#[test]
fn killed_wm_loses_no_window() {
    let mut lab = Lab::new("sigkill");
    let shown = lab.normal(400, 300, 800, 600);
    let minimized = lab.normal(500, 400, 700, 500);
    lab.message(minimized, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    signal(&lab.wms[0], libc::SIGKILL);
    assert!(wait_exit(&mut lab.wms[0], Duration::from_secs(5)).is_some());
    for w in [shown, minimized] {
        until("the save-set to rescue the window", || lab.parent(w) == lab.root && lab.viewable(w));
    }
}

/// A crash loop: the WM is killed again and again, also while it is still adopting. The fullscreen
/// window must come back fullscreen, and leaving fullscreen must still give back its own size.
#[test]
fn fullscreen_survives_a_crash_loop() {
    let mut lab = Lab::new("crash-loop");
    let fs = lab.normal(400, 300, 1190, 749);
    let max = lab.normal(500, 400, 900, 600);
    let (h, v) = (lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    lab.change_state(max, 1, h, v);
    lab.change_state(fs, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    assert_eq!(lab.inner(fs), (0, 0, 3840, 2160));
    // Kill moments spread from "not connected yet" over "mid-adoption" to "settled".
    for (round, delay_ms) in [0u64, 3, 8, 15, 25, 40, 70, 120, 1].into_iter().enumerate() {
        let i = lab.wms.len() - 1;
        signal(&lab.wms[i], libc::SIGKILL);
        assert!(wait_exit(&mut lab.wms[i], Duration::from_secs(5)).is_some(), "round {round}");
        let child = spawn(&mut lab.command(&[]));
        lab.wms.push(child);
        sleep(Duration::from_millis(delay_ms));
    }
    let i = lab.wms.len() - 1;
    signal(&lab.wms[i], libc::SIGKILL);
    assert!(wait_exit(&mut lab.wms[i], Duration::from_secs(5)).is_some());
    lab.start_wm(&[]);
    until("adoption", || lab.client_list().len() == 2);
    lab.settle();
    assert!(lab.states(fs).contains(&lab.a._NET_WM_STATE_FULLSCREEN), "{:?}", lab.states(fs));
    assert_eq!(lab.inner(fs), (0, 0, 3840, 2160));
    assert!(lab.states(max).contains(&h) && lab.states(max).contains(&v), "{:?}", lab.states(max));
    lab.change_state(fs, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    assert_eq!((lab.inner(fs).2, lab.inner(fs).3), (1190, 749), "own size back");
    lab.change_state(max, 0, h, v);
    assert_eq!((lab.inner(max).2, lab.inner(max).3), (900, 600));
}

/// A WM killed between writing `_NET_WM_STATE` and `WM_STATE` leaves the two disagreeing: the next
/// one follows `_NET_WM_STATE`, the one written last.
#[test]
fn adoption_follows_the_state_written_last() {
    let mut lab = Lab::new("half-written");
    let restored = lab.normal(400, 300, 800, 600);
    let minimized = lab.normal(500, 400, 700, 500);
    signal(&lab.wms[0], libc::SIGKILL);
    assert!(wait_exit(&mut lab.wms[0], Duration::from_secs(5)).is_some());
    for w in [restored, minimized] {
        until("the save-set to rescue the window", || lab.parent(w) == lab.root && lab.viewable(w));
    }
    let (c, a) = (&lab.conn, &lab.a);
    c.change_property32(PropMode::REPLACE, restored, a._NET_WM_STATE, AtomEnum::ATOM, &[]).unwrap();
    c.change_property32(PropMode::REPLACE, restored, a.WM_STATE, a.WM_STATE, &[3, 0]).unwrap();
    c.change_property32(PropMode::REPLACE, minimized, a._NET_WM_STATE, AtomEnum::ATOM, &[a._NET_WM_STATE_HIDDEN])
        .unwrap();
    c.change_property32(PropMode::REPLACE, minimized, a.WM_STATE, a.WM_STATE, &[1, 0]).unwrap();
    c.sync().unwrap();
    lab.start_wm(&[]);
    until("adoption", || lab.client_list().len() == 2);
    lab.settle();
    assert!(lab.viewable(restored), "restored last");
    assert!(!lab.viewable(minimized), "minimized last");
    assert!(lab.states(minimized).contains(&lab.a._NET_WM_STATE_HIDDEN));
    assert_eq!(lab.prop32(minimized, lab.a.WM_STATE).first(), Some(&3));
}

#[test]
fn maximized_restore_rect_survives_a_wm_restart() {
    let mut lab = Lab::new("restart-max");
    let win = lab.normal(400, 300, 800, 600);
    let (h, v) = (lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    lab.change_state(win, 1, h, v);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));
    lab.start_wm(&["--replace"]);
    until("adoption", || lab.client_list() == [win]);
    lab.settle();
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));
    lab.change_state(win, 0, h, v);
    assert_eq!(lab.outer(win), (400, 300, 804, 664));
}

// -------------------------------------------------------------------------------------------------
// Framing
// -------------------------------------------------------------------------------------------------

#[test]
fn normal_window_gets_a_frame_and_the_focus() {
    let lab = Lab::new("frame");
    let win = lab.normal(400, 300, 800, 600);
    assert_ne!(lab.parent(win), lab.root, "reparented");
    assert_eq!(lab.outer(win), (400, 300, 804, 664));
    assert_eq!(lab.inner(win), (402, 362, 800, 600));
    assert_eq!(lab.extents(win), [2, 2, 62, 2]);
    assert_eq!(lab.client_list(), [win]);
    assert_eq!(lab.stacking(), [win]);
    assert_eq!(lab.active(), win);
    assert_eq!(lab.input_focus(), win);
    assert_eq!(lab.prop32(win, lab.a.WM_STATE)[0], 1);
    assert_eq!(lab.prop32(win, lab.a._NET_WM_DESKTOP), [0]);
    assert!(lab.states(win).contains(&lab.a._NET_WM_STATE_FOCUSED));

    // Real pixels: 2 px border on all sides, black active title, client colour inside.
    for (x, y) in [(400, 300), (401, 600), (1203, 600), (800, 963), (800, 301)] {
        assert_eq!(lab.pixel(x, y), 0x4c4e51, "border at {x},{y}");
    }
    assert_eq!(lab.pixel(900, 304), 0x000000);
    assert_eq!(lab.pixel(800, 700), 0x008000);
    let title_row: Vec<u32> = (404..700).map(|x| lab.pixel(x, 333)).collect();
    assert!(title_row.contains(&0xffffff), "title text is drawn");
    assert!(title_row.iter().all(|p| [0, 0xffffff].contains(p)), "hard pixels only");

    // A second window takes the focus; the first one turns inactive.
    let other = lab.normal(1600, 300, 800, 600);
    assert_eq!(lab.active(), other);
    assert_eq!(lab.client_list(), [win, other]);
    assert_eq!(lab.pixel(400, 300), 0x3a3b3d);
    assert_eq!(lab.pixel(900, 304), 0x2a2a2a);
    assert_eq!(lab.pixel(1600, 300), 0x4c4e51);

    // Closing hands the focus back.
    lab.conn.destroy_window(other).unwrap();
    until("focus to return", || lab.active() == win && lab.input_focus() == win);
    assert_eq!(lab.client_list(), [win]);
}

#[test]
fn types_and_motif_hints_decide_decorations() {
    let lab = Lab::new("types");
    let a = &lab.a;
    for kind in [
        a._NET_WM_WINDOW_TYPE_DESKTOP, a._NET_WM_WINDOW_TYPE_DOCK, a._NET_WM_WINDOW_TYPE_SPLASH,
        a._NET_WM_WINDOW_TYPE_NOTIFICATION, a._NET_WM_WINDOW_TYPE_TOOLTIP, a._NET_WM_WINDOW_TYPE_POPUP_MENU,
        a._NET_WM_WINDOW_TYPE_DROPDOWN_MENU, a._NET_WM_WINDOW_TYPE_DND,
    ] {
        let w = lab.typed(kind, 100, 120, 300, 200);
        lab.user_position(w, 100, 120);
        lab.map_managed(w);
        assert_eq!(lab.extents(w), [0, 0, 0, 0]);
        assert_eq!(lab.inner(w), (100, 120, 300, 200));
        lab.conn.destroy_window(w).unwrap();
        lab.settle();
    }
    for kind in [a._NET_WM_WINDOW_TYPE_NORMAL, a._NET_WM_WINDOW_TYPE_DIALOG, a._NET_WM_WINDOW_TYPE_UTILITY] {
        let w = lab.typed(kind, 100, 100, 300, 200);
        lab.map_managed(w);
        assert_eq!(lab.extents(w), [2, 2, 62, 2]);
        lab.conn.destroy_window(w).unwrap();
        lab.settle();
    }

    // Client-side decorations, switched on and off at runtime without moving the frame corner.
    let csd = lab.raw_window(500, 400, 640, 480);
    lab.user_position(csd, 500, 400);
    let motif = |deco: u32| {
        let m = a._MOTIF_WM_HINTS;
        lab.conn.change_property32(PropMode::REPLACE, csd, m, m, &[2, 0, deco, 0, 0]).unwrap();
        lab.settle();
    };
    motif(0);
    lab.map_managed(csd);
    assert_eq!(lab.extents(csd), [0, 0, 0, 0]);
    assert_eq!(lab.outer(csd), (500, 400, 640, 480));
    motif(1);
    assert_eq!(lab.extents(csd), [2, 2, 62, 2]);
    assert_eq!(lab.outer(csd), (500, 400, 644, 544));
    motif(0);
    assert_eq!(lab.outer(csd), (500, 400, 640, 480));

    // Frame extents of a window that is not mapped yet.
    let w = lab.raw_window(0, 0, 100, 100);
    lab.message(w, a._NET_REQUEST_FRAME_EXTENTS, [0; 5]);
    assert_eq!(lab.extents(w), [2, 2, 62, 2]);
}

/// Colour of the striped desktop at row `y`: a different colour every 4 rows, so any vertical
/// shift of its picture shows.
fn stripe(y: i32) -> u32 {
    let band = (y / 4) as u32;
    0x01_00_00 * (band % 251) + 0x00_01_00 * (band * 7 % 253) + 0x40
}

/// A game window maps without a background (`BackPixmap::NONE`) and, before it has drawn anything,
/// drops its decorations (`_MOTIF_WM_HINTS`): its client moves up inside the frame by the title bar
/// height. The server copies the window's contents along with every move, and the contents of a
/// window that never drew are only the stale screen it was mapped over: copied 62 px up, the whole
/// desktop under it jumps up by one title bar, with a ghost band of the old picture at the bottom.
#[test]
fn unpainted_window_losing_its_title_bar_does_not_shift_the_screen() {
    let lab = Lab::new("stale-shift");
    let c = &lab.conn;
    let a = &lab.a;
    // Striped desktop, painted once.
    let desk = lab.typed(a._NET_WM_WINDOW_TYPE_DESKTOP, 0, 0, 3840, 2160);
    lab.map_managed(desk);
    let gc = c.generate_id().unwrap();
    c.create_gc(gc, desk, &CreateGCAux::new()).unwrap();
    for y in (0..2160).step_by(4) {
        c.change_gc(gc, &ChangeGCAux::new().foreground(stripe(y))).unwrap();
        c.poly_fill_rectangle(desk, gc, &[Rectangle { x: 0, y: y as i16, width: 3840, height: 4 }]).unwrap();
    }
    lab.settle();
    assert_eq!(lab.pixel(800, 500), stripe(500));

    let motif = |win: Window, deco: u32| {
        let m = a._MOTIF_WM_HINTS;
        c.change_property32(PropMode::REPLACE, win, m, m, &[2, 0, deco, 0, 0]).unwrap();
        lab.settle();
    };
    let bare_window = |x: i16, y: i16| {
        let win = c.generate_id().unwrap();
        c.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT, win, lab.root, x, y, 1600, 1000, 0,
            WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().background_pixmap(x11rb::NONE).event_mask(EventMask::STRUCTURE_NOTIFY),
        )
        .unwrap();
        lab.user_position(win, x.into(), y.into());
        win
    };

    // The game: decorated at first, borderless right after the map, before its first frame.
    let game = bare_window(0, 0);
    lab.map_managed(game);
    assert_eq!(lab.inner(game), (2, 62, 1600, 1000));
    motif(game, 0);
    assert_eq!(lab.inner(game), (0, 0, 1600, 1000));
    for y in [100, 300, 500, 900] {
        let p = lab.pixel(800, y);
        assert_ne!(p, stripe(y + 62), "row {y} shows the desktop from 62 rows lower: the screen jumped up");
        assert!(p == 0 || p == stripe(y), "row {y}: neither black nor the desktop in place: {p:06x}");
    }
    // No ghost of the old picture at the bottom edge either.
    let p = lab.pixel(800, 980);
    assert!(p == 0 || p == stripe(980), "bottom band: {p:06x}");

    // A window that has drawn keeps its picture through the same change: no flash, no blanking.
    let app = bare_window(2000, 300);
    lab.map_managed(app);
    let red = c.generate_id().unwrap();
    c.create_gc(red, app, &CreateGCAux::new().foreground(0xd0_20_20)).unwrap();
    c.poly_fill_rectangle(app, red, &[Rectangle { x: 0, y: 0, width: 1600, height: 1000 }]).unwrap();
    lab.settle();
    motif(app, 0);
    assert_eq!(lab.inner(app), (2000, 300, 1600, 1000));
    assert_eq!(lab.pixel(2800, 800), 0xd0_20_20, "the drawn picture moved along");
    motif(app, 1);
    assert_eq!(lab.pixel(2800, 800), 0xd0_20_20, "and back");
}

#[test]
fn override_redirect_windows_are_left_alone_and_stay_on_top() {
    let lab = Lab::new("override");
    let menu = lab.raw_window(450, 400, 300, 300);
    lab.conn
        .change_window_attributes(menu, &ChangeWindowAttributesAux::new().override_redirect(1))
        .unwrap();
    lab.map(menu);
    let a = lab.normal(400, 300, 800, 600);
    let b = lab.normal(420, 320, 800, 600);
    lab.message(a, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.parent(menu), lab.root);
    assert!(!lab.client_list().contains(&menu));
    assert_eq!(lab.real_stack(&[a, b, menu]), [b, a, menu], "raising must not cover popups");
}

// -------------------------------------------------------------------------------------------------
// Struts, states, geometry
// -------------------------------------------------------------------------------------------------

#[test]
fn dock_strut_shrinks_the_workarea() {
    let lab = Lab::new("strut");
    let win = lab.normal(400, 300, 800, 600);
    lab.change_state(win, 1, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));

    let dock = lab.dock();
    assert_eq!(lab.workarea(), [0, 0, 3840, 2080]);
    assert_eq!(lab.prop32(lab.root, lab.a._NET_WORKAREA).len(), 16, "one area per desktop");
    assert_eq!(lab.outer(win), (0, 0, 3840, 2080), "maximized window follows");
    assert_eq!(lab.outer(dock), (0, 2080, 3840, 80));
    assert_eq!(lab.active(), win, "a dock does not take the focus");
    assert_eq!(lab.prop32(dock, lab.a._NET_WM_DESKTOP), [0xFFFF_FFFF]);

    // A second dock with only the legacy property, then a changed strut.
    let top = lab.typed(lab.a._NET_WM_WINDOW_TYPE_DOCK, 0, 0, 3840, 50);
    lab.conn
        .change_property32(PropMode::REPLACE, top, lab.a._NET_WM_STRUT, AtomEnum::CARDINAL, &[0, 0, 50, 0])
        .unwrap();
    lab.map_managed(top);
    assert_eq!(lab.workarea(), [0, 50, 3840, 2030]);
    lab.strut(dock, [0, 0, 0, 120, 0, 0, 0, 0, 0, 0, 0, 3839]);
    until("the new strut", || lab.workarea() == [0, 50, 3840, 1990]);

    lab.conn.destroy_window(top).unwrap();
    lab.conn.unmap_window(dock).unwrap();
    until("the full workarea", || lab.workarea() == [0, 0, 3840, 2160]);
    lab.settle();
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));
}

#[test]
fn fullscreen_and_maximize_transitions_restore_exactly() {
    let lab = Lab::new("states");
    let dock = lab.dock();
    let win = lab.normal(400, 300, 800, 600);
    let frame = lab.parent(win);
    let (full, h, v) = (
        lab.a._NET_WM_STATE_FULLSCREEN, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT,
    );
    let floating = (400, 300, 804, 664);

    lab.change_state(win, 1, h, v);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2080), "exact workarea");
    assert_eq!(lab.extents(win), [0, 0, 62, 0], "no side borders while maximized");
    assert_eq!(lab.inner(win), (0, 62, 3840, 2018));
    assert!(lab.states(win).contains(&h) && lab.states(win).contains(&v));

    lab.change_state(win, 1, full, 0);
    assert_eq!(lab.inner(win), (0, 0, 3840, 2160), "exact monitor, no frame");
    assert_eq!(lab.extents(win), [0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[dock, win]), [dock, win], "fullscreen covers the dock");
    assert_eq!(lab.pixel(10, 2150), 0x008000);
    assert_eq!(lab.parent(win), frame, "no reparent on the way");

    lab.change_state(win, 0, full, 0);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2080), "back to maximized");
    assert_eq!(lab.real_stack(&[dock, win]), [win, dock]);

    lab.change_state(win, 0, h, v);
    assert_eq!(lab.outer(win), floating);
    assert_eq!(lab.extents(win), [2, 2, 62, 2]);

    // Single axes.
    lab.change_state(win, 2, h, 0);
    assert_eq!(lab.outer(win), (0, 300, 3840, 664));
    lab.change_state(win, 2, h, 0);
    lab.change_state(win, 1, v, 0);
    assert_eq!(lab.outer(win), (400, 0, 804, 2080));
    lab.change_state(win, 2, h, v);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2080), "toggle of a half-set pair completes it");
    lab.change_state(win, 2, h, v);
    assert_eq!(lab.outer(win), floating);

    // Requests from the client while maximized or fullscreen do not corrupt the restore geometry.
    lab.change_state(win, 1, full, 0);
    lab.conn.configure_window(win, &ConfigureWindowAux::new().x(7).y(7).width(50).height(50)).unwrap();
    lab.settle();
    assert_eq!(lab.inner(win), (0, 0, 3840, 2160));
    lab.change_state(win, 0, full, 0);
    assert_eq!(lab.outer(win), floating);

    // Started fullscreen: the state is set before mapping.
    let game = lab.raw_window(0, 0, 1280, 720);
    lab.conn
        .change_property32(PropMode::REPLACE, game, lab.a._NET_WM_STATE, AtomEnum::ATOM, &[full])
        .unwrap();
    lab.map_managed(game);
    assert_eq!(lab.inner(game), (0, 0, 3840, 2160));
    assert_eq!(lab.real_stack(&[dock, win, game]), [win, dock, game]);
    // Another window is used: the fullscreen one gives way to it and to the dock.
    lab.message(win, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[dock, win, game]), [game, win, dock]);
}

#[test]
fn monitors_are_followed_live() {
    use x11rb::protocol::randr::{ConnectionExt as _, MonitorInfo};
    let lab = Lab::new("monitors");
    lab.dock();
    let outputs = lab.conn.randr_get_screen_resources(lab.root).unwrap().reply().unwrap().outputs;
    let atom = |n: &[u8]| lab.conn.intern_atom(false, n).unwrap().reply().unwrap().atom;
    let (left, right) = (atom(b"LEFT"), atom(b"RIGHT"));
    let split = |name, x, primary, outputs: Vec<u32>| {
        let m = MonitorInfo {
            name, primary, automatic: false, x, y: 0, width: 1920, height: 2160,
            width_in_millimeters: 500, height_in_millimeters: 500, outputs,
        };
        lab.conn.randr_set_monitor(lab.root, m).unwrap().check().unwrap();
    };
    split(left, 0, true, outputs);
    split(right, 1920, false, vec![]);
    until("two monitors", || {
        lab.status()["monitors"] == serde_json::json!([[0, 0, 1920, 2160], [1920, 0, 1920, 2160]])
    });

    let (full, h, v) = (
        lab.a._NET_WM_STATE_FULLSCREEN, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT,
    );
    let win = lab.normal(2400, 300, 800, 600);
    lab.change_state(win, 1, h, v);
    assert_eq!(lab.outer(win), (1920, 0, 1920, 2080), "only its own monitor, above the dock");
    lab.change_state(win, 1, full, 0);
    assert_eq!(lab.outer(win), (1920, 0, 1920, 2160));
    // Working on the other monitor does not push the fullscreen window under the dock.
    let dock = lab.client_list()[0];
    let other = lab.normal(300, 300, 800, 600);
    assert_eq!(lab.active(), other);
    assert_eq!(lab.real_stack(&[win, dock]), [dock, win]);

    // The second monitor goes away: the fullscreen window moves over to what is left.
    for name in [right, left] {
        lab.conn.randr_delete_monitor(lab.root, name).unwrap().check().unwrap();
    }
    until("one monitor", || lab.status()["monitors"] == serde_json::json!([[0, 0, 3840, 2160]]));
    lab.settle();
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));
}

#[test]
fn unresizable_windows_refuse_maximize() {
    let lab = Lab::new("fixed");
    let win = lab.raw_window(400, 300, 500, 400);
    let mut h = WmSizeHints::new();
    h.position = Some((WmSizeHintsSpecification::UserSpecified, 400, 300));
    h.min_size = Some((500, 400));
    h.max_size = Some((500, 400));
    h.set_normal_hints(&lab.conn, win).unwrap();
    lab.map_managed(win);
    lab.change_state(win, 1, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    assert_eq!(lab.outer(win), (400, 300, 504, 464));
    assert!(!lab.states(win).contains(&lab.a._NET_WM_STATE_MAXIMIZED_VERT));
}

#[test]
fn geometry_requests_are_honoured_and_answered() {
    let lab = Lab::new("geometry");
    let win = lab.normal(400, 300, 800, 600);
    lab.events();
    lab.conn.configure_window(win, &ConfigureWindowAux::new().x(1000).y(700).width(640).height(480)).unwrap();
    lab.settle();
    assert_eq!(lab.outer(win), (1000, 700, 644, 544));
    let synthetic = |evs: Vec<Event>| {
        evs.into_iter().rev().find_map(|e| match e {
            Event::ConfigureNotify(c) if c.response_type & 0x80 != 0 => Some((c.x, c.y, c.width, c.height)),
            _ => None,
        })
    };
    assert_eq!(synthetic(lab.events()), Some((1002, 762, 640, 480)));
    // Same request again: nothing changes, still answered.
    lab.conn.configure_window(win, &ConfigureWindowAux::new().x(1000).y(700)).unwrap();
    lab.settle();
    assert_eq!(synthetic(lab.events()), Some((1002, 762, 640, 480)));

    // _NET_MOVERESIZE_WINDOW: static gravity (10) places the client area itself.
    lab.message(win, lab.a._NET_MOVERESIZE_WINDOW, [10 | 0xf00, 500, 500, 700, 500]);
    assert_eq!(lab.inner(win), (500, 500, 700, 500));
    // Only the width.
    lab.message(win, lab.a._NET_MOVERESIZE_WINDOW, [0x400, 0, 0, 900, 0]);
    assert_eq!(lab.inner(win), (500, 500, 900, 500));

    // Windows that are not managed yet are configured as asked.
    let raw = lab.raw_window(0, 0, 10, 10);
    lab.conn.configure_window(raw, &ConfigureWindowAux::new().x(33).y(44).width(55).height(66)).unwrap();
    lab.settle();
    assert_eq!(lab.inner(raw), (33, 44, 55, 66));
}

#[test]
fn unplaced_windows_are_centred_cascaded_and_fitted() {
    let lab = Lab::new("placement");
    lab.dock();
    let first = lab.raw_window(0, 0, 1000, 700);
    lab.map_managed(first);
    let (x, y, w, h) = lab.outer(first);
    assert_eq!((x, y), ((3840 - w) / 2, (2080 - h) / 2));
    let second = lab.raw_window(0, 0, 1000, 700);
    lab.map_managed(second);
    assert_eq!(lab.outer(second), (x + 62, y + 62, w, h));
    let huge = lab.raw_window(0, 0, 5000, 4000);
    lab.map_managed(huge);
    assert_eq!(lab.outer(huge), (0, 0, 3840, 2080));
    let dialog = lab.raw_window(0, 0, 400, 200);
    lab.conn
        .change_property32(PropMode::REPLACE, dialog, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[first])
        .unwrap();
    lab.map_managed(dialog);
    let d = lab.outer(dialog);
    assert_eq!((d.0 + d.2 / 2, d.1 + d.3 / 2), (x + w / 2, y + h / 2), "dialog centred on its parent");
}

#[test]
fn same_program_windows_cascade_instead_of_stacking_on_one_spot() {
    let mut lab = Lab::bare("same-spot");
    lab.configure(serde_json::json!({ "window_memory": true }));
    // The program was last closed at (400, 300): frame origin plus client size.
    let saved = serde_json::json!({ "windows": { "cascade-probe": { "x": 400, "y": 300, "w": 900, "h": 600, "used": 1 } } });
    fs::write(lab.dir.join("config/nfua/wm/window-memory.json"), saved.to_string()).unwrap();
    lab.start_wm(&[]);
    lab.dock();
    let area = lab.workarea();
    let (ax, ay, aw, ah) = (area[0] as i32, area[1] as i32, area[2] as i32, area[3] as i32);
    let classed = |class: &str, x: i16, y: i16| {
        let win = lab.raw_window(x, y, 900, 600);
        let wm_class = format!("{class}\0{class}\0");
        lab.conn
            .change_property8(PropMode::REPLACE, win, AtomEnum::WM_CLASS, AtomEnum::STRING, wm_class.as_bytes())
            .unwrap();
        lab.title(win, "Untitled");
        win
    };
    let check = |what: &str, wins: &[Window], first: (i32, i32)| {
        let spots: Vec<(i32, i32)> = wins.iter().map(|&w| lab.outer(w)).map(|(x, y, ..)| (x, y)).collect();
        assert_eq!(spots[0], first, "{what}: the first window opens exactly where asked");
        for (i, &w) in wins.iter().enumerate() {
            let (x, y, w, h) = lab.outer(w);
            assert!(x >= ax && y >= ay && x + w <= ax + aw && y + h <= ay + ah, "{what} #{i} inside the workarea");
        }
        for (i, a) in spots.iter().enumerate() {
            for b in &spots[i + 1..] {
                assert!((a.0 - b.0).abs() > 32 || (a.1 - b.1).abs() > 32, "{what}: {a:?} and {b:?} overlap: {spots:?}");
            }
        }
        for pair in spots.windows(2) {
            assert!(pair[1].0 > pair[0].0 && pair[1].1 > pair[0].1, "{what}: steps down-right: {spots:?}");
        }
    };

    // Window memory: all five instances recall the same spot.
    let remembered: Vec<Window> = (0..5).map(|_| classed("cascade-probe", 0, 0)).collect();
    for &w in &remembered {
        lab.map_managed(w);
    }
    check("remembered", &remembered, (400, 300));

    // A program that places itself (USPosition) at its own saved spot, five at once.
    let placed: Vec<Window> = (0..5)
        .map(|_| {
            let w = classed("self-placer", 1600, 900);
            lab.user_position(w, 1600, 900);
            w
        })
        .collect();
    for &w in &placed {
        lab.map(w);
    }
    until("all five to be managed", || placed.iter().all(|w| lab.client_list().contains(w)));
    lab.settle();
    check("self-placed", &placed, (1600, 900));

    // A closed window frees its spot for the next one.
    lab.conn.destroy_window(placed[0]).unwrap();
    until("the first to go", || !lab.client_list().contains(&placed[0]));
    let again = classed("self-placer", 1600, 900);
    lab.user_position(again, 1600, 900);
    lab.map_managed(again);
    assert_eq!((lab.outer(again).0, lab.outer(again).1), (1600, 900), "the freed spot is reused");
}

// -------------------------------------------------------------------------------------------------
// Closing and lifecycle
// -------------------------------------------------------------------------------------------------

#[test]
fn close_uses_wm_delete_window_or_disconnects() {
    let lab = Lab::new("close");
    let polite = lab.raw_window(400, 300, 400, 300);
    lab.conn
        .change_property32(PropMode::REPLACE, polite, lab.a.WM_PROTOCOLS, AtomEnum::ATOM, &[lab.a.WM_DELETE_WINDOW])
        .unwrap();
    lab.map_managed(polite);
    lab.events();
    lab.message(polite, lab.a._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]);
    let asked = lab.events().into_iter().any(|e| {
        matches!(e, Event::ClientMessage(m) if m.window == polite && m.type_ == lab.a.WM_PROTOCOLS
            && m.data.as_data32()[0] == lab.a.WM_DELETE_WINDOW && m.data.as_data32()[1] != 0)
    });
    assert!(asked, "WM_DELETE_WINDOW with a real timestamp");
    assert!(lab.viewable(polite), "the client decides");
    lab.conn.destroy_window(polite).unwrap();
    until("the window to leave the list", || lab.client_list().is_empty());

    // A client without the protocol, on its own connection so only that one is cut.
    let (other, _) = x11rb::connect(Some(&lab.display)).unwrap();
    let rude = other.generate_id().unwrap();
    other
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT, rude, lab.root, 0, 0, 200, 200, 0,
            WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT, &CreateWindowAux::new(),
        )
        .unwrap();
    other.map_window(rude).unwrap();
    other.flush().unwrap();
    until("the second client", || lab.client_list() == [rude]);
    lab.message(rude, lab.a._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]);
    until("the rude client to be gone", || lab.client_list().is_empty());
    assert!(other.sync().is_err(), "connection was killed");
}

#[test]
fn withdraw_remap_and_sudden_death_leave_no_trace() {
    let lab = Lab::new("lifecycle");
    let frames = || lab.conn.query_tree(lab.root).unwrap().reply().unwrap().children.len();
    let base = frames();
    let win = lab.normal(400, 300, 800, 600);
    for _ in 0..3 {
        lab.conn.unmap_window(win).unwrap();
        until("withdrawal", || lab.client_list().is_empty());
        lab.settle();
        assert_eq!(lab.parent(win), lab.root);
        assert_eq!(lab.prop32(win, lab.a.WM_STATE)[0], 0);
        assert!(lab.states(win).is_empty());
        assert_eq!(lab.inner(win), (400, 300, 800, 600));
        lab.map_managed(win);
        assert_eq!(lab.outer(win), (400, 300, 804, 664), "no drift");
    }
    lab.conn.destroy_window(win).unwrap();
    until("cleanup", || lab.client_list().is_empty());

    // Windows destroyed right after mapping, and whole clients vanishing.
    for _ in 0..30 {
        let w = lab.raw_window(0, 0, 100, 100);
        lab.conn.map_window(w).unwrap();
        lab.conn.destroy_window(w).unwrap();
    }
    {
        let (other, _) = x11rb::connect(Some(&lab.display)).unwrap();
        for _ in 0..10 {
            let w = other.generate_id().unwrap();
            other
                .create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT, w, lab.root, 0, 0, 200, 200, 0,
                    WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT, &CreateWindowAux::new(),
                )
                .unwrap();
            other.map_window(w).unwrap();
        }
        other.sync().unwrap();
    }
    lab.settle();
    until("all frames gone", || lab.client_list().is_empty() && frames() == base);
    assert_eq!(lab.status()["clients"], serde_json::json!([]));
}

// -------------------------------------------------------------------------------------------------
// Stacking
// -------------------------------------------------------------------------------------------------

#[test]
fn layers_keep_desktop_at_the_bottom_and_docks_above() {
    let lab = Lab::new("layers");
    let win = lab.normal(400, 300, 800, 600);
    let dock = lab.dock();
    // The desktop maps last and is raised by a client, it still ends up at the bottom.
    let desk = lab.typed(lab.a._NET_WM_WINDOW_TYPE_DESKTOP, 0, 0, 3840, 2160);
    lab.map_managed(desk);
    assert_eq!(lab.stacking(), [desk, win, dock]);
    lab.conn.configure_window(desk, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE)).unwrap();
    lab.settle();
    assert_eq!(lab.real_stack(&[desk, win, dock]), [desk, win, dock]);
    assert_eq!(lab.active(), win, "the desktop does not take the focus when it appears");
    assert_eq!(lab.outer(desk), (0, 0, 3840, 2160));

    let above = lab.normal(500, 400, 800, 600);
    lab.change_state(above, 1, lab.a._NET_WM_STATE_ABOVE, 0);
    lab.message(win, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[desk, win, above, dock]), [desk, win, above, dock]);
    lab.change_state(above, 1, lab.a._NET_WM_STATE_BELOW, 0);
    assert_eq!(lab.real_stack(&[desk, win, above, dock]), [desk, above, win, dock]);
    assert!(!lab.states(above).contains(&lab.a._NET_WM_STATE_ABOVE), "above and below exclude each other");

    // Minimizing everything leaves the focus on the desktop.
    lab.change_state(win, 1, lab.a._NET_WM_STATE_SKIP_TASKBAR, lab.a._NET_WM_STATE_SKIP_PAGER);
    assert!(lab.states(win).contains(&lab.a._NET_WM_STATE_SKIP_PAGER));
    for w in [win, above] {
        lab.message(w, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    }
    assert_eq!(lab.active(), desk);
}

/// The polkit password prompt over a fullscreen window: on top of it and of the taskbar, with the
/// keyboard, and nothing the fullscreen window does puts it back on top or takes the keyboard.
#[test]
fn password_prompt_covers_a_fullscreen_window_and_keeps_the_keyboard() {
    let lab = Lab::new("secure-prompt");
    let dock = lab.dock();
    let viewer = lab.normal(400, 300, 1190, 749);
    lab.change_state(viewer, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    assert_eq!(lab.input_focus(), viewer);
    assert_eq!(lab.real_stack(&[dock, viewer]), [dock, viewer]);

    let prompt = |class: &[u8]| {
        let w = lab.typed(lab.a._NET_WM_WINDOW_TYPE_DIALOG, 1620, 930, 600, 300);
        lab.conn.change_property8(PropMode::REPLACE, w, AtomEnum::WM_CLASS, AtomEnum::STRING, class).unwrap();
        lab.conn
            .change_property32(PropMode::REPLACE, w, lab.a._NET_WM_STATE, AtomEnum::ATOM, &[lab.a._NET_WM_STATE_ABOVE])
            .unwrap();
        lab.title(w, "Authentication Required");
        lab.map_managed(w);
        w
    };
    // Any other program's "above" dialog waits behind the fullscreen window, as before.
    let other = prompt(b"other-app\0Other-app\0");
    assert_eq!(lab.input_focus(), viewer);
    assert_eq!(lab.real_stack(&[dock, viewer, other]).last(), Some(&viewer));
    lab.conn.destroy_window(other).unwrap();
    lab.settle();

    let auth = prompt(b"nfua-polkit-agent\0nfua-polkit-agent\0");
    let all = [dock, viewer, auth];
    assert_eq!(lab.real_stack(&all).last(), Some(&auth), "the prompt is on top");
    assert_eq!(lab.input_focus(), auth, "and has the keyboard");
    assert_eq!(lab.active(), auth);

    // The fullscreen window grabs the keyboard by itself: it goes back to the prompt.
    lab.conn.set_input_focus(InputFocus::POINTER_ROOT, viewer, CURRENT_TIME).unwrap();
    lab.settle();
    assert_eq!(lab.input_focus(), auth);
    // It asks to be activated: only attention.
    lab.message(viewer, lab.a._NET_ACTIVE_WINDOW, [1, 0, 0, 0, 0]);
    assert_eq!(lab.input_focus(), auth);
    assert_eq!(lab.real_stack(&all).last(), Some(&auth));
    // The user switches to it on purpose: it gets the keyboard and the fullscreen layer back, the
    // prompt stays visible on top.
    lab.message(viewer, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.active(), viewer);
    assert_eq!(lab.real_stack(&all), [dock, viewer, auth]);
    lab.message(auth, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.input_focus(), auth);

    // Answered: the keyboard and the top of the stack go back to the fullscreen window.
    lab.conn.destroy_window(auth).unwrap();
    lab.settle();
    assert_eq!(lab.input_focus(), viewer);
    assert_eq!(lab.real_stack(&[dock, viewer]), [dock, viewer]);
    assert!(lab.states(viewer).contains(&lab.a._NET_WM_STATE_FULLSCREEN));
}

#[test]
fn fullscreen_gives_way_to_the_shell_and_to_activated_windows() {
    let lab = Lab::new("fullgame");
    let dock = lab.dock();
    let desk = lab.typed(lab.a._NET_WM_WINDOW_TYPE_DESKTOP, 0, 0, 3840, 2160);
    lab.map_managed(desk);
    let app = lab.normal(400, 300, 800, 600);
    let game = lab.normal(0, 0, 1280, 720);
    // Games under translation layers often ask for "above" on top of fullscreen.
    lab.change_state(game, 1, lab.a._NET_WM_STATE_FULLSCREEN, lab.a._NET_WM_STATE_ABOVE);
    let all = [desk, dock, app, game];
    let covered = [desk, app, dock, game];
    assert_eq!(lab.real_stack(&all), covered);

    // A shell menu opens: the taskbar is back, below the menu. It closes: the game covers it again.
    let popup = |marked: bool| {
        let aux = CreateWindowAux::new().override_redirect(1).background_pixel(0xff0000);
        let w = lab.conn.generate_id().unwrap();
        lab.conn
            .create_window(24, w, lab.root, 0, 1000, 900, 1080, 0, WindowClass::INPUT_OUTPUT, 0, &aux)
            .unwrap();
        if marked {
            lab.conn
                .change_property32(PropMode::REPLACE, w, lab.a._NFUA_SHELL_POPUP, AtomEnum::CARDINAL, &[1])
                .unwrap();
        }
        lab.conn.map_window(w).unwrap();
        lab.settle();
        w
    };
    let menu = popup(true);
    assert_eq!(lab.real_stack(&[desk, dock, app, game, menu]), [desk, app, game, dock, menu]);
    assert_eq!(lab.pixel(10, 1500), 0xff0000, "the menu is visible");
    assert_eq!(lab.active(), game, "the game stays the active window");
    lab.conn.unmap_window(menu).unwrap();
    lab.settle();
    assert_eq!(lab.real_stack(&all), covered);
    lab.conn.map_window(menu).unwrap();
    lab.settle();
    lab.conn.destroy_window(menu).unwrap();
    lab.settle();
    assert_eq!(lab.real_stack(&all), covered, "a menu that dies open leaves nothing behind");

    // Tooltips and overlays of the game itself change nothing.
    let own = popup(false);
    assert_eq!(lab.real_stack(&all), covered);
    lab.conn.destroy_window(own).unwrap();

    // The taskbar takes the keyboard and gives it back.
    lab.conn.set_input_focus(InputFocus::POINTER_ROOT, dock, CURRENT_TIME).unwrap();
    lab.settle();
    assert_eq!(lab.real_stack(&all), [desk, app, game, dock]);
    lab.conn.set_input_focus(InputFocus::POINTER_ROOT, game, CURRENT_TIME).unwrap();
    lab.settle();
    assert_eq!(lab.real_stack(&all), covered);

    // Activated from outside (hotkey, switcher): above the game, and the taskbar too.
    lab.message(app, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.active(), app);
    assert_eq!(lab.real_stack(&all), [desk, game, app, dock]);
    lab.message(game, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&all), covered);

    // The same for a window that never takes the keyboard.
    let silent = lab.raw_window(500, 300, 800, 600);
    WmHints { input: Some(false), ..WmHints::new() }.set(&lab.conn, silent).unwrap();
    lab.map_managed(silent);
    lab.message(silent, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[dock, game, silent]), [game, silent, dock]);
}

#[test]
fn dialogs_stay_above_their_parent() {
    let lab = Lab::new("dialogs");
    let parent = lab.normal(400, 300, 800, 600);
    let other = lab.normal(600, 400, 800, 600);
    let dialog = lab.raw_window(0, 0, 300, 200);
    lab.conn
        .change_property32(PropMode::REPLACE, dialog, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[parent])
        .unwrap();
    lab.map_managed(dialog);
    lab.message(other, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[parent, dialog, other]), [parent, dialog, other]);
    lab.message(parent, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[parent, dialog, other]), [other, parent, dialog]);
    // Over a fullscreen parent the dialog stays visible.
    let dock = lab.dock();
    lab.change_state(parent, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    assert_eq!(lab.real_stack(&[parent, dialog, other, dock]), [other, dock, parent, dialog]);
    // Minimizing the parent takes the dialog along and brings it back.
    lab.change_state(parent, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    lab.message(parent, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    assert!(!lab.viewable(parent) && !lab.viewable(dialog));
    lab.message(parent, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert!(lab.viewable(parent) && lab.viewable(dialog));
    // Closing the dialog returns the focus to its parent.
    lab.message(dialog, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    lab.conn.destroy_window(dialog).unwrap();
    until("focus on the parent", || lab.active() == parent);
}

/// Dialog transient for `parent` (`_NET_WM_WINDOW_TYPE_DIALOG`), mapped without a user time, or
/// with the given one (`Some(0)`: "do not focus me on map").
fn transient_dialog(lab: &Lab, parent: Window, user_time: Option<u32>) -> Window {
    let dialog = lab.typed(lab.a._NET_WM_WINDOW_TYPE_DIALOG, 0, 0, 600, 400);
    lab.conn
        .change_property32(PropMode::REPLACE, dialog, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[parent])
        .unwrap();
    if let Some(t) = user_time {
        lab.conn
            .change_property32(PropMode::REPLACE, dialog, lab.a._NET_WM_USER_TIME, AtomEnum::CARDINAL, &[t])
            .unwrap();
    }
    lab.title(dialog, "Open file");
    lab.map_managed(dialog);
    dialog
}

fn file_dialog(lab: &Lab, parent: Window) -> Window {
    transient_dialog(lab, parent, None)
}

#[test]
fn file_dialog_maps_above_its_maximized_parent_and_takes_the_focus() {
    let lab = Lab::new("file-dialog");
    let other = lab.normal(600, 400, 800, 600);
    let browser = lab.normal(400, 300, 1200, 800);
    lab.change_state(browser, 1, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    lab.message(browser, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.active(), browser);

    // A transient that says "do not focus me on map" (user time 0: ShowInactive,
    // focus_on_map = FALSE) stays above its parent without the keyboard.
    let quiet = transient_dialog(&lab, browser, Some(0));
    assert!(lab.viewable(quiet));
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert_eq!(lab.active(), browser, "an explicit zero user time vetoes the focus");
    lab.conn.destroy_window(quiet).unwrap();
    lab.conn.flush().unwrap();
    until("the quiet dialog is gone", || !lab.client_list().contains(&quiet));
    // The active window's dialog takes the focus even without a user time (file choosers).
    let dialog = file_dialog(&lab, browser);
    assert!(lab.viewable(dialog));
    assert_eq!(lab.real_stack(&[other, browser, dialog]), [other, browser, dialog]);
    until("focus on the dialog", || lab.active() == dialog);
    // Clicking the browser keeps its dialog on top.
    lab.click(200, 1000);
    assert_eq!(lab.real_stack(&[other, browser, dialog]), [other, browser, dialog]);
}

#[test]
fn dialog_with_a_gone_unmanaged_or_minimized_parent_still_shows() {
    let lab = Lab::new("orphan-dialog");
    let browser = lab.normal(400, 300, 1200, 800);
    lab.message(browser, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);

    // WM_TRANSIENT_FOR names a window that no longer exists.
    let gone = lab.raw_window(0, 0, 10, 10);
    lab.conn.destroy_window(gone).unwrap();
    let orphan = file_dialog(&lab, gone);
    assert!(lab.viewable(orphan));
    assert_eq!(lab.prop32(orphan, lab.a._NET_WM_DESKTOP), [0], "on the current desktop");
    assert_eq!(lab.real_stack(&[browser, orphan]), [browser, orphan]);
    lab.conn.destroy_window(orphan).unwrap();
    lab.settle();

    // ... or one that was never mapped (an unmanaged group leader).
    let leader = lab.raw_window(0, 0, 10, 10);
    let led = file_dialog(&lab, leader);
    assert!(lab.viewable(led));
    assert_eq!(lab.real_stack(&[browser, led]), [browser, led]);
    lab.conn.destroy_window(led).unwrap();
    lab.settle();

    // A minimized parent comes back with its new dialog right above it.
    lab.message(browser, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    assert!(!lab.viewable(browser));
    let dialog = file_dialog(&lab, browser);
    assert!(lab.viewable(dialog) && lab.viewable(browser));
    assert!(!lab.states(browser).contains(&lab.a._NET_WM_STATE_HIDDEN));
    assert_eq!(lab.real_stack(&[browser, dialog]), [browser, dialog]);
}

#[test]
fn alt_drag_moves_a_windowed_borderless_game() {
    const ALT_L: u32 = 0xffe9;
    let lab = Lab::new("alt-drag");
    let other = lab.normal(2600, 200, 800, 600);
    // Windowed borderless game: motif decorations = 0, USPosition, smaller than the monitor.
    let game = lab.raw_window(400, 300, 1600, 900);
    lab.user_position(game, 400, 300);
    let m = lab.a._MOTIF_WM_HINTS;
    lab.conn.change_property32(PropMode::REPLACE, game, m, m, &[2, 0, 0, 0, 0]).unwrap();
    lab.map_managed(game);
    assert_eq!(lab.extents(game), [0, 0, 0, 0]);
    assert_eq!(lab.outer(game), (400, 300, 1600, 900));
    assert!(!lab.states(game).contains(&lab.a._NET_WM_STATE_FULLSCREEN));
    lab.message(other, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);

    // A plain drag inside the game is the game's own business.
    lab.drag((1200, 700), (1300, 800));
    assert_eq!(lab.outer(game), (400, 300, 1600, 900));

    // Alt + left drag moves it, raises it and gives it the focus.
    lab.key(ALT_L, true);
    lab.drag((1200, 700), (1600, 900));
    lab.key(ALT_L, false);
    lab.settle();
    assert_eq!(lab.outer(game), (800, 500, 1600, 900));
    assert_eq!(lab.active(), game);
    // Never locked into the fullscreen layer: a normal window activated later covers it.
    lab.message(other, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[game, other]), [game, other]);

    // A fullscreen game keeps Alt + click for itself.
    lab.change_state(game, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    assert_eq!(lab.outer(game), (0, 0, 3840, 2160));
    lab.events();
    lab.key(ALT_L, true);
    lab.drag((1200, 700), (1600, 900));
    lab.key(ALT_L, false);
    lab.settle();
    assert_eq!(lab.outer(game), (0, 0, 3840, 2160));
    let got_press = lab.events().iter().any(|e| matches!(e, Event::ButtonPress(b) if b.event == game));
    assert!(got_press, "the replayed Alt + click reaches the game");
}

#[test]
fn alt_drag_can_be_switched_off() {
    const ALT_L: u32 = 0xffe9;
    let lab = Lab::with("alt-drag-off", serde_json::json!({"alt_drag": false}));
    let win = lab.normal(400, 300, 800, 600);
    let before = lab.outer(win);
    lab.key(ALT_L, true);
    lab.drag((800, 600), (1000, 700));
    lab.key(ALT_L, false);
    lab.settle();
    assert_eq!(lab.outer(win), before);
}

// -------------------------------------------------------------------------------------------------
// Minimize, desktops, focus models
// -------------------------------------------------------------------------------------------------

#[test]
fn minimize_restore_and_show_desktop() {
    let lab = Lab::new("minimize");
    let a = lab.normal(400, 300, 800, 600);
    let b = lab.normal(1600, 300, 800, 600);
    lab.message(b, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    assert!(!lab.viewable(b));
    assert_eq!(lab.prop32(b, lab.a.WM_STATE)[0], 3);
    assert!(lab.states(b).contains(&lab.a._NET_WM_STATE_HIDDEN));
    assert!(lab.client_list().contains(&b), "still managed");
    assert_eq!(lab.active(), a);

    // The client restores itself by mapping.
    lab.map(b);
    until("the restored window", || lab.viewable(b) && lab.active() == b);
    lab.settle();
    assert_eq!(lab.outer(b), (1600, 300, 804, 664));
    assert!(!lab.states(b).contains(&lab.a._NET_WM_STATE_HIDDEN));

    lab.message(lab.root, lab.a._NET_SHOWING_DESKTOP, [1, 0, 0, 0, 0]);
    assert!(!lab.viewable(a) && !lab.viewable(b));
    assert_eq!(lab.prop32(lab.root, lab.a._NET_SHOWING_DESKTOP), [1]);
    lab.message(lab.root, lab.a._NET_SHOWING_DESKTOP, [0, 0, 0, 0, 0]);
    assert!(lab.viewable(a) && lab.viewable(b));

    // Withdrawing while minimized takes the synthetic UnmapNotify (ICCCM 4.1.4).
    lab.message(b, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    let ev = UnmapNotifyEvent {
        response_type: UNMAP_NOTIFY_EVENT, sequence: 0, event: lab.root, window: b, from_configure: false,
    };
    lab.conn
        .send_event(false, lab.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, ev)
        .unwrap();
    until("withdrawal", || lab.client_list() == [a]);
}

#[test]
fn virtual_desktops() {
    let lab = Lab::new("desktops");
    let a = lab.normal(400, 300, 800, 600);
    let b = lab.normal(600, 400, 800, 600);
    lab.message(lab.root, lab.a._NET_CURRENT_DESKTOP, [1, 0, 0, 0, 0]);
    assert_eq!(lab.prop32(lab.root, lab.a._NET_CURRENT_DESKTOP), [1]);
    assert!(!lab.viewable(a) && !lab.viewable(b));
    assert_eq!(lab.active(), 0);
    assert_ne!(lab.input_focus(), x11rb::NONE, "hotkeys need a focus window");
    lab.message(a, lab.a._NET_WM_DESKTOP, [0xFFFF_FFFF, 2, 0, 0, 0]);
    assert!(lab.viewable(a));
    lab.message(b, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.prop32(lab.root, lab.a._NET_CURRENT_DESKTOP), [0], "activation follows the window");
    assert!(lab.viewable(b));
    lab.message(lab.root, lab.a._NET_CURRENT_DESKTOP, [99, 0, 0, 0, 0]);
    assert_eq!(lab.prop32(lab.root, lab.a._NET_CURRENT_DESKTOP), [0]);
    // Fewer desktops: windows move to the last one that is left.
    lab.message(b, lab.a._NET_WM_DESKTOP, [3, 2, 0, 0, 0]);
    assert!(lab.cli(&["--set", "workspaces", "2"]).status.success());
    lab.settle();
    assert_eq!(lab.prop32(lab.root, lab.a._NET_NUMBER_OF_DESKTOPS), [2]);
    assert_eq!(lab.prop32(b, lab.a._NET_WM_DESKTOP), [1]);
}

#[test]
fn icccm_focus_models() {
    let lab = Lab::new("focus");
    let a = lab.normal(400, 300, 800, 600);

    // Globally active: no SetInputFocus by the WM, only WM_TAKE_FOCUS with a real time.
    let global = lab.raw_window(1600, 300, 400, 300);
    let mut h = WmHints::new();
    h.input = Some(false);
    h.set(&lab.conn, global).unwrap();
    lab.conn
        .change_property32(PropMode::REPLACE, global, lab.a.WM_PROTOCOLS, AtomEnum::ATOM, &[lab.a.WM_TAKE_FOCUS])
        .unwrap();
    lab.events();
    lab.map_managed(global);
    let time = lab.events().into_iter().find_map(|e| match e {
        Event::ClientMessage(m) if m.data.as_data32()[0] == lab.a.WM_TAKE_FOCUS => Some(m.data.as_data32()[1]),
        _ => None,
    });
    assert!(time.is_some_and(|t| t != 0));
    assert_eq!(lab.input_focus(), a);

    // No input at all: never active.
    let none = lab.raw_window(1600, 800, 400, 300);
    h.set(&lab.conn, none).unwrap();
    lab.map_managed(none);
    assert_ne!(lab.active(), none);

    // _NET_WM_USER_TIME 0: shown without taking the focus and below the active window.
    lab.message(a, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    let quiet = lab.raw_window(500, 400, 400, 300);
    lab.conn
        .change_property32(PropMode::REPLACE, quiet, lab.a._NET_WM_USER_TIME, AtomEnum::CARDINAL, &[0])
        .unwrap();
    lab.map_managed(quiet);
    assert!(lab.viewable(quiet));
    assert_eq!((lab.active(), lab.input_focus()), (a, a));
    assert_eq!(lab.real_stack(&[a, quiet]), [quiet, a]);

    // A client focusing itself is followed; focus dropped into the void comes back.
    lab.conn.set_input_focus(InputFocus::POINTER_ROOT, quiet, CURRENT_TIME).unwrap();
    until("the followed focus", || lab.active() == quiet);
    lab.conn.set_input_focus(InputFocus::POINTER_ROOT, x11rb::NONE, CURRENT_TIME).unwrap();
    until("the recovered focus", || lab.input_focus() == quiet);
}

// -------------------------------------------------------------------------------------------------
// Real pointer input (XTEST)
// -------------------------------------------------------------------------------------------------

#[test]
fn click_focuses_raises_and_reaches_the_client() {
    let lab = Lab::new("click");
    let a = lab.normal(400, 300, 800, 600);
    let b = lab.normal(900, 400, 800, 600);
    assert_eq!(lab.active(), b);
    lab.events();
    lab.click(600, 600);
    assert_eq!((lab.active(), lab.input_focus()), (a, a));
    assert_eq!(lab.stacking(), [b, a]);
    let presses = |evs: Vec<Event>| evs.iter().filter(|e| matches!(e, Event::ButtonPress(p) if p.event == a)).count();
    assert_eq!(presses(lab.events()), 1, "the click is replayed to the client exactly once");
    lab.click(600, 600);
    assert_eq!(presses(lab.events()), 1, "a focused window gets its clicks directly");
    // The wheel scrolls a background window without focusing it.
    lab.pointer(1500, 800);
    lab.button(4, true);
    lab.button(4, false);
    lab.settle();
    assert_eq!(lab.active(), a);
    // Clicking a dock keeps the active window.
    lab.dock();
    lab.click(500, 2120);
    assert_eq!(lab.active(), a);
}

#[test]
fn title_bar_buttons_hover_and_double_click() {
    let lab = Lab::new("buttons");
    let win = lab.raw_window(400, 300, 800, 600);
    lab.user_position(win, 400, 300);
    lab.conn
        .change_property32(PropMode::REPLACE, win, lab.a.WM_PROTOCOLS, AtomEnum::ATOM, &[lab.a.WM_DELETE_WINDOW])
        .unwrap();
    lab.map_managed(win);
    // Button cells: 92 px each, right-aligned inside the border; frame spans x 400..1204.
    let (close, max, min) = (1202 - 46, 1202 - 92 - 46, 1202 - 2 * 92 - 46);
    let y = 332;

    lab.pointer(close, y);
    lab.settle();
    assert_eq!(lab.pixel(1200, 304), 0xc42b1c, "red close button on hover");
    lab.pointer(max, y);
    lab.settle();
    assert_eq!(lab.pixel(1200, 304), 0x000000);
    assert_eq!(lab.pixel(1108, 304), 0x1a1a1a);
    lab.pointer(max, 700);
    lab.settle();
    assert_eq!(lab.pixel(1108, 304), 0x000000, "hover ends when the pointer leaves");

    lab.click(max, y);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));
    lab.click(3840 - 92 - 46, 20);
    assert_eq!(lab.outer(win), (400, 300, 804, 664));

    // Press, slide off, release: nothing happens.
    lab.pointer(close, y);
    lab.button(1, true);
    lab.pointer(600, 700);
    lab.button(1, false);
    lab.settle();
    lab.events();
    lab.click(close, y);
    assert!(lab.events().iter().any(|e| matches!(e, Event::ClientMessage(m) if m.type_ == lab.a.WM_PROTOCOLS)));

    lab.click(700, y);
    lab.click(700, y);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160), "double click maximizes");
    sleep(Duration::from_millis(450));
    lab.click(700, 20);
    lab.click(700, 20);
    assert_eq!(lab.outer(win), (400, 300, 804, 664), "and restores");

    lab.click(min, y);
    assert!(!lab.viewable(win));
    assert_eq!(lab.prop32(win, lab.a.WM_STATE)[0], 3);
}

#[test]
fn dragging_moves_and_resizes() {
    let lab = Lab::new("drag");
    let win = lab.normal(400, 300, 800, 600);
    lab.drag((700, 332), (900, 532));
    assert_eq!(lab.outer(win), (600, 500, 804, 664));
    // Bottom-right corner, then the left edge (right edge must stay put).
    lab.drag((1403, 1163), (1503, 1263));
    assert_eq!(lab.outer(win), (600, 500, 904, 764));
    lab.drag((600, 900), (500, 900));
    assert_eq!(lab.outer(win), (500, 500, 1004, 764));
    // Top edge strip.
    lab.drag((900, 502), (900, 452));
    assert_eq!(lab.outer(win), (500, 450, 1004, 814));
    // Never smaller than the buttons.
    lab.drag((1503, 900), (510, 900));
    assert!(lab.outer(win).2 >= 3 * 92);

    // The title bar cannot leave the top of the workarea.
    // (At minimum width only the left end of the title bar is free of buttons.
    // Short of the screen edge itself, which would maximize.)
    lab.drag((530, 480), (530, 20));
    assert_eq!(lab.outer(win).1, 0);

    // Dragging a maximized window restores it under the pointer.
    let (_, _, w, h) = lab.outer(win);
    lab.change_state(win, 1, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    lab.drag((1920, 30), (1920, 330));
    let o = lab.outer(win);
    assert_eq!((o.2, o.3), (w, h));
    assert!(o.0 < 1920 && o.0 + o.2 > 1920, "pointer still on the title bar: {o:?}");
    assert_eq!(o.1, 300);
    assert!(!lab.states(win).contains(&lab.a._NET_WM_STATE_MAXIMIZED_VERT));
}

#[test]
fn frameless_windows_resize_from_the_outer_ring() {
    let lab = Lab::new("csdring");
    let a = &lab.a;
    // A client-side decorated window: `_MOTIF_WM_HINTS` decorations = 0, no WM border at all.
    let csd = lab.raw_window(500, 400, 640, 480);
    lab.user_position(csd, 500, 400);
    lab.conn.change_property32(PropMode::REPLACE, csd, a._MOTIF_WM_HINTS, a._MOTIF_WM_HINTS, &[2, 0, 0, 0, 0]).unwrap();
    lab.map_managed(csd);
    assert_eq!(lab.extents(csd), [0, 0, 0, 0]);
    assert_eq!(lab.outer(csd), (500, 400, 640, 480));
    // The ring is 12 px wide outside the window at 200 %: grab its right edge, then the bottom-right
    // corner, then the left edge.
    lab.drag((1146, 640), (1246, 640));
    assert_eq!(lab.outer(csd), (500, 400, 740, 480));
    lab.drag((1246, 886), (1306, 926));
    assert_eq!(lab.outer(csd), (500, 400, 800, 520));
    lab.drag((494, 600), (444, 600));
    assert_eq!(lab.outer(csd), (450, 400, 850, 520));
    assert_eq!(lab.inner(csd), (450, 400, 850, 520), "the client fills its frame");

    // Maximized: no ring, so a press just outside the old edge does nothing to the window.
    lab.change_state(csd, 1, a._NET_WM_STATE_MAXIMIZED_HORZ, a._NET_WM_STATE_MAXIMIZED_VERT);
    assert_eq!(lab.outer(csd), (0, 0, 3840, 2160));
    lab.change_state(csd, 0, a._NET_WM_STATE_MAXIMIZED_HORZ, a._NET_WM_STATE_MAXIMIZED_VERT);
    assert_eq!(lab.outer(csd), (450, 400, 850, 520), "restored");
    lab.drag((1306, 600), (1406, 600));
    assert_eq!(lab.outer(csd), (450, 400, 950, 520), "the ring is back after the restore");
}

#[test]
fn client_side_maximize_glides_with_window_physics() {
    let lab = Lab::with("csdglide", serde_json::json!({"window_physics": "springs"}));
    let a = &lab.a;
    // A taskbar: maximized stays short of the monitor, so it is no borderless-fullscreen game
    // (those are always placed at once and drawn directly).
    lab.dock();
    let w = lab.workarea();
    let full = (w[0] as i32, w[1] as i32, w[2] as i32, w[3] as i32);
    assert_ne!(full, (0, 0, 3840, 2160));
    let csd = lab.raw_window(500, 400, 640, 480);
    lab.user_position(csd, 500, 400);
    lab.conn.change_property32(PropMode::REPLACE, csd, a._MOTIF_WM_HINTS, a._MOTIF_WM_HINTS, &[2, 0, 0, 0, 0]).unwrap();
    lab.map_managed(csd);
    until("the open pop-in to finish", || lab.outer(csd) == (500, 400, 640, 480));
    sleep(Duration::from_millis(300));
    // The client's own Maximize button sends `_NET_WM_STATE`: the frame must pass through
    // in-between rectangles on its way, not jump.
    let seen = |lab: &Lab, to: (i32, i32, i32, i32)| {
        let mut seen = Vec::new();
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            let o = lab.outer(csd);
            if seen.last() != Some(&o) {
                seen.push(o);
            }
            if o == to {
                break;
            }
            sleep(Duration::from_millis(4));
        }
        seen
    };
    lab.change_state(csd, 1, a._NET_WM_STATE_MAXIMIZED_HORZ, a._NET_WM_STATE_MAXIMIZED_VERT);
    let path = seen(&lab, full);
    assert_eq!(path.last(), Some(&full), "maximized: {path:?}");
    assert!(path.iter().any(|&o| o != full && o != (500, 400, 640, 480)), "glided: {path:?}");
    assert!(lab.states(csd).contains(&a._NET_WM_STATE_MAXIMIZED_VERT));
    lab.change_state(csd, 0, a._NET_WM_STATE_MAXIMIZED_HORZ, a._NET_WM_STATE_MAXIMIZED_VERT);
    let back = (500, 400, 640, 480);
    let path = seen(&lab, back);
    assert_eq!(path.last(), Some(&back), "restored: {path:?}");
    assert!(path.iter().any(|&o| o != full && o != back), "glided back: {path:?}");

    // Fullscreen stays instant.
    lab.change_state(csd, 1, a._NET_WM_STATE_FULLSCREEN, 0);
    assert_eq!(lab.outer(csd), (0, 0, 3840, 2160));
}

#[test]
fn moved_windows_stick_gently_to_the_left_and_right_screen_edge() {
    let lab = Lab::new("magnet");
    lab.dock();
    // 804 x 664 outside, held 400 px from its left side; the reach is 24 px at 200 %.
    let win = lab.normal(400, 300, 800, 600);
    let outer_x = |to: i32| {
        lab.pointer(to + 400, 332);
        lab.settle();
        let o = lab.outer(win);
        assert_eq!((o.1, o.2, o.3), (300, 804, 664), "only x may change");
        o.0
    };
    let grab = |x: i32| {
        lab.pointer(x + 400, 332);
        lab.button(1, true);
        lab.settle();
    };
    grab(400);
    assert_eq!([25, 24, 0, -24].map(outer_x), [25, 0, 0, 0]);
    assert_eq!([-25, -36, -48, -200].map(outer_x), [-2, -24, -48, -200], "through it and off the screen");
    let end = 3840 - 804;
    assert_eq!([25, -24, 24].map(|d| outer_x(end - d) - end), [-25, 0, 0]);
    assert_eq!([0, 25, 48, 300].map(|d| outer_x(end + d) - end), [0, 2, 48, 300]);

    // Live setting, in the middle of the drag.
    assert!(lab.cli(&["--set", "edge_magnet_px", "0"]).status.success());
    assert_eq!([10, -10, end + 5].map(outer_x), [10, -10, end + 5]);
    assert!(lab.cli(&["--set", "edge_magnet_px", "20"]).status.success());
    assert_eq!([41, 40].map(outer_x), [41, 0]);
    assert!(!lab.cli(&["--set", "edge_magnet_px", "-1"]).status.success());
    // What is let go at the border stays there.
    lab.button(1, false);
    lab.settle();
    assert_eq!(lab.outer(win), (0, 300, 804, 664));
    assert!(lab.cli(&["--set", "edge_magnet_px", "12"]).status.success());

    // No glue above or below: a few px from the top and from the dock are kept.
    lab.drag((400, 332), (800, 42));
    assert_eq!(lab.outer(win), (400, 10, 804, 664));
    lab.drag((800, 42), (800, 1438));
    assert_eq!(lab.outer(win), (400, 1406, 804, 664));
    // Nor while resizing.
    lab.drag((400, 1700), (10, 1700));
    assert_eq!(lab.outer(win), (10, 1406, 1194, 664));
}

#[test]
fn net_wm_moveresize_drags_only_while_the_button_is_held() {
    let lab = Lab::new("moveresize");
    let win = lab.normal(400, 300, 800, 600);
    lab.pointer(800, 700);
    // No button down: the request must not glue the window to the pointer.
    lab.message(win, lab.a._NET_WM_MOVERESIZE, [800, 700, 8, 1, 1]);
    lab.pointer(1000, 900);
    lab.settle();
    assert_eq!(lab.outer(win), (400, 300, 804, 664));

    lab.pointer(800, 700);
    lab.button(1, true);
    lab.conn.ungrab_pointer(CURRENT_TIME).unwrap();
    lab.message(win, lab.a._NET_WM_MOVERESIZE, [800, 700, 8, 1, 1]);
    lab.pointer(1000, 900);
    lab.settle();
    assert_eq!(lab.outer(win), (600, 500, 804, 664));
    // Destroying the window mid-drag releases the pointer.
    lab.conn.destroy_window(win).unwrap();
    until("the window to go", || lab.client_list().is_empty());
    lab.settle();
    let g = lab.conn.grab_pointer(
        false, lab.root, EventMask::BUTTON_PRESS, GrabMode::ASYNC, GrabMode::ASYNC,
        x11rb::NONE, x11rb::NONE, CURRENT_TIME,
    );
    assert_eq!(g.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
    lab.button(1, false);
}

#[test]
fn sloppy_focus_follows_the_pointer_without_raising() {
    let lab = Lab::new("sloppy");
    assert!(lab.cli(&["--set", "focus_mode", "sloppy"]).status.success());
    let a = lab.normal(400, 300, 800, 600);
    let b = lab.normal(900, 400, 800, 600);
    lab.pointer(3000, 1800);
    lab.pointer(500, 800);
    lab.settle();
    assert_eq!(lab.active(), a);
    assert_eq!(lab.stacking(), [a, b], "not raised");
    lab.click(500, 800);
    assert_eq!(lab.stacking(), [b, a], "a click still raises");
}

// -------------------------------------------------------------------------------------------------
// Shapes, settings, command line
// -------------------------------------------------------------------------------------------------

#[test]
fn shaped_clients_keep_their_outline() {
    use x11rb::protocol::shape::{self, SK, SO};
    let lab = Lab::new("shape");
    lab.conn
        .change_window_attributes(lab.root, &ChangeWindowAttributesAux::new().background_pixel(0x112233))
        .unwrap();
    lab.conn.clear_area(false, lab.root, 0, 0, 0, 0).unwrap();
    let win = lab.raw_window(400, 300, 400, 300);
    lab.user_position(win, 400, 300);
    let m = lab.a._MOTIF_WM_HINTS;
    lab.conn.change_property32(PropMode::REPLACE, win, m, m, &[2, 0, 0, 0, 0]).unwrap();
    let body = Rectangle { x: 20, y: 20, width: 360, height: 260 };
    shape::rectangles(&lab.conn, SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, win, 0, 0, &[body]).unwrap();
    lab.map_managed(win);
    assert_eq!(lab.pixel(405, 305), 0x112233, "cut corner shows what is behind");
    assert_eq!(lab.pixel(600, 450), 0x008000);
    shape::mask(&lab.conn, SO::SET, SK::BOUNDING, win, 0, 0, x11rb::NONE).unwrap();
    lab.settle();
    until("the unshaped window", || lab.pixel(405, 305) == 0x008000);
}

#[test]
fn settings_and_theme_apply_live() {
    let lab = Lab::new("settings");
    let win = lab.normal(400, 300, 800, 600);
    let get = |k: &str| String::from_utf8(lab.cli(&["--get", k]).stdout).unwrap().trim().to_string();
    assert_eq!(get("titlebar_height"), "31");
    assert!(lab.cli(&["--set", "titlebar_height", "40"]).status.success());
    lab.settle();
    assert_eq!(get("titlebar_height"), "40");
    assert_eq!(lab.extents(win), [2, 2, 80, 2]);
    assert_eq!(lab.outer(win), (400, 300, 804, 682));
    assert!(!lab.cli(&["--set", "titlebar_height", "5"]).status.success());
    let saved = fs::read_to_string(lab.dir.join("config/nfua/wm/config.json")).unwrap();
    assert!(saved.contains("40"), "{saved}");

    let theme = lab.dir.join("config/nfua/shell/theme.json");
    fs::write(&theme, r#"{"apps":"light","shell":"dark"}"#).unwrap();
    until("the light title bar", || lab.pixel(900, 304) == 0xffffff);
    fs::write(&theme, r##"{"apps":"dark","ui_style":"modern","accent":"#38bdf8"}"##).unwrap();
    // Modern (Soft): deep title bar, strong neutral border, and continuous rounded corners
    // (top-left vertex (400, 300) is cut; straight top border at (500, 300) shows border colour).
    until("the deep modern title bar", || lab.pixel(900, 304) == 0x0d1420);
    assert_eq!(lab.pixel(400, 300), 0x000000, "modern rounded top-left corner vertex is cut");
    assert_eq!(lab.pixel(500, 300), 0x4a5772, "no accent on the border by default");
    lab.frames_config(serde_json::json!({"accent_border": true}));
    until("the neon border", || lab.pixel(500, 300) == 0x38bdf8);
    assert_ne!(lab.pixel(900, 304), 0x0d1420, "a faint accent tint on the active title bar");
    // Classic again: pixel for pixel crisp 90° square what it always was.
    fs::write(&theme, r#"{"apps":"dark","shell":"dark"}"#).unwrap();
    until("the classic title bar", || lab.pixel(900, 304) == 0x000000);
    assert_eq!(lab.pixel(400, 300), 0x4c4e51);
}

#[test]
fn command_line_contract() {
    let lab = Lab::bare("cli");
    let text = |args: &[&str]| {
        let o = lab.cli(args);
        (o.status.code(), String::from_utf8(o.stdout).unwrap())
    };
    assert_eq!(text(&["--version"]), (Some(0), "nfua-wm 0.1.0\n".to_string()));
    let keys = text(&["--keys"]).1;
    for k in ["focus_mode", "titlebar_height", "selective_composite_classes", "selective_composite_auto",
        "selective_composite_backend", "workspaces", "edge_snap", "edge_magnet_px", "window_memory", "alt_drag", "key_bindings", "raw_input_hooks"] {
        assert!(keys.contains(k));
    }
    assert_eq!(lab.status()["running"], false);
    assert_eq!(text(&["--get", "workspaces"]), (Some(0), "4\n".to_string()));
    assert_eq!(text(&["--bogus"]).0, Some(2));
    // The harness gate: never a display below :100.
    let out = lab.command(&["--replace"]).env("DISPLAY", ":98").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("private display"));
    let owner = lab.conn.get_selection_owner(lab.a.WM_S0).unwrap().reply().unwrap().owner;
    assert_eq!(owner, x11rb::NONE);
}

// -------------------------------------------------------------------------------------------------
// Frame look: rounded corners, buttons on the left, live reload
// -------------------------------------------------------------------------------------------------

impl Lab {
    /// The frames settings Welcome, Personalization and Settings write.
    fn frames_config(&self, v: Value) {
        fs::create_dir_all(self.dir.join("config/nfua/frames")).unwrap();
        let tmp = self.dir.join("config/nfua/frames/config.json.tmp");
        fs::write(&tmp, v.to_string()).unwrap();
        fs::rename(&tmp, self.dir.join("config/nfua/frames/config.json")).unwrap();
    }

    /// Bounding shape of a window as rectangles (one covering rectangle when it has none).
    fn bounding(&self, win: Window) -> Vec<(i32, i32, i32, i32)> {
        use x11rb::protocol::shape::{self, SK};
        let r = shape::get_rectangles(&self.conn, win, SK::BOUNDING).unwrap().reply().unwrap();
        r.rectangles.iter().map(|q| (q.x.into(), q.y.into(), q.width.into(), q.height.into())).collect()
    }

    fn rounded(&self, win: Window) -> Option<i64> {
        let st = self.status();
        let c = st["clients"].as_array().unwrap().iter().find(|c| c["window"] == win).cloned().unwrap();
        c["rounded"].as_i64()
    }
}

#[test]
fn frames_config_rounds_corners_moves_buttons_left_and_reloads_live() {
    let mut lab = Lab::bare("look");
    lab.frames_config(serde_json::json!({"button_side": "left", "corner_radius": 8}));
    lab.start_wm(&[]);
    let st = lab.status();
    assert_eq!(st["frame_look"]["corner_radius"], 8);
    assert_eq!(st["frame_look"]["corner_radius_px"], 16, "8 logical px at 200 %");
    assert_eq!(st["frame_look"]["button_side"], "left");

    let win = lab.normal(400, 300, 800, 600);
    lab.settle();
    let frame = lab.parent(win);
    let (_, _, fw, fh) = lab.outer(win);
    assert_eq!(lab.rounded(win), Some(16));
    let shape = lab.bounding(frame);
    assert!(shape.len() > 3, "scanline strips, not one rectangle: {shape:?}");
    let covers = |x: i32, y: i32| shape.iter().any(|&(sx, sy, sw, sh)| x >= sx && x < sx + sw && y >= sy && y < sy + sh);
    for (x, y) in [(0, 0), (fw - 1, 0), (0, fh - 1), (fw - 1, fh - 1)] {
        assert!(!covers(x, y), "corner {x},{y} is cut");
    }
    assert!(covers(fw / 2, 0) && covers(0, fh / 2) && covers(fw / 2, fh / 2));
    // Four border-coloured corner pieces sit above the client.
    let kids = lab.conn.query_tree(frame).unwrap().reply().unwrap().children;
    assert!(kids.len() >= 6, "title, client and four corner pieces: {kids:?}");
    assert_eq!(kids.iter().filter(|&&k| lab.viewable(k)).count(), kids.len());

    // On screen: behind the cut corner the root shows, on the curve the border colour (dark theme,
    // active), inside it the title bar.
    let (ox, oy, _, _) = lab.outer(win);
    let backdrop = lab.pixel(5, 5);
    assert_eq!(lab.pixel(ox, oy), backdrop, "nothing of the frame in the cut corner");
    assert_eq!(lab.pixel(ox + fw - 1, oy + fh - 1), backdrop);
    // Squircle corners (n = 4, r = 16, border 2): along the diagonal the border band lies between
    // ~2.6 and ~4.2 px in from the corner, so pixel 3 sits on it; pixel 6 is already the inside.
    assert_eq!(lab.pixel(ox + 3, oy + 3), 0x4c4e51, "the border follows the top curve");
    assert_eq!(lab.pixel(ox + 3, oy + fh - 4), 0x4c4e51, "and the bottom one");
    assert_eq!(lab.pixel(ox + fw - 4, oy + fh - 4), 0x4c4e51);
    assert_ne!(lab.pixel(ox + 6, oy + 6), 0x4c4e51, "the squircle keeps the inner corner for the title bar");
    assert_eq!(lab.pixel(ox + 400, oy + 1), 0x4c4e51, "straight top border");

    // Buttons on the left: a click on the second one minimizes.
    lab.click(ox + 2 + 92 + 30, oy + 30);
    until("minimize from the left buttons", || !lab.viewable(win));
    lab.change_state(win, 0, lab.a._NET_WM_STATE_HIDDEN, 0);
    lab.message(win, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    until("shown again", || lab.viewable(win));

    // Maximized: square again, restored: round again.
    let (h, v) = (lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    lab.change_state(win, 1, h, v);
    lab.settle();
    assert_eq!(lab.rounded(win), None);
    assert_eq!(lab.bounding(frame), [(0, 0, 3840, 2160)], "maximized frames are plain rectangles");
    lab.change_state(win, 0, h, v);
    lab.settle();
    assert_eq!(lab.rounded(win), Some(16));
    // Fullscreen: square.
    lab.change_state(win, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    lab.settle();
    assert_eq!(lab.rounded(win), None);
    lab.change_state(win, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    lab.settle();
    assert_eq!(lab.rounded(win), Some(16));

    // Any write to frames/config.json shows at once, without --reload.
    lab.frames_config(serde_json::json!({"button_side": "right", "corner_radius": 0}));
    until("the square, right-button look", || {
        let st = lab.status();
        st["frame_look"]["corner_radius"] == 0 && st["frame_look"]["button_side"] == "right"
    });
    lab.settle();
    assert_eq!(lab.rounded(win), None);
    let (_, _, fw, fh) = lab.outer(win);
    assert_eq!(lab.bounding(frame), [(0, 0, fw, fh)], "the shape is reset to the plain rectangle");

    // `--reload` reaches the running WM through the root window.
    lab.frames_config(serde_json::json!({"corner_radius": 12}));
    let out = lab.cli(&["--reload"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    until("the reloaded radius", || lab.status()["frame_look"]["corner_radius"] == 12);
    lab.settle();
    assert_eq!(lab.rounded(win), Some(24));
    assert!(!lab.cli(&["--reload", "x"]).status.success());
}

#[test]
fn vertical_stretch_on_top_and_bottom_edge_resize() {
    let lab = Lab::new("vstretch");
    let a = &lab.a;
    lab.dock();
    let wa = lab.workarea();
    let (wy, wh) = (wa[1] as i32, wa[3] as i32);
    assert!(wh < 2160, "dock reserves bottom strut: {wa:?}");

    // 1. Frameless CSD window (e.g., web browser): drag top outer grip ring to the top screen border.
    let csd = lab.raw_window(500, 400, 1000, 600);
    lab.user_position(csd, 500, 400);
    lab.conn.change_property32(PropMode::REPLACE, csd, a._MOTIF_WM_HINTS, a._MOTIF_WM_HINTS, &[2, 0, 0, 0, 0]).unwrap();
    lab.map_managed(csd);
    assert_eq!(lab.outer(csd), (500, 400, 1000, 600));

    // Top outer ring sits at y = 394 (6 px above the window), x = 1000 (center of top edge).
    lab.drag((1000, 394), (1000, 0));
    assert_eq!(lab.outer(csd), (500, wy, 1000, wh), "top edge resize to top border stretches full vertical workarea");
    let st = lab.states(csd);
    assert!(st.contains(&a._NET_WM_STATE_MAXIMIZED_VERT), "MAXIMIZED_VERT set");
    assert!(!st.contains(&a._NET_WM_STATE_MAXIMIZED_HORZ), "MAXIMIZED_HORZ not set");

    // Moving the stretched window away restores its original pre-stretch height.
    lab.pointer(1000, 30);
    lab.button(1, true);
    lab.conn.ungrab_pointer(CURRENT_TIME).unwrap();
    lab.message(csd, a._NET_WM_MOVERESIZE, [1000, 30, 8, 1, 1]);
    lab.pointer(1100, 300);
    lab.settle();
    lab.button(1, false);
    lab.settle();
    assert_eq!(lab.outer(csd).2, 1000, "width preserved on move restore");
    assert_eq!(lab.outer(csd).3, 600, "original height restored when dragged away");
    assert!(!lab.states(csd).contains(&a._NET_WM_STATE_MAXIMIZED_VERT));

    // 2. Client-initiated `_NET_WM_MOVERESIZE` SIZE_TOP (dir = 1, how CSD apps resize).
    let (cx, cy, cw, ch) = lab.outer(csd);
    lab.pointer(cx + cw / 2, cy);
    lab.button(1, true);
    lab.conn.ungrab_pointer(CURRENT_TIME).unwrap();
    lab.message(csd, a._NET_WM_MOVERESIZE, [(cx + cw / 2) as u32, cy as u32, 1, 1, 1]);
    for i in 1..=6 {
        lab.pointer(cx + cw / 2, cy - cy * i / 6);
    }
    lab.settle();
    lab.button(1, false);
    lab.settle();
    assert_eq!(lab.outer(csd), (cx, wy, cw, wh), "CSD _NET_WM_MOVERESIZE top edge stretches vertically");

    // Clear max_v back to floating before testing bottom stretch & corner rejection.
    lab.change_state(csd, 0, a._NET_WM_STATE_MAXIMIZED_VERT, 0);
    assert_eq!(lab.outer(csd), (cx, cy, cw, ch));

    // 3. Bottom edge resize down to the taskbar stretches full vertical workarea too.
    lab.drag((cx + cw / 2, cy + ch + 6), (cx + cw / 2, wy + wh));
    assert_eq!(lab.outer(csd), (cx, wy, cw, wh), "bottom edge resize to workarea bottom stretches vertically");

    // 4. Corner resize (top-left) to top border must NOT trigger vertical stretch.
    lab.change_state(csd, 0, a._NET_WM_STATE_MAXIMIZED_VERT, 0);
    let (cx, cy, _cw, _ch) = lab.outer(csd);
    lab.drag((cx - 4, cy - 4), (cx - 100, 0));
    let after = lab.outer(csd);
    assert_ne!(after.3, wh, "corner resize must not auto-stretch to full height: {after:?}");
    assert!(!lab.states(csd).contains(&a._NET_WM_STATE_MAXIMIZED_VERT));

    // 5. Decorated window dragged from top border to top screen edge also stretches vertically.
    let dec = lab.normal(1800, 400, 800, 500);
    let (dx, dy, dw, _dh) = lab.outer(dec);
    lab.drag((dx + dw / 2, dy), (dx + dw / 2, 0));
    assert_eq!(lab.outer(dec), (dx, wy, dw, wh), "decorated top-edge resize stretches vertically");
}

impl Lab {
    fn title_point(&self, win: Window) -> (i32, i32) {
        let (x, y, w, _) = self.outer(win);
        (x + w / 2, y + 14)
    }

    fn csd(&self, x: i16, y: i16, w: u16, h: u16) -> Window {
        let win = self.raw_window(x, y, w, h);
        self.user_position(win, x.into(), y.into());
        self.conn
            .change_property32(PropMode::REPLACE, win, self.a._MOTIF_WM_HINTS, self.a._MOTIF_WM_HINTS, &[2, 0, 0, 0, 0])
            .unwrap();
        self.map_managed(win);
        win
    }
}

#[test]
fn snap_assist_ipc_and_glued_seam_resize_work_end_to_end() {
    use std::io::Read;
    use std::os::unix::net::UnixListener;

    let lab = Lab::new("snap_glue");
    let sock_path = lab.dir.join("run").join(format!("nfua-alttab{}.sock", lab.display));
    let listener = UnixListener::bind(&sock_path).expect("bind mock alttab sock");
    listener.set_nonblocking(true).unwrap();

    let (wx, wy, ww, wh) = (0, 0, 3840, 2160);
    let w1 = lab.normal(200, 200, 900, 600);
    let w2 = lab.normal(1400, 300, 820, 540);
    let orig_w1 = lab.outer(w1);
    let orig_w2 = lab.outer(w2);

    // 1. Drag w1 to the left screen edge -> snaps Left and notifies Snap Assist for Right half.
    let t = lab.title_point(w1);
    lab.drag(t, (0, 600));
    assert_eq!(lab.outer(w1), (wx, wy, ww / 2, wh), "w1 snapped to left half");

    let mut msg = String::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok((mut s, _)) = listener.accept() {
            s.set_nonblocking(false).unwrap();
            let _ = s.read_to_string(&mut msg);
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert_eq!(
        msg,
        format!("snap_rect {w1} {} {wy} {} {wh} 5000 0 10000 10000 1 1\n", ww / 2, ww / 2),
        "Snap Assist must receive exact free right-half tile"
    );

    // 2. Untrusted X11 ClientMessage _NFUA_WM_SNAP_RECT MUST be ignored;
    //    authenticated LineServer IPC SNAP_RECT places w2 into the right half!
    let pre_w2 = lab.outer(w2);
    lab.message(w2, lab.a._NFUA_WM_SNAP_RECT, [5000, 0, 10000, 10000, (1 << 8) | 1]);
    lab.settle();
    assert_eq!(lab.outer(w2), pre_w2, "untrusted X11 _NFUA_WM_SNAP_RECT must be ignored");

    let packed = (1u32 << 8) | 1;
    assert_eq!(
        lab.ask(&format!("SNAP_RECT {w2} 5000 0 10000 10000 {packed}")),
        nfua_common_rs::ipc::AskResult::Reply("OK".into())
    );
    lab.settle();
    assert_eq!(lab.outer(w2), (ww / 2, wy, ww / 2, wh), "w2 glued to right half");

    // 3. Glued seam resize: drag w1's right border +240px right -> BOTH w1 and w2 resize in lockstep!
    let seam_x = lab.outer(w1).0 + lab.outer(w1).2 - 2;
    lab.drag((seam_x, 900), (seam_x + 240, 900));
    let o1 = lab.outer(w1);
    let o2 = lab.outer(w2);
    assert_eq!(o1.0 + o1.2, o2.0, "zero gap along glued seam after drag");
    assert!((o1.2 - (ww / 2 + 240)).abs() <= 4, "w1 grew along seam: {o1:?}");
    assert!((o2.2 - (ww / 2 - 240)).abs() <= 4, "w2 shrank in lockstep: {o2:?}");

    // 4. Dragging w1 away restores its original pre-snap width (preserved across seam resize!).
    let t1 = lab.title_point(w1);
    lab.drag(t1, (1600, 900));
    assert_eq!(lab.outer(w1).2, orig_w1.2, "w1 restores original width");
    let t2 = lab.title_point(w2);
    lab.drag(t2, (1600, 1000));
    assert_eq!(lab.outer(w2).2, orig_w2.2, "w2 restores original width");
}

#[test]
fn top_snap_bar_drops_into_67_33_layout_and_notifies_snap_assist() {
    use nfua_wm_rs::geom::Rect;
    use nfua_wm_rs::organize::{top_bar_geometry, LayoutId};
    use std::io::Read;
    use std::os::unix::net::UnixListener;

    let lab = Lab::with("top_bar", serde_json::json!({"snap_bar": true}));
    let sock_path = lab.dir.join("run").join(format!("nfua-alttab{}.sock", lab.display));
    let listener = UnixListener::bind(&sock_path).expect("bind mock alttab sock");
    listener.set_nonblocking(true).unwrap();

    let w1 = lab.normal(300, 400, 900, 600);
    let _w2 = lab.normal(1400, 400, 800, 500);

    // Target the 67/33 layout card's slot 0 inside the Top Snap Bar at the Xvfb's detected scale.
    let scale = nfua_common_rs::shm_surface::detect_scale_strict(Some(&lab.conn), 0).max(1.0);
    let mon = Rect::new(0, 0, 3840, 2160);
    let bar = top_bar_geometry(mon, scale);
    let slot0 = bar
        .slots
        .iter()
        .find(|s| s.layout == LayoutId::Focus67 && s.slot == 0)
        .expect("Focus67 slot 0");
    let drop_x = bar.bounds.x + slot0.rect.x + slot0.rect.w / 2;
    let drop_y = bar.bounds.y + slot0.rect.y + slot0.rect.h / 2;

    // Drag w1 to top-center trigger strip first, then down onto Focus67 slot 0 and release.
    let start = lab.title_point(w1);
    lab.pointer(start.0, start.1);
    lab.button(1, true);
    for i in 1..=6 {
        let px = start.0 + (1920 - start.0) * i / 6;
        let py = start.1 + (4 - start.1) * i / 6;
        lab.pointer(px, py);
    }
    lab.settle();
    lab.pointer(drop_x, drop_y);
    lab.settle();
    lab.button(1, false);
    lab.settle();

    let o1 = lab.outer(w1);
    let want_w = (3840 * 6667) / 10000;
    assert_eq!(o1, (0, 0, want_w, 2160), "w1 snapped to 67% focus left slot");

    let mut msg = String::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok((mut s, _)) = listener.accept() {
            s.set_nonblocking(false).unwrap();
            let _ = s.read_to_string(&mut msg);
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(
        msg.contains("6667 0 10000 10000 2 1"),
        "Snap Assist must offer the 33% right complement of Focus67: got {msg:?}"
    );
}

#[test]
fn super_z_layout_flyout_snaps_frameless_csd_window_into_three_columns() {
    use std::io::Read;
    use std::os::unix::net::UnixListener;

    let lab = Lab::with("flyout_kbd", serde_json::json!({"key_bindings": true}));
    let sock_path = lab.dir.join("run").join(format!("nfua-alttab{}.sock", lab.display));
    let listener = UnixListener::bind(&sock_path).expect("bind mock alttab sock");
    listener.set_nonblocking(true).unwrap();

    // Frameless CSD window (like a modern browser or editor) + second window for Snap Assist.
    let csd = lab.csd(500, 300, 1000, 600);
    let _other = lab.normal(1700, 300, 800, 500);
    lab.message(csd, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    lab.settle();

    let frame = lab.parent(csd);
    assert!(!lab.bounding_shaped(frame), "Classic starts sharp");
    let theme = lab.dir.join("config/nfua/shell/theme.json");
    fs::create_dir_all(theme.parent().unwrap()).unwrap();
    fs::write(theme, r#"{"ui_style":"modern"}"#).unwrap();
    assert!(lab.cli(&["--reload"]).status.success());
    until("floating CSD gets the Modern clip", || lab.rounded(csd) == Some(20));
    assert_eq!(lab.prop32(csd, lab.a._NFUA_CSD_RADIUS), [20]);
    assert!(lab.bounding_shaped(frame));
    assert!(!lab.bounding_shaped(csd), "the WM clips the parent only");

    // Press Super+Z -> press '3' (ThreeCol card, slot 0) -> press Return!
    const XK_SUPER_L: u32 = 0xffeb;
    const XK_Z: u32 = 0x7a;
    const XK_3: u32 = 0x33;
    const XK_RETURN: u32 = 0xff0d;
    lab.key(XK_SUPER_L, true);
    lab.key(XK_Z, true);
    lab.key(XK_Z, false);
    lab.key(XK_SUPER_L, false);
    lab.settle();
    lab.key(XK_3, true);
    lab.key(XK_3, false);
    lab.settle();
    lab.key(XK_RETURN, true);
    lab.key(XK_RETURN, false);
    lab.settle();

    let want_w = (3840 * 3333) / 10000;
    assert_eq!(lab.outer(csd), (0, 0, want_w, 2160), "CSD window snapped to ThreeCol slot 0 via Super+Z");

    assert!(!lab.bounding_shaped(frame), "no residual mask when tiled");
    assert_eq!(lab.prop32(csd, lab.a._NFUA_CSD_RADIUS), [0]);

    let mut msg = String::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok((mut s, _)) = listener.accept() {
            s.set_nonblocking(false).unwrap();
            let _ = s.read_to_string(&mut msg);
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(
        msg.contains("3333 0 6667 10000 4 1"),
        "Snap Assist must offer column 2 of ThreeCol: got {msg:?}"
    );
}

#[test]
fn shift_drag_power_zones_drops_into_middle_column_and_spans_with_ctrl() {
    let lab = Lab::with("shift_zones", serde_json::json!({"zone_preset": "three_col", "snap_gap_px": 0}));
    let w1 = lab.normal(200, 300, 900, 600);
    const XK_SHIFT_L: u32 = 0xffe1;
    const XK_CONTROL_L: u32 = 0xffe3;

    // 1. Shift+Drag over middle column (x = 1920) -> snaps to 3333..6667.
    let start = lab.title_point(w1);
    lab.pointer(start.0, start.1);
    lab.button(1, true);
    lab.key(XK_SHIFT_L, true);
    lab.pointer(1920, 900);
    lab.settle();
    lab.button(1, false);
    lab.key(XK_SHIFT_L, false);
    lab.settle();

    let x0 = (3840 * 3333) / 10000;
    let x1 = (3840 * 6667) / 10000;
    assert_eq!(lab.outer(w1), (x0, 0, x1 - x0, 2160), "Shift+Drag snapped into middle column");

    // 2. Shift+Ctrl+Drag from column 1 across column 2 -> spans 0..6667 (two thirds)!
    let start2 = lab.title_point(w1);
    lab.pointer(start2.0, start2.1);
    lab.button(1, true);
    lab.key(XK_SHIFT_L, true);
    lab.pointer(400, 900);
    lab.settle();
    lab.key(XK_CONTROL_L, true);
    lab.pointer(1920, 900);
    lab.settle();
    lab.button(1, false);
    lab.key(XK_CONTROL_L, false);
    lab.key(XK_SHIFT_L, false);
    lab.settle();

    assert_eq!(lab.outer(w1), (0, 0, x1, 2160), "Shift+Ctrl+Drag spanned columns 1+2");
}

// -------------------------------------------------------------------------------------------------
// Alpha shapes of small 32-bit popups
// -------------------------------------------------------------------------------------------------

/// Every rectangle of a shape kind (one covering rectangle when the window has none of its own).
type ShapeRects = Vec<(i32, i32, i32, i32)>;

impl Lab {
    fn argb_visual(&self) -> Visualid {
        let screen = &self.conn.setup().roots[0];
        let depth = screen.allowed_depths.iter().find(|d| d.depth == 32).expect("a 32-bit depth");
        depth.visuals.iter().find(|v| v.class == VisualClass::TRUE_COLOR).expect("an ARGB visual").visual_id
    }

    /// Unmapped override-redirect window with an ARGB visual (a menu or toast of a toolkit).
    fn argb_popup(&self, x: i16, y: i16, w: u16, h: u16) -> Window {
        let visual = self.argb_visual();
        let cmap = self.conn.generate_id().unwrap();
        self.conn.create_colormap(ColormapAlloc::NONE, cmap, self.root, visual).unwrap();
        let win = self.conn.generate_id().unwrap();
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .border_pixel(0)
            .colormap(cmap)
            .event_mask(EventMask::STRUCTURE_NOTIFY);
        self.conn.create_window(32, win, self.root, x, y, w, h, 0, WindowClass::INPUT_OUTPUT, visual, &aux).unwrap();
        x11rb::protocol::shape::select_input(&self.conn, win, true).unwrap();
        win
    }

    /// Paint premultiplied ARGB with the given alpha per pixel (grey colour).
    fn paint_alpha(&self, win: Window, w: u16, h: u16, alpha: impl Fn(i32, i32) -> u8) {
        let mut data = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
        for y in 0..i32::from(h) {
            for x in 0..i32::from(w) {
                let a = alpha(x, y);
                data.extend_from_slice(&[a / 2, a / 2, a / 2, a]);
            }
        }
        let gc = self.conn.generate_id().unwrap();
        self.conn.create_gc(gc, win, &CreateGCAux::new()).unwrap();
        self.conn.put_image(ImageFormat::Z_PIXMAP, win, gc, w, h, 0, 0, 0, 32, &data).unwrap();
        self.conn.free_gc(gc).unwrap();
        self.conn.flush().unwrap();
    }

    fn shape_rects(&self, win: Window, kind: x11rb::protocol::shape::SK) -> ShapeRects {
        let r = x11rb::protocol::shape::get_rectangles(&self.conn, win, kind).unwrap().reply().unwrap();
        r.rectangles.iter().map(|r| (r.x.into(), r.y.into(), r.width.into(), r.height.into())).collect()
    }

    fn bounding_shaped(&self, win: Window) -> bool {
        x11rb::protocol::shape::query_extents(&self.conn, win).unwrap().reply().unwrap().bounding_shaped
    }

    /// `(watched, shaped, deferred)` windows of the alpha shaper.
    fn alpha(&self) -> (u64, u64, u64) {
        let s = self.status();
        let n = |k: &str| s["alpha_shapes"][k].as_u64().unwrap();
        (n("watched"), n("shaped"), n("deferred"))
    }

    /// Peak resident memory of the first window manager (KiB).
    fn wm_peak_kib(&self) -> u64 {
        let status = fs::read_to_string(format!("/proc/{}/status", self.wms[0].id())).unwrap();
        let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    }
}

/// Any ShapeNotify seen so far that made a kind of `win` empty.
fn empty_shapes(lab: &Lab, win: Window) -> Vec<String> {
    lab.events()
        .into_iter()
        .filter_map(|e| match e {
            Event::ShapeNotify(n) if n.affected_window == win && n.shaped && (n.extents_width == 0 || n.extents_height == 0) => {
                Some(format!("{:?}", n.shape_kind))
            }
            _ => None,
        })
        .collect()
}

/// 200 x 100 popup body: opaque inside a 20 / 10 px fully transparent margin, `a` its alpha.
fn popup_body(a: u8) -> impl Fn(i32, i32) -> u8 {
    move |x, y| if (20..180).contains(&x) && (10..90).contains(&y) { a } else { 0 }
}

#[test]
fn a_fading_in_argb_popup_is_shaped_from_its_alpha_and_never_emptied() {
    use x11rb::protocol::shape::SK;
    let lab = Lab::new("alpha-fade");
    let win = lab.argb_popup(300, 200, 200, 100);
    lab.map(win);
    until("the popup to be watched", || lab.alpha().0 == 1);
    // Fade-in frames below half alpha (and the unpainted window): no shape, never an empty one.
    for a in [0u8, 40, 90, 127] {
        lab.paint_alpha(win, 200, 100, popup_body(a));
        lab.settle();
        sleep(Duration::from_millis(20));
        lab.settle();
        assert!(!lab.bounding_shaped(win), "alpha {a}: no shape yet");
    }
    assert_eq!(lab.alpha(), (1, 0, 0));
    lab.paint_alpha(win, 200, 100, popup_body(255));
    let body = vec![(20, 10, 160, 80)];
    until("the shape of the opaque body", || lab.shape_rects(win, SK::BOUNDING) == body);
    assert_eq!(lab.shape_rects(win, SK::INPUT), body, "clicks go through the transparent margin");
    assert_eq!(lab.alpha(), (1, 1, 0));
    // A soft shadow under half alpha stays a hole; the window keeps its outline.
    lab.paint_alpha(win, 200, 100, |x, y| if popup_body(255)(x, y) == 255 { 255 } else { 60 });
    lab.settle();
    sleep(Duration::from_millis(20));
    lab.settle();
    assert_eq!(lab.shape_rects(win, SK::BOUNDING), body);
    // Fading out to nothing takes the shape off instead of emptying it.
    lab.paint_alpha(win, 200, 100, popup_body(20));
    lab.settle();
    sleep(Duration::from_millis(20));
    lab.settle();
    assert!(!lab.bounding_shaped(win), "unshaped, not empty");
    assert_eq!(empty_shapes(&lab, win), Vec::<String>::new(), "an empty shape was never set");
    assert!(lab.status()["running"] == true);
}

#[test]
fn an_argb_popup_with_its_own_input_shape_keeps_it() {
    use x11rb::protocol::shape::{self, SK, SO};
    let lab = Lab::new("alpha-input");
    let win = lab.argb_popup(300, 200, 200, 100);
    let own = Rectangle { x: 50, y: 20, width: 40, height: 30 };
    shape::rectangles(&lab.conn, SO::SET, SK::INPUT, ClipOrdering::UNSORTED, win, 0, 0, &[own]).unwrap();
    lab.map(win);
    until("the popup to be watched", || lab.alpha().0 == 1);
    lab.paint_alpha(win, 200, 100, popup_body(255));
    until("the bounding shape", || lab.shape_rects(win, SK::BOUNDING) == [(20, 10, 160, 80)]);
    assert_eq!(lab.shape_rects(win, SK::INPUT), [(50, 20, 40, 30)], "the client's own input shape");
    // Unmapped: the WM takes off only what it set.
    lab.conn.unmap_window(win).unwrap();
    lab.conn.flush().unwrap();
    until("the watch to end", || lab.alpha().0 == 0);
    assert!(!lab.bounding_shaped(win));
    assert_eq!(lab.shape_rects(win, SK::INPUT), [(50, 20, 40, 30)]);
}

#[test]
fn an_argb_popup_grown_past_the_limits_is_let_go_without_a_big_allocation() {
    use x11rb::protocol::shape::SK;
    let lab = Lab::new("alpha-grow");
    let win = lab.argb_popup(300, 200, 200, 100);
    lab.map(win);
    until("the popup to be watched", || lab.alpha().0 == 1);
    lab.paint_alpha(win, 200, 100, popup_body(255));
    until("the shape", || lab.shape_rects(win, SK::BOUNDING) == [(20, 10, 160, 80)]);
    let peak = lab.wm_peak_kib();
    // A synthetic ConfigureNotify with the largest size changes nothing.
    let fake = ConfigureNotifyEvent {
        response_type: CONFIGURE_NOTIFY_EVENT,
        sequence: 0,
        event: lab.root,
        window: win,
        above_sibling: x11rb::NONE,
        x: 300,
        y: 200,
        width: 65535,
        height: 65535,
        border_width: 0,
        override_redirect: true,
    };
    lab.conn.send_event(false, lab.root, EventMask::SUBSTRUCTURE_NOTIFY, fake).unwrap();
    lab.settle();
    assert_eq!(lab.alpha(), (1, 1, 0), "only real size changes count");
    // Really grown as far as the server lets a 32-bit window grow: its pixmap sides end at 32767,
    // a 65535 side is refused outright (BadAlloc, the window keeps its size).
    lab.conn.configure_window(win, &ConfigureWindowAux::new().width(65535).height(65535)).unwrap();
    lab.settle();
    assert_eq!(lab.alpha(), (1, 1, 0), "nothing happened");
    // The widest it can be (a strip, so the server's pixmap stays at 8 MiB).
    lab.conn.configure_window(win, &ConfigureWindowAux::new().width(32767).height(64)).unwrap();
    lab.settle();
    let g = lab.conn.get_geometry(win).unwrap().reply().unwrap();
    assert_eq!((g.width, g.height), (32767, 64));
    until("the watch to end", || lab.alpha() == (0, 0, 0));
    assert!(!lab.bounding_shaped(win), "the WM's shape is taken off");
    let grown = lab.wm_peak_kib().saturating_sub(peak);
    assert!(grown < 16 * 1024, "the WM allocated {grown} KiB for it");
    assert!(lab.status()["running"] == true);
}

#[test]
fn a_reused_argb_popup_is_unshaped_on_unmap_and_shaped_anew_on_map() {
    use x11rb::protocol::shape::SK;
    let lab = Lab::new("alpha-reuse");
    let win = lab.argb_popup(300, 200, 200, 100);
    lab.map(win);
    until("the popup to be watched", || lab.alpha().0 == 1);
    lab.paint_alpha(win, 200, 100, popup_body(255));
    until("the first shape", || lab.shape_rects(win, SK::BOUNDING) == [(20, 10, 160, 80)]);
    lab.conn.unmap_window(win).unwrap();
    lab.conn.flush().unwrap();
    until("the watch to end", || lab.alpha() == (0, 0, 0));
    assert!(!lab.bounding_shaped(win), "no stale mask on a hidden popup");
    assert_eq!(lab.shape_rects(win, SK::INPUT), [(0, 0, 200, 100)]);
    // The toolkit shows the same window again with other content.
    lab.map(win);
    until("the popup to be watched again", || lab.alpha().0 == 1);
    lab.paint_alpha(win, 200, 100, |x, y| if (5..195).contains(&x) && (40..100).contains(&y) { 255 } else { 0 });
    until("the new shape", || lab.shape_rects(win, SK::BOUNDING) == [(5, 40, 190, 60)]);
    // Unmapped and destroyed at once: nothing left behind, no error.
    lab.conn.destroy_window(win).unwrap();
    lab.conn.flush().unwrap();
    until("the watch to end", || lab.alpha() == (0, 0, 0));
    assert!(lab.status()["running"] == true);
}

#[test]
fn argb_popups_wait_for_the_end_of_a_fullscreen_game() {
    use x11rb::protocol::shape::SK;
    let lab = Lab::new("alpha-game");
    let game = lab.normal(400, 300, 800, 600);
    lab.change_state(game, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    until("the game to be fullscreen", || lab.status()["fullscreen_active"] == true);
    let win = lab.argb_popup(300, 200, 200, 100);
    lab.map(win);
    lab.settle();
    assert_eq!(lab.alpha(), (0, 0, 1), "not enrolled while the game runs");
    lab.change_state(game, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    until("the game to leave fullscreen", || lab.status()["fullscreen_active"] == false);
    until("the popup to be watched", || lab.alpha() == (1, 0, 0));
    lab.paint_alpha(win, 200, 100, popup_body(255));
    until("the shape", || lab.shape_rects(win, SK::BOUNDING) == [(20, 10, 160, 80)]);
}

#[test]
fn an_argb_popup_embedded_elsewhere_is_let_go() {
    use x11rb::protocol::shape::SK;
    let lab = Lab::new("alpha-embed");
    let win = lab.argb_popup(300, 200, 200, 100);
    lab.map(win);
    until("the popup to be watched", || lab.alpha().0 == 1);
    lab.paint_alpha(win, 200, 100, popup_body(255));
    until("the shape", || lab.shape_rects(win, SK::BOUNDING) == [(20, 10, 160, 80)]);
    // Taken into another program's window: its destruction would never reach the WM.
    let holder = lab.conn.generate_id().unwrap();
    lab.conn
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT, holder, lab.root, 0, 0, 400, 300, 0, WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT, &CreateWindowAux::new().override_redirect(1),
        )
        .unwrap();
    lab.conn.reparent_window(win, holder, 10, 10).unwrap();
    lab.conn.flush().unwrap();
    until("the watch to end", || lab.alpha() == (0, 0, 0));
    assert!(!lab.bounding_shaped(win), "the WM's shape is taken off");
}

#[test]
fn a_managed_argb_popup_is_reshaped_after_a_resize() {
    use x11rb::protocol::shape::SK;
    let lab = Lab::new("alpha-managed");
    let visual = lab.argb_visual();
    let cmap = lab.conn.generate_id().unwrap();
    lab.conn.create_colormap(ColormapAlloc::NONE, cmap, lab.root, visual).unwrap();
    let win = lab.conn.generate_id().unwrap();
    let aux = CreateWindowAux::new().border_pixel(0).colormap(cmap).event_mask(EventMask::STRUCTURE_NOTIFY);
    lab.conn.create_window(32, win, lab.root, 300, 200, 200, 100, 0, WindowClass::INPUT_OUTPUT, visual, &aux).unwrap();
    let kind = lab.a._NET_WM_WINDOW_TYPE_POPUP_MENU;
    lab.conn.change_property32(PropMode::REPLACE, win, lab.a._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, &[kind]).unwrap();
    lab.map_managed(win);
    until("the popup to be watched", || lab.alpha().0 == 1);
    lab.paint_alpha(win, 200, 100, popup_body(255));
    until("the shape", || lab.shape_rects(win, SK::BOUNDING) == [(20, 10, 160, 80)]);
    // It grows (reported through its frame): the old mask comes off, the new content is read.
    lab.conn.configure_window(win, &ConfigureWindowAux::new().width(240).height(120)).unwrap();
    lab.conn.flush().unwrap();
    until("the new size", || lab.inner(win).2 == 240);
    until("the old mask to come off", || !lab.bounding_shaped(win));
    lab.paint_alpha(win, 240, 120, |x, y| if (10..230).contains(&x) && (10..110).contains(&y) { 255 } else { 0 });
    until("the new shape", || lab.shape_rects(win, SK::BOUNDING) == [(10, 10, 220, 100)]);
}

#[test]
fn fewer_desktops_take_their_gtk_workareas_along() {
    let lab = Lab::new("gtk-workareas");
    let workareas = |d: u32| {
        let atom = lab.conn.intern_atom(false, format!("_GTK_WORKAREAS_D{d}").as_bytes()).unwrap().reply().unwrap().atom;
        lab.prop32(lab.root, atom)
    };
    for d in 0..4 {
        assert_eq!(workareas(d), [0, 0, 3840, 2160], "desktop {d}");
    }
    assert!(lab.cli(&["--set", "workspaces", "2"]).status.success());
    until("two desktops", || lab.prop32(lab.root, lab.a._NET_NUMBER_OF_DESKTOPS) == [2]);
    lab.settle();
    assert_eq!(workareas(1), [0, 0, 3840, 2160]);
    assert!(workareas(2).is_empty() && workareas(3).is_empty(), "no stale workarea of a gone desktop");
}

#[test]
fn fullscreen_pid_bridge_writes_atomic_hint_on_transition_and_suspends_redirection() {
    let lab = Lab::with(
        "fs-pid-bridge",
        serde_json::json!({
            "selective_composite_classes": ["GlassApp"],
            "selective_composite_auto": false,
            "selective_composite_backend": "copy"
        }),
    );

    // 1. Open a selectively redirected non-fullscreen window first.
    let glass = lab.conn.generate_id().unwrap();
    lab.conn
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT, glass, lab.root, 100, 100, 500, 400, 0,
            WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )
        .unwrap();
    lab.conn
        .change_property8(PropMode::REPLACE, glass, AtomEnum::WM_CLASS, AtomEnum::STRING, b"glass\0GlassApp\0")
        .unwrap();
    lab.map_managed(glass);
    let glass_redirected = || {
        lab.status()["clients"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["window"].as_u64() == Some(u64::from(glass)))
            .is_some_and(|c| !c["composite"].is_null())
    };
    until("glass window to be selectively redirected", glass_redirected);

    // 2. Open a game window with _NET_WM_PID = 42424 and enter fullscreen.
    let game = lab.conn.generate_id().unwrap();
    lab.conn
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT, game, lab.root, 200, 200, 800, 600, 0,
            WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )
        .unwrap();
    lab.conn
        .change_property32(PropMode::REPLACE, game, lab.a._NET_WM_PID, AtomEnum::CARDINAL, &[42424])
        .unwrap();
    lab.map_managed(game);
    assert_eq!(lab.prop32(lab.root, lab.a._NFUA_FULLSCREEN_PID), [0]);

    let hint_path = lab.dir.join("run/nfua/wm-fullscreen.json");
    lab.change_state(game, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    until("fullscreen PID published", || lab.prop32(lab.root, lab.a._NFUA_FULLSCREEN_PID) == [42424]);
    assert_eq!(lab.prop32(lab.root, lab.a._NFUA_FULLSCREEN_ACTIVE), [1]);
    until("glass redirection suspended during fullscreen", || !glass_redirected());

    let raw1 = fs::read_to_string(&hint_path).expect("wm-fullscreen.json written");
    let v1: Value = serde_json::from_str(&raw1).expect("valid json");
    assert_eq!(v1["active"], true);
    assert_eq!(v1["pid"], 42424);
    let seq1 = v1["seq"].as_u64().expect("seq");
    assert!(seq1 >= 1);

    // 3. Steady-state activity while fullscreen must NOT rewrite wm-fullscreen.json (seq unchanged).
    lab.conn
        .change_property8(PropMode::REPLACE, game, AtomEnum::WM_NAME, AtomEnum::STRING, b"Game Tick\0")
        .unwrap();
    lab.settle();
    let v_steady: Value = serde_json::from_str(&fs::read_to_string(&hint_path).unwrap()).unwrap();
    assert_eq!(v_steady["seq"].as_u64(), Some(seq1), "no rewrite without state/PID transition");

    // 4. Exit fullscreen -> _NFUA_FULLSCREEN_PID cleared to 0, hint updated atomically, glass resumes.
    lab.change_state(game, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    until("fullscreen PID cleared", || lab.prop32(lab.root, lab.a._NFUA_FULLSCREEN_PID) == [0]);
    assert_eq!(lab.prop32(lab.root, lab.a._NFUA_FULLSCREEN_ACTIVE), [0]);
    let v2: Value = serde_json::from_str(&fs::read_to_string(&hint_path).unwrap()).unwrap();
    assert_eq!(v2["active"], false);
    assert_eq!(v2["pid"], 0);
    assert!(v2["seq"].as_u64().unwrap() > seq1);
    until("glass redirection restored after fullscreen", glass_redirected);
}

#[test]
fn glass_backdrop_gen_bumps_on_restack_and_skips_during_fullscreen_suspend() {
    let lab = Lab::new("glass-gen");
    let atom_gen = lab
        .conn
        .intern_atom(false, b"_NFUA_GLASS_BACKDROP_GEN")
        .unwrap()
        .reply()
        .unwrap()
        .atom;

    // 1. Glass OFF by default -> mapping/restacking windows does NOT publish _NFUA_GLASS_BACKDROP_GEN.
    let w1 = lab.normal(100, 100, 500, 400);
    let w2 = lab.normal(240, 180, 500, 400);
    lab.settle();
    assert!(
        lab.prop32(lab.root, atom_gen).is_empty(),
        "glass OFF must not publish _NFUA_GLASS_BACKDROP_GEN"
    );

    // 2. Enable glass in theme.json & reload WM -> _NFUA_GLASS_BACKDROP_GEN starts bumping on restack!
    let theme_path = lab.dir.join("config/nfua/shell/theme.json");
    fs::write(
        &theme_path,
        r##"{"apps":"dark","shell":"dark","glass_enabled":true,"glass_strength":"balanced"}"##,
    )
    .unwrap();
    assert!(lab.cli(&["--reload"]).status.success());
    until("initial glass backdrop gen", || !lab.prop32(lab.root, atom_gen).is_empty());
    let g0 = lab.prop32(lab.root, atom_gen)[0];
    assert!(g0 >= 1);

    // Restacking w1 above w2 bumps _NFUA_GLASS_BACKDROP_GEN.
    lab.message(w1, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    until("restack bumps glass gen", || {
        lab.prop32(lab.root, atom_gen).first().copied().unwrap_or(0) > g0
    });
    let g1 = lab.prop32(lab.root, atom_gen)[0];

    // 3. Enter fullscreen on w2 -> fullscreen_suspend == true -> ALL glass refresh work skipped!
    lab.change_state(w2, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    until("fullscreen active", || lab.prop32(lab.root, lab.a._NFUA_FULLSCREEN_ACTIVE) == [1]);
    lab.settle();
    let g_fs = lab.prop32(lab.root, atom_gen)[0];

    // Move/restack w1 behind fullscreen game -> _NFUA_GLASS_BACKDROP_GEN MUST stay frozen (0.00 ns tax!).
    lab.conn
        .configure_window(w1, &ConfigureWindowAux::new().x(160).y(140))
        .unwrap();
    lab.conn.flush().unwrap();
    lab.settle();
    assert_eq!(
        lab.prop32(lab.root, atom_gen)[0],
        g_fs,
        "fullscreen_suspend must block all _NFUA_GLASS_BACKDROP_GEN writes"
    );

    // 4. Exit fullscreen -> glass refresh immediately resumes and bumps gen!
    lab.change_state(w2, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    until("fullscreen cleared and glass gen resumed", || {
        lab.prop32(lab.root, lab.a._NFUA_FULLSCREEN_ACTIVE) == [0]
            && lab.prop32(lab.root, atom_gen)[0] > g_fs
    });
    assert!(lab.prop32(lab.root, atom_gen)[0] > g1);
}

#[test]
fn modern_soft_corners_blend_8bit_aa_drag_shape_and_clear_on_classic_or_fullscreen() {
    let mut lab = Lab::bare("modern-aa");
    let theme_path = lab.dir.join("config/nfua/shell/theme.json");
    fs::create_dir_all(theme_path.parent().unwrap()).unwrap();
    fs::write(
        &theme_path,
        r##"{"apps":"dark","shell":"dark","ui_style":"modern","window_shadows":true,"accent":"#38bdf8"}"##,
    )
    .unwrap();

    // Paint a vivid orange root backdrop (`0xf04818`) so any 8-bit AA blend against the dark
    // Titanium Neon border (`#263852` / `#38bdf8`) produces unmistakable intermediate RGB values.
    let backdrop_rgb: u32 = 0xf04818;
    let pm = lab.conn.generate_id().unwrap();
    let depth = lab.conn.setup().roots[0].root_depth;
    lab.conn.create_pixmap(depth, pm, lab.root, 64, 64).unwrap();
    let gc = lab.conn.generate_id().unwrap();
    lab.conn.create_gc(gc, pm, &CreateGCAux::new().foreground(backdrop_rgb)).unwrap();
    lab.conn.poly_fill_rectangle(pm, gc, &[Rectangle { x: 0, y: 0, width: 64, height: 64 }]).unwrap();
    lab.conn.free_gc(gc).unwrap();
    let xroot = lab.conn.intern_atom(false, b"_XROOTPMAP_ID").unwrap().reply().unwrap().atom;
    lab.conn.change_property32(PropMode::REPLACE, lab.root, xroot, AtomEnum::PIXMAP, &[pm]).unwrap();
    lab.conn
        .change_window_attributes(lab.root, &ChangeWindowAttributesAux::new().background_pixel(backdrop_rgb))
        .unwrap();
    lab.conn.clear_area(false, lab.root, 0, 0, 0, 0).unwrap();
    lab.conn.flush().unwrap();

    lab.start_wm(&[]);
    let win = lab.normal(400, 300, 800, 600);
    lab.settle();

    let corner_phase = |lab: &Lab, w: Window| -> String {
        let st = lab.status();
        st["clients"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["window"] == w)
            .and_then(|c| c["corner_phase"].as_str())
            .unwrap_or("")
            .to_string()
    };

    let assert_shadowed_backdrop_corner = |px: u32, label: &str| {
        let (pr, pg, pb) = (((px >> 16) & 0xff) as i32, ((px >> 8) & 0xff) as i32, (px & 0xff) as i32);
        let (br, bg, bb) = (
            ((backdrop_rgb >> 16) & 0xff) as i32,
            ((backdrop_rgb >> 8) & 0xff) as i32,
            (backdrop_rgb & 0xff) as i32,
        );
        assert!(
            pr <= br && pr >= (br * 65) / 100 && pg <= bg && pg >= (bg * 65) / 100 && pb <= bb && pb >= (bb * 65) / 100 && px < backdrop_rgb,
            "{label}: expected T91-shadowed backdrop near 0x{backdrop_rgb:06x}, got 0x{px:06x}"
        );
    };

    // 1. Modern (Soft) default: 10 lpx @ 200% = 20 px, settled in silky 8-bit AA mode.
    assert_eq!(lab.rounded(win), Some(20));
    assert_eq!(corner_phase(&lab, win), "modern_settled_aa");
    let (ox, oy, fw, fh) = lab.outer(win);
    assert_shadowed_backdrop_corner(lab.pixel(ox, oy), "top-left vertex behind T91 shadow");
    assert_shadowed_backdrop_corner(lab.pixel(ox + fw - 1, oy), "top-right vertex behind T91 shadow");
    assert_shadowed_backdrop_corner(lab.pixel(ox, oy + fh - 1), "bottom-left vertex behind T91 shadow");
    assert_shadowed_backdrop_corner(lab.pixel(ox + fw - 1, oy + fh - 1), "bottom-right vertex behind T91 shadow");
    assert_eq!(lab.pixel((ox - 32).max(0), (oy - 32).max(0)), backdrop_rgb, "outside shadow pad is exact backdrop");

    // Scan the full G2 22x22 top-left corner patch on screen: MUST contain true 8-bit intermediate
    // AA pixels (NOT binary backdrop_rgb / border_rgb) AND ease smoothly along y=0 up to x=R=20!
    let border_px = lab.pixel(ox + fw / 2, oy);
    let title_px = lab.pixel(ox + 100, oy + 10);
    let mut aa_pixels = std::collections::HashSet::new();
    for dy in 0..22 {
        for dx in 0..22 {
            let p = lab.pixel(ox + dx, oy + dy);
            if p != backdrop_rgb && p != border_px && p != title_px {
                aa_pixels.insert(p);
            }
        }
    }
    assert!(
        aa_pixels.len() >= 12,
        "expected >= 12 distinct 8-bit anti-aliased RGB levels in G2 top-left corner, got {} (border={border_px:#08x}, title={title_px:#08x})",
        aa_pixels.len()
    );
    // The n=3.10 superellipse joins the straight edge at x=R.
    let rim = lab.pixel(ox + 12, oy);
    assert!(rim != backdrop_rgb && rim != border_px, "fractional coverage near the tangent");
    for dx in 19..=22 {
        assert_eq!(lab.pixel(ox + dx, oy), border_px, "seamless join at {dx}");
    }

    // 2. Drag the window: transitions through ModernDragShape during drag, then re-settles to
    // `modern_settled_aa` ~80 ms after drag ends.
    lab.drag((ox + 200, oy + 20), (ox + 340, oy + 120));
    until("corner re-settles to modern_settled_aa after drag", || {
        corner_phase(&lab, win) == "modern_settled_aa"
    });
    let (nx, ny, _, _) = lab.outer(win);
    assert!(nx > ox && ny > oy, "window moved during drag");
    assert_shadowed_backdrop_corner(lab.pixel(nx, ny), "cut corner stays clean over T91 shadow after drag");
    assert_eq!(lab.pixel((nx - 32).max(0), (ny - 32).max(0)), backdrop_rgb, "outside new shadow pad is exact backdrop");

    // 3. Maximized clears rounding immediately; restoring returns to Modern AA.
    let (h, v) = (lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    lab.change_state(win, 1, h, v);
    lab.settle();
    assert_eq!(lab.rounded(win), None);
    assert_eq!(corner_phase(&lab, win), "none");
    lab.change_state(win, 0, h, v);
    until("restored to modern_settled_aa", || corner_phase(&lab, win) == "modern_settled_aa");

    // 4. Fullscreen clears rounding immediately (`0.00 ns` esports tax); exiting restores it.
    lab.change_state(win, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    lab.settle();
    assert_eq!(lab.rounded(win), None);
    assert_eq!(corner_phase(&lab, win), "none");
    lab.change_state(win, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    until("exited fullscreen back to modern_settled_aa", || {
        corner_phase(&lab, win) == "modern_settled_aa"
    });

    // 5. Switching to Classic mode live restores crisp 90° sharp square frames (`0 px`).
    fs::write(
        &theme_path,
        r##"{"apps":"dark","shell":"dark","ui_style":"classic","accent":"#0078d7"}"##,
    )
    .unwrap();
    assert!(lab.cli(&["--reload"]).status.success());
    until("classic mode clears rounding to 90 deg square", || {
        lab.rounded(win).is_none() && corner_phase(&lab, win) == "none"
    });
    let frame = lab.parent(win);
    let (_, _, cfw, cfh) = lab.outer(win);
    assert_eq!(lab.bounding(frame), [(0, 0, cfw, cfh)], "classic frame is crisp 90° square");

    // 6. Modern mode with default window_shadows=false (omitted) keeps G2 rounded corners with 0/4 shadow strips!
    fs::write(
        &theme_path,
        r##"{"apps":"dark","shell":"dark","ui_style":"modern","accent":"#0078d7"}"##,
    )
    .unwrap();
    assert!(lab.cli(&["--reload"]).status.success());
    until("modern mode without window_shadows has G2 rounding and 0 shadow strips", || {
        lab.rounded(win).is_some()
            && corner_phase(&lab, win) == "modern_settled_aa"
            && lab.status()["clients"]
                .as_array()
                .is_some_and(|arr| arr.iter().all(|c| c["shadows_shown"] == false && c["shadow_strips"] == 0))
    });
}

// -------------------------------------------------------------------------------------------------
// Uncomposited Frosted Glass Titlebars + Gate 4 PNG Verification
// -------------------------------------------------------------------------------------------------

#[test]
fn glass_titlebar_renders_screen_aligned_backdrop_focus_hierarchy_and_live_sync() {
    use nfua_common_rs::glass::{GlassStrength, WallpaperBlurPublisher, WALLPAPER_BLUR_FLAG_LIVE};
    use std::io::BufWriter;

    let mut lab = Lab::bare("glass-titlebar");
    fs::write(
        lab.dir.join("config/nfua/shell/theme.json"),
        r##"{"apps":"dark","shell":"dark","ui_style":"modern","glass_enabled":true,"glass_strength":"balanced","glass_live_wallpaper":"live144hz","accent":"#38bdf8"}"##,
    )
    .unwrap();
    fs::create_dir_all(lab.dir.join("config/nfua/frames")).unwrap();
    fs::write(
        lab.dir.join("config/nfua/frames/config.json"),
        r#"{"button_style":"modern","corner_radius":10}"#,
    )
    .unwrap();

    // Build a 3840x2160 vivid Northern Lights (cyan / emerald / violet aurora curtains) backdrop.
    let (sw, sh) = (3840u32, 2160u32);
    let make_aurora = |phase: f32| -> Vec<u8> {
        let mut bgra = vec![0u8; (sw as usize) * (sh as usize) * 4];
        for y in 0..sh {
            let v = y as f32 / (sh - 1) as f32;
            for x in 0..sw {
                let u = x as f32 / (sw - 1) as f32;
                let wave = ((u * 5.2 + phase).sin() * 0.5 + 0.5).powf(1.2);
                let curtain = (1.0 - ((v - (0.28 + 0.18 * (u * 3.1 + phase).cos())).abs() * 2.2)).clamp(0.0, 1.0);
                // Sweep electric cyan -> emerald aurora -> violet-magenta -> sapphire across 4K width.
                let (ar, ag, ab) = if u < 0.34 {
                    let k = u / 0.34;
                    (10.0 * (1.0 - k) + 28.0 * k, 185.0 * (1.0 - k) + 255.0 * k, 255.0 * (1.0 - k) + 120.0 * k)
                } else if u < 0.68 {
                    let k = (u - 0.34) / 0.34;
                    (28.0 * (1.0 - k) + 220.0 * k, 255.0 * (1.0 - k) + 56.0 * k, 120.0 * (1.0 - k) + 250.0 * k)
                } else {
                    let k = (u - 0.68) / 0.32;
                    (220.0 * (1.0 - k) + 16.0 * k, 56.0 * (1.0 - k) + 225.0 * k, 250.0 * (1.0 - k) + 255.0 * k)
                };
                let glow = 0.35 + 0.65 * (0.55 * curtain + 0.45 * wave);
                let base_r = 10.0 * (1.0 - v);
                let base_g = 18.0 * (1.0 - v);
                let base_b = 34.0 * (1.0 - v * 0.5);
                let r = (base_r + ar * glow).clamp(0.0, 255.0) as u8;
                let g = (base_g + ag * glow).clamp(0.0, 255.0) as u8;
                let b = (base_b + ab * glow).clamp(0.0, 255.0) as u8;
                let o = ((y as usize) * (sw as usize) + (x as usize)) * 4;
                bgra[o] = b;
                bgra[o + 1] = g;
                bgra[o + 2] = r;
                bgra[o + 3] = 255;
            }
        }
        bgra
    };

    let aurora0 = make_aurora(0.0);
    let shm_dir = lab.dir.join("run/nfua");
    fs::create_dir_all(&shm_dir).unwrap();
    fs::set_permissions(&shm_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let mut publisher = WallpaperBlurPublisher::at_path(shm_dir.join("wallpaper-blur.shm"));
    publisher
        .publish_full(&aurora0, sw, sh, GlassStrength::Balanced, WALLPAPER_BLUR_FLAG_LIVE)
        .unwrap();

    // Paint the exact Northern Lights backdrop onto Xvfb root + _XROOTPMAP_ID so HaloEngine & X11 capture match.
    let depth = lab.conn.setup().roots[0].root_depth;
    let pm = lab.conn.generate_id().unwrap();
    lab.conn.create_pixmap(depth, pm, lab.root, sw as u16, sh as u16).unwrap();
    let gc = lab.conn.generate_id().unwrap();
    lab.conn.create_gc(gc, pm, &CreateGCAux::new().graphics_exposures(0)).unwrap();
    let chunk_rows = 64u32;
    let stride = (sw as usize) * 4;
    for y0 in (0..sh).step_by(chunk_rows as usize) {
        let rows = (sh - y0).min(chunk_rows);
        let slice = &aurora0[(y0 as usize) * stride..((y0 + rows) as usize) * stride];
        lab.conn
            .put_image(ImageFormat::Z_PIXMAP, pm, gc, sw as u16, rows as u16, 0, y0 as i16, 0, depth, slice)
            .unwrap();
    }
    lab.conn.free_gc(gc).unwrap();
    lab.conn
        .change_window_attributes(lab.root, &ChangeWindowAttributesAux::new().background_pixmap(pm))
        .unwrap();
    let xroot = lab.conn.intern_atom(false, b"_XROOTPMAP_ID").unwrap().reply().unwrap().atom;
    lab.conn.change_property32(PropMode::REPLACE, lab.root, xroot, AtomEnum::PIXMAP, &[pm]).unwrap();
    lab.conn.clear_area(false, lab.root, 0, 0, sw as u16, sh as u16).unwrap();
    lab.conn.flush().unwrap();

    lab.start_wm(&[]);

    // Helper to create a clean dark-themed app window so the showcase PNG looks crisp.
    let make_app = |x: i16, y: i16, w: u16, h: u16, title: &str, bg: u32| -> Window {
        let win = lab.conn.generate_id().unwrap();
        let mask = EventMask::STRUCTURE_NOTIFY | EventMask::BUTTON_PRESS | EventMask::PROPERTY_CHANGE;
        lab.conn
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                lab.root,
                x,
                y,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(bg).event_mask(mask),
            )
            .unwrap();
        lab.user_position(win, x.into(), y.into());
        lab.title(win, title);
        lab.map_managed(win);
        win
    };

    // Unfocused left window (cyan -> emerald aurora span), focused right window (emerald -> violet span).
    let win_unfocused = make_app(260, 260, 1460, 880, "Files — Файли (Inactive)", 0x00_10_16_20);
    let win_focused = make_app(1560, 420, 1520, 900, "NFUA Terminal — Вікно (Focused)", 0x00_0c_11_1a);

    // Ensure win_focused is strictly focused and ModernSettledAa corners are settled.
    lab.message(win_focused, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    until("focused window is active and corners settled", || {
        lab.active() == win_focused
            && lab.status()["clients"]
                .as_array()
                .is_some_and(|arr| arr.iter().all(|c| c["corner_phase"] == "modern_settled_aa"))
    });
    lab.settle();

    type Rgb = (u8, u8, u8);
    let rgb_at = |x: i32, y: i32| -> Rgb {
        let p = lab.pixel(x, y);
        (((p >> 16) & 0xff) as u8, ((p >> 8) & 0xff) as u8, (p & 0xff) as u8)
    };
    let titlebar_samples = |win: Window| -> [Rgb; 3] {
        let (ox, oy, ow, _) = lab.outer(win);
        // Sample inside the clear upper glass band (oy + 10, above centered text & away from right buttons).
        let y = oy + 10;
        [rgb_at(ox + (ow * 16) / 100, y), rgb_at(ox + (ow * 46) / 100, y), rgb_at(ox + (ow * 76) / 100, y)]
    };

    // 1. Verify screen-aligned gradient across focused and unfocused glass titlebars.
    let [fl, fm, fr] = titlebar_samples(win_focused);
    let f_span = (fl.0 as i32 - fr.0 as i32)
        .abs()
        .max((fl.1 as i32 - fr.1 as i32).abs())
        .max((fl.2 as i32 - fr.2 as i32).abs());
    assert!(
        f_span >= 12,
        "focused glass titlebar must reflect aurora backdrop gradient (not flat): L={fl:?} M={fm:?} R={fr:?}"
    );

    let [ul, um, ur] = titlebar_samples(win_unfocused);
    let u_span = (ul.0 as i32 - ur.0 as i32)
        .abs()
        .max((ul.1 as i32 - ur.1 as i32).abs())
        .max((ul.2 as i32 - ur.2 as i32).abs());
    assert!(
        u_span >= 8,
        "unfocused glass titlebar must still carry blurred backdrop gradient: L={ul:?} M={um:?} R={ur:?}"
    );

    // 2. Verify active vs inactive hierarchy at the exact same window (win_unfocused focused vs unfocused).
    lab.message(win_unfocused, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    until("win_unfocused becomes active", || lab.active() == win_unfocused);
    lab.settle();
    let [ul_active, _, ur_active] = titlebar_samples(win_unfocused);
    let luma = |c: (u8, u8, u8)| 0.299 * f32::from(c.0) + 0.587 * f32::from(c.1) + 0.114 * f32::from(c.2);
    assert!(
        luma(ul_active) > luma(ul) + 3.0 || (ul_active.2 as i32 - ul.2 as i32).abs() >= 4,
        "focused vs unfocused titlebar at same screen coords must be visually distinct: active={ul_active:?} vs inactive={ul:?} (right active={ur_active:?} vs {ur:?})"
    );

    // Restore focus to win_focused before move/live checks.
    lab.message(win_focused, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    until("win_focused re-activated", || lab.active() == win_focused);
    lab.settle();

    // 3. Moving win_focused horizontally shifts the sampled titlebar backdrop to match new screen (x, y).
    let (fx0, fy0, _, _) = lab.outer(win_focused);
    let [before_l, _, _] = titlebar_samples(win_focused);
    lab.drag((fx0 + 400, fy0 + 30), (fx0 + 160, fy0 + 30));
    lab.settle();
    let (fx1, _, _, _) = lab.outer(win_focused);
    assert!(fx1 < fx0 - 150, "win_focused moved left: {fx0} -> {fx1}");
    let [after_l, _, _] = titlebar_samples(win_focused);
    let move_delta = (before_l.0 as i32 - after_l.0 as i32)
        .abs()
        .max((before_l.1 as i32 - after_l.1 as i32).abs())
        .max((before_l.2 as i32 - after_l.2 as i32).abs());
    assert!(
        move_delta >= 6,
        "moving window horizontally must shift glass backdrop sample: before={before_l:?} after={after_l:?}"
    );

    // Move win_focused back to showcase position (1560, 420).
    lab.drag((fx1 + 400, fy0 + 30), (1560 + 400, 420 + 30));
    until("win_focused settled after drag back", || {
        lab.status()["clients"]
            .as_array()
            .is_some_and(|arr| arr.iter().all(|c| c["corner_phase"] == "modern_settled_aa"))
    });
    lab.settle();

    // 4. Live _NFUA_WALLPAPER_BLUR_SEQ tick repaints glass titlebar.
    let [pre_live_l, _, _] = titlebar_samples(win_focused);
    let aurora1 = make_aurora(2.35);
    let seq = publisher
        .publish_full(&aurora1, sw, sh, GlassStrength::Balanced, WALLPAPER_BLUR_FLAG_LIVE)
        .unwrap();
    WallpaperBlurPublisher::notify_x11_seq(&lab.conn, lab.root, lab.a._NFUA_WALLPAPER_BLUR_SEQ, seq);
    lab.settle();
    let [post_live_l, _, _] = titlebar_samples(win_focused);
    let live_delta = (pre_live_l.0 as i32 - post_live_l.0 as i32)
        .abs()
        .max((pre_live_l.1 as i32 - post_live_l.1 as i32).abs())
        .max((pre_live_l.2 as i32 - post_live_l.2 as i32).abs());
    assert!(
        live_delta >= 4,
        "_NFUA_WALLPAPER_BLUR_SEQ tick must refresh visible glass titlebars: before={pre_live_l:?} after={post_live_l:?}"
    );

    // Restore aurora0 for crisp Gate 4 showcase PNG `/tmp/wm_glass_titlebar_verify.png`.
    let seq2 = publisher
        .publish_full(&aurora0, sw, sh, GlassStrength::Balanced, WALLPAPER_BLUR_FLAG_LIVE)
        .unwrap();
    WallpaperBlurPublisher::notify_x11_seq(&lab.conn, lab.root, lab.a._NFUA_WALLPAPER_BLUR_SEQ, seq2);
    lab.settle();

    // Capture full 3840x2160 200% lossless PNG in 128-row chunks (zero resizing).
    let mut rgba = Vec::with_capacity((sw as usize) * (sh as usize) * 4);
    for y0 in (0..sh).step_by(128) {
        let rows = (sh - y0).min(128);
        let img = lab
            .conn
            .get_image(ImageFormat::Z_PIXMAP, lab.root, 0, y0 as i16, sw as u16, rows as u16, !0)
            .unwrap()
            .reply()
            .unwrap();
        for px in img.data.as_chunks::<4>().0 {
            rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }
    }
    let out_path = Path::new("/tmp/wm_glass_titlebar_verify.png");
    let file = fs::File::create(out_path).unwrap();
    let mut enc = png::Encoder::new(BufWriter::new(file), sw, sh);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().unwrap();
    writer.write_image_data(&rgba).unwrap();
}
