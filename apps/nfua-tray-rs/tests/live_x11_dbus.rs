//! End-to-end X11 + private D-Bus integration tests for `nfua-tray-rs`.
//!
//! Strictly uses private hidden `Xvfb` within `:565..:569` + private `dbus-run-session`
//! with isolated `HOME`/`XDG_CONFIG_HOME`/`XDG_RUNTIME_DIR` and `prlimit --core=1:1`.

use std::env;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, ImageFormat, MapState, Window};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;

static X11_TEST_LOCK: Mutex<()> = Mutex::new(());

struct PrivateXvfb {
    disp: String,
    disp_num: u32,
    child: Child,
    tmp: PathBuf,
}

impl PrivateXvfb {
    fn start(tag: &str) -> Self {
        let tmp = env::temp_dir().join(format!(
            "nfua-rust-lab-tray-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        for d in 565u32..=569 {
            let lock = PathBuf::from(format!("/tmp/.X{d}-lock"));
            let sock = PathBuf::from(format!("/tmp/.X11-unix/X{d}"));
            if lock.exists() || sock.exists() {
                continue;
            }
            let disp = format!(":{d}");
            let mut child = Command::new("prlimit")
                .args([
                    "--core=1:1",
                    "Xvfb",
                    &disp,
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
                .expect("spawn Xvfb");
            let dl = Instant::now() + Duration::from_secs(4);
            while Instant::now() < dl {
                if sock.exists() {
                    return Self {
                        disp,
                        disp_num: d,
                        child,
                        tmp,
                    };
                }
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        panic!("no free Xvfb display in :565..:569");
    }
}

impl Drop for PrivateXvfb {
    fn drop(&mut self) {
        let pid = self.child.id();
        if let Ok(cmd) = fs::read(format!("/proc/{pid}/cmdline")) {
            if cmd.windows(4).any(|w| w == b"Xvfb") {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
        }
        let dl = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dl {
            if self.child.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.tmp);
        let sock = PathBuf::from(format!("/tmp/.X11-unix/X{}", self.disp_num));
        let dl2 = Instant::now() + Duration::from_secs(1);
        while sock.exists() && Instant::now() < dl2 {
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

fn find_tray_window(conn: &RustConnection, root: Window) -> Option<(Window, i16, i16, u16, u16)> {
    let tree = conn.query_tree(root).ok()?.reply().ok()?;
    let mut candidates = tree.children;
    while let Some(w) = candidates.pop() {
        if let Ok(Ok(attr)) = conn.get_window_attributes(w).map(|c| c.reply()) {
            if attr.map_state == MapState::VIEWABLE {
                if let Ok(Ok(prop)) = conn
                    .get_property(false, w, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 64)
                    .map(|c| c.reply())
                {
                    let title = String::from_utf8_lossy(&prop.value);
                    if title.contains("Select which icons appear on the taskbar") {
                        let g = conn.get_geometry(w).ok()?.reply().ok()?;
                        let tr = conn.translate_coordinates(w, root, 0, 0).ok()?.reply().ok()?;
                        return Some((w, tr.dst_x, tr.dst_y, g.width, g.height));
                    }
                }
            }
        }
        if let Ok(Ok(sub)) = conn.query_tree(w).map(|c| c.reply()) {
            candidates.extend(sub.children);
        }
    }
    None
}

fn sample_rgb(conn: &RustConnection, win: Window, x: i16, y: i16) -> (u8, u8, u8) {
    let img = conn
        .get_image(ImageFormat::Z_PIXMAP, win, x, y, 1, 1, !0u32)
        .unwrap()
        .reply()
        .unwrap();
    (img.data[2], img.data[1], img.data[0])
}

fn write_atomic_str(path: &Path, text: &str) {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text).unwrap();
    fs::rename(&tmp, path).unwrap();
}

#[test]
fn test_x11_live_input_theme_reload_and_geometry_persist() {
    let _guard = X11_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let xvfb = PrivateXvfb::start("x11live");
    let home = xvfb.tmp.join("home");
    let xdg_cfg = home.join(".config");
    let xdg_run = xvfb.tmp.join("run");
    let shell_dir = xdg_cfg.join("nfua").join("shell");
    let tray_dir = xdg_cfg.join("nfua").join("tray");
    fs::create_dir_all(&shell_dir).unwrap();
    fs::create_dir_all(&tray_dir).unwrap();
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&xdg_run).unwrap();

    let theme_file = shell_dir.join("theme.json");
    let fonts_file = shell_dir.join("fonts.json");
    write_atomic_str(&theme_file, r#"{"apps":"dark","shell":"dark"}"#);
    write_atomic_str(&fonts_file, r#"{"smoothing":"off"}"#);

    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-tray-rs"));
    let mut tray_cmd = Command::new("prlimit");
    tray_cmd
        .arg("--core=1:1")
        .arg(&bin)
        .arg("--demo")
        .env_clear()
        .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_RUNTIME_DIR", &xdg_run)
        .env("DISPLAY", &xvfb.disp);
    nfua_common_rs::test_env::command_with_scale(&mut tray_cmd, "2")
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .env("NFUA_SHELL_THEME_FILE", &theme_file)
        .env("NFUA_SHELL_FONTS_FILE", &fonts_file)
        .env("NFUA_TRAY_CONFIG_DIR", &tray_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child_guard = ChildGuard(Some(tray_cmd.spawn().expect("spawn nfua-tray-rs")));

    let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
    let root = conn.setup().roots[screen_num].root;

    let mut found = None;
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if let Some(info) = find_tray_window(&conn, root) {
            found = Some(info);
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let (win, wx, wy, ww, wh) = found.expect("nfua-tray-rs window did not map");
    assert_eq!((ww, wh), (1440, 1720), "200% HiDPI default 720x860 logical");

    // 1. Verify Dark mode colours (#202020 bg, #0078d7 toggle ON pill center, #2b2b2b card)
    assert_eq!(sample_rgb(&conn, win, 10, 10), (0x20, 0x20, 0x20));
    let pill_before = sample_rgb(&conn, win, 104, 228);
    assert_eq!(pill_before, (0x00, 0x78, 0xd7), "toggle pill center should be blue ON");
    assert_eq!(sample_rgb(&conn, win, 500, 460), (0x2b, 0x2b, 0x2b));

    // 2. Real X11 pointer click on Toggle switch -> turns OFF!
    let _ = conn.xtest_fake_input(6, 0, 0, root, wx + 104, wy + 228, 0);
    let _ = conn.xtest_fake_input(4, 1, 0, root, wx + 104, wy + 228, 0);
    let _ = conn.xtest_fake_input(5, 1, 0, root, wx + 104, wy + 228, 0);
    let _ = conn.flush();

    let mut toggled = false;
    let dl2 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < dl2 {
        if sample_rgb(&conn, win, 104, 228) == (0x20, 0x20, 0x20) {
            toggled = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(toggled, "clicking toggle pill via X11 input must switch it OFF");

    // 3. Live theme.json hot-reload Dark -> Light -> Dark (ignoring apps key)
    write_atomic_str(&theme_file, r#"{"apps":"dark","shell":"light"}"#);
    let mut turned_light = false;
    let dl3 = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl3 {
        if sample_rgb(&conn, win, 10, 10) == (0xff, 0xff, 0xff) {
            turned_light = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(turned_light, "theme.json shell=light must switch open window live");
    assert_eq!(sample_rgb(&conn, win, 500, 460), (0xf2, 0xf2, 0xf2));

    write_atomic_str(&theme_file, r#"{"apps":"light","shell":"dark"}"#);
    let mut back_dark = false;
    let dl4 = Instant::now() + Duration::from_secs(3);
    while Instant::now() < dl4 {
        if sample_rgb(&conn, win, 10, 10) == (0x20, 0x20, 0x20) {
            back_dark = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(back_dark, "theme.json shell=dark must switch open window back to dark");

    // 4. Real X11 click on App #1 combo opens ChoicePopup, then Escape dismisses popup,
    //    and second Escape closes the main window cleanly & saves windows.json!
    let _ = conn.xtest_fake_input(6, 0, 0, root, wx + 1000, wy + 755, 0);
    let _ = conn.xtest_fake_input(4, 1, 0, root, wx + 1000, wy + 755, 0);
    let _ = conn.xtest_fake_input(5, 1, 0, root, wx + 1000, wy + 755, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(150));

    let pkeys = nfua_common_rs::shm_surface::PhysicalKeys::from_connection(&conn);
    let esc_kc = pkeys
        .code_for_keysym(nfua_common_rs::shm_surface::XK_ESCAPE)
        .expect("Esc keycode");
    let _ = conn.xtest_fake_input(2, esc_kc, 0, root, 0, 0, 0);
    let _ = conn.xtest_fake_input(3, esc_kc, 0, root, 0, 0, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(120));

    let _ = conn.xtest_fake_input(2, esc_kc, 0, root, 0, 0, 0);
    let _ = conn.xtest_fake_input(3, esc_kc, 0, root, 0, 0, 0);
    let _ = conn.flush();

    let dl5 = Instant::now() + Duration::from_secs(3);
    let mut exited = false;
    while Instant::now() < dl5 {
        if let Ok(Some(st)) = child_guard.0.as_mut().unwrap().try_wait() {
            assert!(st.success(), "nfua-tray-rs exited non-zero: {st}");
            exited = true;
            child_guard.0 = None;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if !exited {
        if let Some(mut child) = child_guard.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        panic!("nfua-tray-rs did not close on Escape");
    }

    let wjson = tray_dir.join("windows.json");
    assert!(wjson.is_file(), "windows.json must be saved on close");
    let saved_txt = fs::read_to_string(&wjson).unwrap();
    assert!(saved_txt.contains("\"main\""), "windows.json missing main key");
}

#[test]
fn test_private_dbus_status_and_live_tray_set_action() {
    let _guard = X11_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let xvfb = PrivateXvfb::start("dbuslive");
    let home = xvfb.tmp.join("home");
    let xdg_cfg = home.join(".config");
    let xdg_run = xvfb.tmp.join("run");
    let tray_dir = xdg_cfg.join("nfua").join("tray");
    let shell_dir = xdg_cfg.join("nfua").join("shell");
    fs::create_dir_all(&tray_dir).unwrap();
    fs::create_dir_all(&shell_dir).unwrap();
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&xdg_run).unwrap();
    write_atomic_str(&shell_dir.join("theme.json"), r#"{"apps":"dark","shell":"light"}"#);
    write_atomic_str(
        &tray_dir.join("config.json"),
        r#"{"apps":{"alpha":{"title":"Alpha App","desktop":"alpha","first_seen":1,"last_seen":1}}}"#,
    );

    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-tray-rs"));
    let actions_log = xvfb.tmp.join("actions.log");
    let script = r#"
import json, os, subprocess, sys, threading
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

bus_addr = os.environ["DBUS_SESSION_BUS_ADDRESS"]
assert "/run/user/" not in bus_addr, "must be private bus"
app_id = "io.github.nfuaos.TaskbarTrayRsTest"
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
me = bus.get_unique_name()

PROPS = Gio.DBusNodeInfo.new_for_xml("""<node><interface name="org.freedesktop.DBus.Properties">
 <method name="GetAll"><arg type="s" direction="in"/><arg type="a{sv}" direction="out"/></method>
 <method name="Get"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
</interface></node>""").interfaces[0]
HOOKS = Gio.DBusNodeInfo.new_for_xml("""<node><interface name="%s.Hooks">
 <method name="Status"><arg type="s" direction="out"/></method></interface></node>""" % app_id).interfaces[0]
ACTIONS = Gio.DBusNodeInfo.new_for_xml("""<node><interface name="org.gtk.Actions">
 <method name="Activate"><arg type="s" direction="in"/><arg type="av" direction="in"/><arg type="a{sv}" direction="in"/></method>
</interface></node>""").interfaces[0]

def watcher_call(_c, _s, _p, _i, method, args, inv):
    if method == "Get" and args.unpack()[1] == "RegisteredStatusNotifierItems":
        inv.return_value(GLib.Variant("(v)", (GLib.Variant("as", [f"{me}/alpha"]),)))
    else:
        inv.return_dbus_error("org.freedesktop.DBus.Error.UnknownProperty", "no")

def item_call(_c, _s, _p, _i, method, _args, inv):
    pix = [(32, 32, bytes([255, 10, 200, 30]) * (32 * 32))]
    inv.return_value(GLib.Variant("(a{sv})", ({
        "Id": GLib.Variant("s", "alpha"),
        "Title": GLib.Variant("s", "Alpha App"),
        "Status": GLib.Variant("s", "Active"),
        "IconPixmap": GLib.Variant("a(iiay)", pix),
        "ToolTip": GLib.Variant("(sa(iiay)ss)", ("", [], "Alpha tip", "")),
    },)))

def bar_call(_c, _s, _p, _i, _m, _a, inv):
    inv.return_value(GLib.Variant("(s)", (json.dumps({
        "items": ["start", "tasks", "tray", "volume", "clock", "peek"],
        "available": ["tasks", "tray", "volume", "clock"],
        "tray": {
            "cfg_order": ["alpha", "beta"],
            "cfg_shown": ["alpha"],
            "new_icons": "overflow",
            "shown": ["alpha"],
            "hidden": ["beta"],
        },
    }),)))

def actions_call(_c, _s, _p, _i, _m, args, inv):
    name, params, _extra = args.unpack()
    with open(sys.argv[2], "a") as f:
        f.write(f"{name} {json.dumps(params)}\n")
    inv.return_value(None)

bus.register_object("/alpha", PROPS, item_call, None, None)
bus.register_object("/StatusNotifierWatcher", PROPS, watcher_call, None, None)
bus.register_object("/" + app_id.replace(".", "/"), HOOKS, bar_call, None, None)
bus.register_object("/" + app_id.replace(".", "/"), ACTIONS, actions_call, None, None)

loop = GLib.MainLoop()
left = [2]
out_box = []

def worker():
    try:
        env = dict(os.environ, NFUA_TASKBAR_APP_ID=app_id)
        r1 = subprocess.run([sys.argv[1], "--status"], env=env, capture_output=True, text=True, timeout=10)
        r2 = subprocess.run([sys.argv[1], "--status", "--json"], env=env, capture_output=True, text=True, timeout=10)
        shot = os.path.join(os.path.dirname(sys.argv[2]), "live_dbus_shot.png")
        r3 = subprocess.run([sys.argv[1], "--shot", shot], env=env, capture_output=True, text=True, timeout=10)
        # Launch live window (connected to private D-Bus) and click Toggle via XTest -> verify tray-set!
        live_proc = subprocess.Popen([sys.argv[1]], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            import ctypes, time
            time.sleep(0.5)
            # Use x11rb-style click via libX11 + libXtst on our private DISPLAY (:565..:569)
            x11 = ctypes.CDLL("libX11.so.6")
            xtst = ctypes.CDLL("libXtst.so.6")
            x11.XOpenDisplay.restype = ctypes.c_void_p
            x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
            dpy = x11.XOpenDisplay(os.environ["DISPLAY"].encode())
            if dpy:
                # Window is centered on 3840x2160 with size 1440x1720 -> (1200, 220)
                tx, ty = 1200 + 104, 220 + 228
                xtst.XTestFakeMotionEvent(ctypes.c_void_p(dpy), -1, tx, ty, 0)
                xtst.XTestFakeButtonEvent(ctypes.c_void_p(dpy), 1, 1, 0)
                xtst.XTestFakeButtonEvent(ctypes.c_void_p(dpy), 1, 0, 0)
                x11.XFlush(ctypes.c_void_p(dpy))
                for _ in range(30):
                    if os.path.isfile(sys.argv[2]) and os.path.getsize(sys.argv[2]) > 0:
                        break
                    time.sleep(0.05)
                x11.XCloseDisplay(ctypes.c_void_p(dpy))
        finally:
            live_proc.terminate()
            try:
                live_proc.wait(timeout=3)
            except Exception:
                live_proc.kill()
        actions_txt = open(sys.argv[2]).read() if os.path.isfile(sys.argv[2]) else ""
        out_box.append((r1.returncode, r1.stdout, r2.returncode, r2.stdout, r3.returncode, os.path.isfile(shot), r3.stderr, actions_txt))
    finally:
        GLib.idle_add(loop.quit)

def got(*_a):
    left[0] -= 1
    if left[0] == 0:
        threading.Thread(target=worker, daemon=True).start()

for name in ("org.kde.StatusNotifierWatcher", app_id):
    Gio.bus_own_name_on_connection(bus, name, Gio.BusNameOwnerFlags.NONE, got, lambda *_: sys.exit(3))
GLib.timeout_add_seconds(20, lambda: os._exit(9))
loop.run()
rc1, out1, rc2, out2, rc3, shot_ok, err3, actions_txt = out_box[0]
assert rc1 == 0, f"rc1={rc1} out={out1}"
assert 'look     : light (key "shell"' in out1, out1
assert "source: nfua-taskbar (live)" in out1, out1
assert "new icons hidden: True" in out1, out1
assert "taskbar  : alpha" in out1, out1
assert "overflow : beta" in out1, out1
assert "plugins  : bar:volume, bar:clock" in out1, out1
assert rc2 == 0, f"rc2={rc2}"
j = json.loads(out2)
assert j["ok"] is True and j["theme"] == "light" and j["shown"] == ["alpha"] and j["hidden"] == ["beta"], j
assert rc3 == 0 and shot_ok, f"rc3={rc3} shot_ok={shot_ok} err3={err3}"
assert "tray-set " in actions_txt and '\\"new_icons\\":\\"bar\\"' in actions_txt, f"actions={actions_txt!r}"
print("DBUS_OK", flush=True)
"#;

    let mut res_cmd = Command::new("prlimit");
    res_cmd
        .args(["--core=1:1", "dbus-run-session", "--", "python3", "-c", script])
        .arg(&bin)
        .arg(&actions_log)
        .env_clear()
        .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_RUNTIME_DIR", &xdg_run)
        .env("DISPLAY", &xvfb.disp);
    nfua_common_rs::test_env::command_with_scale(&mut res_cmd, "2")
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .env("NFUA_SHELL_THEME_FILE", shell_dir.join("theme.json"))
        .env("NFUA_TRAY_CONFIG_DIR", &tray_dir);
    let res = res_cmd.output().expect("run private dbus test");
    assert!(
        res.status.success(),
        "private dbus test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(String::from_utf8_lossy(&res.stdout).contains("DBUS_OK"));
}
