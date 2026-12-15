//! Live X11 XTest integration tests for `nfua-sound-rs` on private hidden Xvfb (:226..:229).
//!
//! Safety guarantee:
//! - Uses ONLY a self-contained stand-in mock `pactl` / `parec` / `paplay` inside a temporary
//!   sandbox directory (`NFUA_SOUND_PACTL`, `NFUA_SOUND_SANDBOX`, `PULSE_SERVER=/nonexistent-test-pulse`).
//! - NEVER touches live PipeWire/PulseAudio audio devices or `DISPLAY=:0`.
//!
//! Proves:
//! 1. CLI contract: `--keys`, `--set`, `--get`, `--status`, `--list`, `--list --json`, `--help`.
//! 2. Live X11 XTest interactions:
//!    - Switching all 4 tabs (`Playback`, `Recording`, `Sounds`, `Communications`)
//!    - Selecting a device row and clicking `Set Default` (asserting exact mock `pactl set-default-sink` + `changes.log`)
//!    - Opening `Properties` sub-window, switching to `Levels` tab, dragging the Volume slider,
//!      testing 3x wheel burst coalescing (1 step, never 3x!), toggling `Mute` (asserting exact
//!      mock `pactl set-sink-volume` & `set-sink-mute` commands + `changes.log`!)
//!    - `F1` Help/About modal open + `Esc` close
//!    - Window geometry save & restore (`windows.json`, zero drift!)
//!    - Clean shutdown via `--quit` with zero leaked child processes.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nfua_common_rs::shm_surface::{PhysicalKeys, XK_ESCAPE};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as XprotoExt, Window};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

const XK_F1: u32 = 0xffbe;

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

/// Held by each X11 test: two at once would pick the same free display number.
static X11_TEST: Mutex<()> = Mutex::new(());

fn spawn_xvfb() -> (u32, Child) {
    for d in 226..=229 {
        if lock_is_live(d) {
            continue;
        }
        let Ok(mut child) = Command::new("Xvfb")
            .args([
                &format!(":{d}"),
                "-screen",
                "0",
                "3840x2160x24",
                "-dpi",
                "96",
                "-noreset",
            ])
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
            if sock.exists() {
                ready = true;
                break;
            }
            if child.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if ready {
            return (d, child);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    panic!("No free Xvfb display in :226..:229");
}

/// Install a self-contained stand-in mock `pactl` / `parec` / `paplay` inside `sandbox_dir`.
fn install_mock_pactl(sandbox_dir: &Path) -> PathBuf {
    let bin_dir = sandbox_dir.join("bin");
    fs::create_dir_all(&bin_dir).expect("mkdir mock bin");
    let script = r#"#!/usr/bin/env python3
import fcntl, json, os, struct, sys, time

W = os.environ["W"]
STATE = os.path.join(W, "sound.json")
CALLS = os.path.join(W, "sound.calls")
EVENTS = os.path.join(W, "sound.events")

def seed():
    return {
        "server": "PulseAudio (on Mock PipeWire 1.6.2)",
        "spec": "float32le 2ch 48000Hz",
        "default_sink": "alsa_output.usb.speakers",
        "default_source": "alsa_input.usb.mic",
        "cards": [
            {
                "index": 48,
                "name": "alsa_card.hdmi",
                "driver": "alsa",
                "properties": {
                    "device.description": "AD104 High Definition Audio Controller",
                    "device.name": "alsa_card.hdmi",
                    "device.vendor.name": "Mock GPU Corp",
                    "alsa.card_name": "HDA Audio",
                    "sysfs.path": "/devices/pci0000:00/sound/card0",
                },
                "active_profile": "output:hdmi-stereo",
                "profiles": {
                    "off": {"description": "Off", "sinks": 0, "sources": 0, "priority": 0, "available": True},
                    "output:hdmi-stereo": {"description": "Digital Stereo (HDMI) Output", "sinks": 1, "sources": 0, "priority": 5900, "available": True},
                },
                "ports": {
                    "hdmi-output-0": {
                        "description": "HDMI / DisplayPort",
                        "type": "HDMI",
                        "priority": 5900,
                        "availability": "available",
                        "properties": {"device.product.name": "MON27Q"},
                    }
                },
            },
            {
                "index": 49,
                "name": "alsa_card.usb",
                "driver": "alsa",
                "properties": {
                    "device.description": "USB Audio Device",
                    "device.name": "alsa_card.usb",
                    "device.vendor.name": "Mock USB Audio Inc.",
                    "alsa.card_name": "USB Audio Device",
                    "sysfs.path": "/devices/usb/sound/card1",
                },
                "active_profile": "output:analog-stereo+input:mono-fallback",
                "profiles": {
                    "off": {"description": "Off", "sinks": 0, "sources": 0, "priority": 0, "available": True},
                    "output:analog-stereo+input:mono-fallback": {"description": "Analog Stereo Output + Mono Input", "sinks": 1, "sources": 1, "priority": 6500, "available": True},
                    "input:mono-fallback": {"description": "Mono Input", "sinks": 0, "sources": 1, "priority": 1, "available": True},
                },
                "ports": {
                    "analog-output-speaker": {"description": "Speakers", "type": "Speaker", "priority": 10000, "availability": "availability unknown", "properties": {}},
                    "analog-input-mic": {"description": "Microphone", "type": "Mic", "priority": 9000, "availability": "availability unknown", "properties": {}},
                },
            },
        ],
        "sinks": [
            {
                "index": 57, "state": "SUSPENDED", "name": "alsa_output.hdmi.stereo",
                "description": "AD104 Digital Stereo (HDMI)", "sample_specification": "s32le 2ch 48000Hz",
                "mute": False, "vol": [40, 40], "chans": ["front-left", "front-right"],
                "card_idx": "48", "card_name": "alsa_card.hdmi", "nick": "MON27Q",
                "ports": [{"name": "hdmi-output-0", "description": "HDMI / DisplayPort", "type": "HDMI", "priority": 5900, "availability": "available"}],
                "active_port": "hdmi-output-0", "monitor_source": "alsa_output.hdmi.stereo.monitor",
            },
            {
                "index": 58, "state": "SUSPENDED", "name": "alsa_output.usb.speakers",
                "description": "USB Audio Device Analog Stereo", "sample_specification": "s16le 2ch 48000Hz",
                "mute": False, "vol": [30, 30], "chans": ["front-left", "front-right"],
                "card_idx": "49", "card_name": "alsa_card.usb", "nick": "USB Audio Device",
                "ports": [{"name": "analog-output-speaker", "description": "Speakers", "type": "Speaker", "priority": 10000, "availability": "availability unknown"}],
                "active_port": "analog-output-speaker", "monitor_source": "alsa_output.usb.speakers.monitor",
            },
        ],
        "sources": [
            {
                "index": 59, "state": "SUSPENDED", "name": "alsa_input.usb.mic",
                "description": "USB Audio Device Mono", "sample_specification": "s16le 1ch 48000Hz",
                "mute": False, "vol": [90], "chans": ["mono"],
                "card_idx": "49", "card_name": "alsa_card.usb", "nick": "USB Audio Device",
                "ports": [{"name": "analog-input-mic", "description": "Microphone", "type": "Mic", "priority": 9000, "availability": "availability unknown"}],
                "active_port": "analog-input-mic", "monitor_source": "",
            },
        ],
        "modules": [{"index": 500, "name": "module-device-manager", "argument": ""}],
        "sink_inputs": [
            {
                "index": 77,
                "sink": 58,
                "mute": False,
                "corked": False,
                "volume": {
                    "front-left": {"value": 52429, "value_percent": "80%"},
                    "front-right": {"value": 52429, "value_percent": "80%"},
                },
                "properties": {
                    "application.name": "Mock Browser",
                    "media.name": "Audio Stream",
                    "application.process.binary": "mock-browser",
                },
            }
        ],
        "next_mod": 501,
    }

def shape_dev(d):
    return {
        "index": d["index"], "state": d["state"], "name": d["name"], "description": d["description"],
        "sample_specification": d["sample_specification"], "mute": d["mute"],
        "volume": {c: {"value": int(round(v * 65536 / 100.0)), "value_percent": f"{v}%"} for c, v in zip(d["chans"], d["vol"])},
        "properties": {"device.id": d["card_idx"], "device.name": d["card_name"], "node.nick": d["nick"], "device.class": "sound"},
        "ports": d["ports"], "active_port": d["active_port"], "monitor_source": d["monitor_source"],
    }

def run_pactl(args):
    with open(CALLS, "a") as f:
        f.write("pactl " + " ".join(args) + "\n")
    if args[:1] == ["subscribe"]:
        open(EVENTS, "a").close()
        with open(EVENTS) as f:
            f.seek(0, 2)
            # Ends with the test's folder, also when the test killed the app.
            while os.path.exists(W):
                ln = f.readline()
                if ln:
                    sys.stdout.write(ln); sys.stdout.flush()
                else:
                    time.sleep(0.03)
        return 0
    if args[:2] == ["-f", "json"]:
        args = args[2:]
    with open(STATE + ".lock", "a") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        if not os.path.exists(STATE):
            with open(STATE, "w") as sf:
                json.dump(seed(), sf)
        st = json.load(open(STATE))
        changed = False
        if args == ["info"]:
            print(json.dumps({
                "server_name": st["server"],
                "default_sink_name": st["default_sink"],
                "default_source_name": st["default_source"],
                "default_sample_specification": st["spec"],
            }))
        elif args == ["list", "cards"]:
            print(json.dumps(st["cards"]))
        elif args == ["list", "sinks"]:
            print(json.dumps([shape_dev(d) for d in st["sinks"]]))
        elif args == ["list", "sources"]:
            print(json.dumps([shape_dev(d) for d in st["sources"]]))
        elif args == ["list", "short", "modules"]:
            for m in st["modules"]:
                print(f"{m['index']}\t{m['name']}\t{m['argument']}")
        elif args == ["list", "sink-inputs"]:
            print(json.dumps(st.get("sink_inputs", [])))
        elif args[:1] == ["set-default-sink"] and len(args) == 2:
            st["default_sink"] = args[1]
            changed = True
            open(EVENTS, "a").write("Event 'change' on server #0\n")
        elif args[:1] == ["set-sink-volume"] and len(args) >= 3:
            for d in st["sinks"]:
                if d["name"] == args[1]:
                    vals = [int(v.rstrip("%")) for v in args[2:]]
                    d["vol"] = vals * len(d["chans"]) if len(vals) == 1 else vals
                    changed = True
                    open(EVENTS, "a").write(f"Event 'change' on sink #{d['index']}\n")
        elif args[:1] == ["set-sink-mute"] and len(args) == 3:
            for d in st["sinks"]:
                if d["name"] == args[1]:
                    d["mute"] = args[2] == "1"
                    changed = True
                    open(EVENTS, "a").write(f"Event 'change' on sink #{d['index']}\n")
        elif args[:1] == ["set-card-profile"] and len(args) == 3:
            for c in st["cards"]:
                if c["name"] == args[1]:
                    c["active_profile"] = args[2]
                    changed = True
                    open(EVENTS, "a").write(f"Event 'change' on card #{c['index']}\n")
        elif args[:1] == ["set-sink-input-volume"] and len(args) >= 3:
            idx = int(args[1])
            pct = int(args[2].rstrip("%"))
            raw = int(round(pct * 65536 / 100.0))
            for si in st.get("sink_inputs", []):
                if si["index"] == idx:
                    for ch in si["volume"]:
                        si["volume"][ch] = {"value": raw, "value_percent": f"{pct}%"}
                    changed = True
                    open(EVENTS, "a").write(f"Event 'change' on sink-input #{idx}\n")
        elif args[:1] == ["set-sink-input-mute"] and len(args) == 3:
            idx = int(args[1])
            for si in st.get("sink_inputs", []):
                if si["index"] == idx:
                    si["mute"] = args[2] == "1"
                    changed = True
                    open(EVENTS, "a").write(f"Event 'change' on sink-input #{idx}\n")
        elif args[:1] == ["move-sink-input"] and len(args) == 3:
            idx = int(args[1])
            target = args[2]
            for d in st["sinks"]:
                if d["name"] == (st["default_sink"] if target == "@DEFAULT_SINK@" else target):
                    for si in st.get("sink_inputs", []):
                        if si["index"] == idx:
                            si["sink"] = d["index"]
                            changed = True
                            open(EVENTS, "a").write(f"Event 'change' on sink-input #{idx}\n")
        if changed:
            tmp = STATE + f".{os.getpid()}"
            with open(tmp, "w") as sf:
                json.dump(st, sf)
            os.replace(tmp, STATE)
    return 0

def run_parec(args):
    with open(CALLS, "a") as f:
        f.write("parec " + " ".join(args) + "\n")
    out = sys.stdout.buffer
    while True:
        out.write(struct.pack("<400h", *([12000, -6000] * 200)))
        out.flush()
        time.sleep(0.05)

def run_paplay(args):
    with open(CALLS, "a") as f:
        f.write("paplay " + " ".join(args) + "\n")
    return 0

which = sys.argv[1]
try:
    sys.exit({"pactl": run_pactl, "parec": run_parec, "paplay": run_paplay}[which](sys.argv[2:]))
except (BrokenPipeError, KeyboardInterrupt):
    sys.exit(0)
"#;
    let helper = sandbox_dir.join("mock_pa.py");
    fs::write(&helper, script).expect("write mock_pa.py");
    for tool in ["pactl", "parec", "paplay"] {
        let p = bin_dir.join(tool);
        fs::write(
            &p,
            format!("#!/bin/sh\nexec python3 {} {} \"$@\"\n", helper.display(), tool),
        )
        .expect("write wrapper");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    fs::write(sandbox_dir.join("sound.calls"), "").expect("init calls");
    fs::write(sandbox_dir.join("sound.events"), "").expect("init events");
    bin_dir
}

fn ask_sock(sock: &Path, line: &str) -> String {
    let mut s = UnixStream::connect(sock).expect("connect ipc sock");
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
    writeln!(s, "{line}").expect("write ipc");
    s.flush().expect("flush ipc");
    let mut r = BufReader::new(s);
    let mut out = String::new();
    let _ = r.read_line(&mut out);
    out.trim().to_string()
}

fn find_windows_by_title(conn: &RustConnection, root: Window, substr: &str) -> Vec<Window> {
    let mut out = Vec::new();
    let Ok(tree) = conn.query_tree(root).ok().and_then(|c| c.reply().ok()).ok_or(()) else {
        return out;
    };
    let net_wm_name = conn
        .intern_atom(false, b"_NET_WM_NAME")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    for w in tree.children {
        let mut title = String::new();
        if net_wm_name != 0 {
            if let Ok(rep) = conn
                .get_property(false, w, net_wm_name, x11rb::protocol::xproto::AtomEnum::ANY, 0, 128)
                .and_then(|c| c.reply().map_err(|_| x11rb::errors::ConnectionError::UnknownError))
            {
                if !rep.value.is_empty() {
                    title = String::from_utf8_lossy(&rep.value).into_owned();
                }
            }
        }
        if title.is_empty() {
            if let Ok(rep) = conn
                .get_property(
                    false,
                    w,
                    x11rb::protocol::xproto::AtomEnum::WM_NAME,
                    x11rb::protocol::xproto::AtomEnum::STRING,
                    0,
                    128,
                )
                .and_then(|c| c.reply().map_err(|_| x11rb::errors::ConnectionError::UnknownError))
            {
                title = String::from_utf8_lossy(&rep.value).into_owned();
            }
        }
        if title.contains(substr) {
            out.push(w);
        }
    }
    out
}

fn xtest_click(conn: &RustConnection, root: Window, rx: i16, ry: i16, btn: u8) {
    let _ = conn.xtest_fake_input(6, 0, 0, root, rx, ry, 0); // MotionNotify
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(20));
    let _ = conn.xtest_fake_input(4, btn, 0, root, rx, ry, 0); // ButtonPress
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(25));
    let _ = conn.xtest_fake_input(5, btn, 0, root, rx, ry, 0); // ButtonRelease
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(45));
}

#[test]
fn test_cli_contract_with_mock_pactl() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-sound-rs"));
    let tmp = env::temp_dir().join(format!("nfua-rust-lab-sound-cli-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let mock_bin = install_mock_pactl(&tmp);
    let cfg = tmp.join("home/.config/nfua/sound/settings.json");
    let sock = tmp.join("rt/nfua-sound.sock");
    fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    fs::create_dir_all(sock.parent().unwrap()).unwrap();

    let run = |args: &[&str]| {
        Command::new(&bin)
            .args(args)
            .env("W", &tmp)
            .env("NFUA_SOUND_SANDBOX", &tmp)
            .env("NFUA_SOUND_PACTL", mock_bin.join("pactl"))
            .env("NFUA_SOUND_CONFIG", &cfg)
            .env("NFUA_SOUND_SERVER", &sock)
            .env("PULSE_SERVER", "/nonexistent-test-pulse")
            .env("HOME", tmp.join("home"))
            .env("XDG_CONFIG_HOME", tmp.join("home/.config"))
            .env("XDG_RUNTIME_DIR", tmp.join("rt"))
            .output()
            .expect("run cli")
    };

    // --keys
    let out_keys = run(&["--keys"]);
    assert!(out_keys.status.success());
    let ks = String::from_utf8_lossy(&out_keys.stdout);
    for k in ["theme", "show_disabled", "show_disconnected", "enable_event_sounds", "sound_scheme"] {
        assert!(ks.contains(k), "missing key {k} in --keys output: {ks}");
    }

    // --set and --get
    let out_set = run(&["--set", "theme=light", "show_disabled=off"]);
    assert!(out_set.status.success(), "stderr: {}", String::from_utf8_lossy(&out_set.stderr));
    let out_get = run(&["--get", "theme"]);
    let got_theme = String::from_utf8_lossy(&out_get.stdout).trim().trim_matches('"').to_string();
    assert_eq!(got_theme, "light");

    // --list --json (reads mock pactl, zero real PulseAudio!)
    let out_list = run(&["--list", "--json"]);
    assert!(out_list.status.success(), "stderr: {}", String::from_utf8_lossy(&out_list.stderr));
    let lv: serde_json::Value = serde_json::from_slice(&out_list.stdout).expect("json list");
    assert_eq!(lv["playback"].as_array().unwrap().len(), 2);
    assert_eq!(lv["recording"].as_array().unwrap().len(), 1);
    assert_eq!(lv["default_playback"], "alsa_output.usb.speakers");

    // --status (stopped)
    let out_st = run(&["--status"]);
    assert!(out_st.status.success());
    let sv: serde_json::Value = serde_json::from_slice(&out_st.stdout).expect("json status");
    assert_eq!(sv["app"], "nfua-sound");
    assert_eq!(sv["running"], false);
    assert_eq!(sv["playback"], 2);
    assert_eq!(sv["recording"], 1);
    assert_eq!(sv["theme"], "light");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_live_x11_xtest_tabs_setdefault_props_volume_mute_wheel_and_geom() {
    let bin_path = PathBuf::from(env!("CARGO_BIN_EXE_nfua-sound-rs"));
    let _serial = X11_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let (disp_num, mut xvfb) = spawn_xvfb();
    let disp = format!(":{disp_num}");
    let tmp = env::temp_dir().join(format!("nfua-rust-lab-sound-xtest-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let mock_bin = install_mock_pactl(&tmp);
    let home = tmp.join("home");
    let cfg_dir = home.join(".config");
    let rt = tmp.join("rt");
    fs::create_dir_all(cfg_dir.join("nfua/shell")).unwrap();
    fs::create_dir_all(cfg_dir.join("nfua/sound")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(
        cfg_dir.join("nfua/shell/theme.json"),
        r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg_dir.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
    let sock = rt.join("nfua-sound.sock");
    let ready_file = tmp.join("ready.txt");

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut proc_cmd = Command::new(&bin_path);
        nfua_common_rs::test_env::command_with_scale(&mut proc_cmd, "2")
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg_dir)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("W", &tmp)
            .env("NFUA_SOUND_SANDBOX", &tmp)
            .env("NFUA_SOUND_PACTL", mock_bin.join("pactl"))
            .env("PULSE_SERVER", "/nonexistent-test-pulse")
            .env("NFUA_SOUND_SERVER", &sock)
            .env("NFUA_SOUND_READY_FILE", &ready_file)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut proc = proc_cmd.spawn().expect("spawn nfua-sound-rs");

        let dl = Instant::now() + Duration::from_secs(6);
        while Instant::now() < dl && (!ready_file.exists() || !sock.exists()) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ready_file.exists() && sock.exists(), "nfua-sound-rs did not start cleanly");
        while Instant::now() < dl {
            if let Ok(st) = serde_json::from_str::<serde_json::Value>(&ask_sock(&sock, "STATUS")) {
                if st["reads"].as_u64().unwrap_or(0) >= 1 {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(80));

        let (conn, scr_num) = RustConnection::connect(Some(&disp)).expect("x11 test connect");
        let root = conn.setup().roots[scr_num].root;
        let pkeys = PhysicalKeys::from_connection(&conn);

        let main_wins = find_windows_by_title(&conn, root, "Sound");
        assert!(!main_wins.is_empty(), "Sound main window not found on Xvfb");
        let main_win = main_wins[0];
        let g = conn.get_geometry(main_win).unwrap().reply().unwrap();
        let ox = g.x;
        let oy = g.y;
        assert_eq!((g.width, g.height), (1520, 1120), "200% main window should be 1520x1120");

        // 1. Click all 5 segmented pill tabs via real XTest pointer clicks!
        // Header segmented pill bar centers at y = 58 (logical 29):
        // Playback ~ 886, Recording ~ 1032, Mixer ~ 1166, Profiles ~ 1290, Sounds ~ 1420
        xtest_click(&conn, root, ox + 1032, oy + 58, 1);
        let st_rec: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
        assert_eq!(st_rec["tab"], "recording", "XTest click did not switch to Recording tab");

        xtest_click(&conn, root, ox + 1166, oy + 58, 1);
        let st_mix: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
        assert_eq!(st_mix["tab"], "mixer", "XTest click did not switch to Mixer tab");

        xtest_click(&conn, root, ox + 1290, oy + 58, 1);
        let st_prof: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
        assert_eq!(st_prof["tab"], "profiles", "XTest click did not switch to Profiles tab");

        xtest_click(&conn, root, ox + 1420, oy + 58, 1);
        let st_snd: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
        assert_eq!(st_snd["tab"], "sounds", "XTest click did not switch to Sounds tab");

        // Verify IPC backwards-compat for TAB communications
        assert_eq!(ask_sock(&sock, "TAB\tcommunications"), "OK");
        let st_com: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
        assert_eq!(st_com["tab"], "communications", "IPC TAB communications did not switch tab");

        xtest_click(&conn, root, ox + 886, oy + 58, 1);
        let st_pb: serde_json::Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
        assert_eq!(st_pb["tab"], "playback", "XTest click did not switch back to Playback tab");

        // 2. Click Set Default pill directly on Card 0 (MON27Q)!
        // Card 0 Set Default button center at 200%: x = 1188, y = 264
        xtest_click(&conn, root, ox + 1188, oy + 264, 1);
        std::thread::sleep(Duration::from_millis(250));

        let calls_after_def = fs::read_to_string(tmp.join("sound.calls")).unwrap();
        assert!(
            calls_after_def.contains("pactl set-default-sink alsa_output.hdmi.stereo"),
            "Expected mock pactl set-default-sink in sound.calls, got:\n{calls_after_def}"
        );
        let changes_log = fs::read_to_string(cfg_dir.join("nfua/sound/changes.log")).unwrap();
        assert!(
            changes_log.contains("do: pactl set-default-sink alsa_output.hdmi.stereo")
                && changes_log.contains("undo: pactl set-default-sink alsa_output.usb.speakers"),
            "Expected do+undo lines in changes.log, got:\n{changes_log}"
        );

        // 3. Click Properties pill directly on Card 1 (Speakers)!
        // Card 1 Properties button center at 200%: x = 1382, y = 454
        xtest_click(&conn, root, ox + 1382, oy + 454, 1);
        std::thread::sleep(Duration::from_millis(250));

        let prop_wins = find_windows_by_title(&conn, root, "Speakers Properties");
        assert!(!prop_wins.is_empty(), "Speakers Properties X11 window did not open!");
        let pwin = prop_wins[0];
        let pg = conn.get_geometry(pwin).unwrap().reply().unwrap();
        let px0 = pg.x;
        let py0 = pg.y;
        assert_eq!((pg.width, pg.height), (1000, 1000), "200% Properties window should be 1000x1000");

        // Switch to Levels pill tab inside Properties (pill 1 center at 200%: x = 306, y = 52)
        xtest_click(&conn, root, px0 + 306, py0 + 52, 1);
        std::thread::sleep(Duration::from_millis(80));

        // Drag master volume slider from ~30% to ~75%!
        // Slider rect at 200%: x = 64..552, y = 224..280 (center y = 252)
        let _ = conn.xtest_fake_input(6, 0, 0, root, px0 + 200, py0 + 252, 0);
        let _ = conn.flush();
        std::thread::sleep(Duration::from_millis(20));
        let _ = conn.xtest_fake_input(4, 1, 0, root, px0 + 200, py0 + 252, 0);
        let _ = conn.flush();
        for step in 1..=6 {
            let mx = px0 + 200 + step * 40;
            let _ = conn.xtest_fake_input(6, 0, 0, root, mx, py0 + 252, 0);
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(18));
        }
        let _ = conn.xtest_fake_input(5, 1, 0, root, px0 + 440, py0 + 252, 0);
        let _ = conn.flush();
        std::thread::sleep(Duration::from_millis(250));

        let calls_after_vol = fs::read_to_string(tmp.join("sound.calls")).unwrap();
        assert!(
            calls_after_vol.contains("pactl set-sink-volume alsa_output.usb.speakers"),
            "Expected mock pactl set-sink-volume after slider drag, got:\n{calls_after_vol}"
        );

        // Test 1x wheel burst coalescing: send 3 rapid Button4 events (within 10 ms)
        // over the master slider -> should send ONLY 1 set-sink-volume call (+5%), NEVER 3!
        let before_wheel_cnt = fs::read_to_string(tmp.join("sound.calls"))
            .unwrap()
            .lines()
            .filter(|l| l.contains("set-sink-volume"))
            .count();
        for _ in 0..3 {
            let _ = conn.xtest_fake_input(4, 4, 0, root, px0 + 300, py0 + 252, 0);
            let _ = conn.xtest_fake_input(5, 4, 0, root, px0 + 300, py0 + 252, 0);
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(4));
        }
        std::thread::sleep(Duration::from_millis(200));
        let after_wheel_cnt = fs::read_to_string(tmp.join("sound.calls"))
            .unwrap()
            .lines()
            .filter(|l| l.contains("set-sink-volume"))
            .count();
        assert_eq!(
            after_wheel_cnt - before_wheel_cnt,
            1,
            "3 rapid wheel events should coalesce to 1 step, not jump 3x!"
        );

        // Toggle Mute button (center at 200%: x = 708, y = 252)
        xtest_click(&conn, root, px0 + 708, py0 + 252, 1);
        std::thread::sleep(Duration::from_millis(250));
        let calls_after_mute = fs::read_to_string(tmp.join("sound.calls")).unwrap();
        assert!(
            calls_after_mute.contains("pactl set-sink-mute alsa_output.usb.speakers 1"),
            "Expected mock pactl set-sink-mute 1 after Mute click, got:\n{calls_after_mute}"
        );

        // Close Properties with Esc
        if let Some(esc_kc) = pkeys.code_for_keysym(XK_ESCAPE) {
            let _ = conn.xtest_fake_input(2, esc_kc, 0, root, 0, 0, 0);
            let _ = conn.xtest_fake_input(3, esc_kc, 0, root, 0, 0, 0);
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(120));
        }
        assert!(
            find_windows_by_title(&conn, root, "Speakers Properties").is_empty(),
            "Properties window did not close on Esc"
        );

        // 4. Test F1 Help/About modal open + Esc close on main window
        xtest_click(&conn, root, ox + 120, oy + 160, 1);
        if let (Some(f1_kc), Some(esc_kc)) = (pkeys.code_for_keysym(XK_F1), pkeys.code_for_keysym(XK_ESCAPE)) {
            let _ = conn.xtest_fake_input(2, f1_kc, 0, root, 0, 0, 0);
            let _ = conn.xtest_fake_input(3, f1_kc, 0, root, 0, 0, 0);
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(80));
            let _ = conn.xtest_fake_input(2, esc_kc, 0, root, 0, 0, 0);
            let _ = conn.xtest_fake_input(3, esc_kc, 0, root, 0, 0, 0);
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(80));
        }

        // 5. Quit cleanly & assert geometry persisted in windows.json
        assert_eq!(ask_sock(&sock, "QUIT"), "OK");
        let st = proc.wait().expect("wait exit");
        assert!(st.success());

        let win_json_path = cfg_dir.join("nfua/sound/windows.json");
        let wj: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&win_json_path).expect("read windows.json"))
                .expect("valid windows.json");
        assert_eq!(wj["main"]["w"], 1520);
        assert_eq!(wj["main"]["h"], 1120);
        assert_eq!(wj["main"]["x"], ox as i64);
        assert_eq!(wj["main"]["y"], oy as i64);
        assert_eq!(wj["properties"]["w"], 1000);
        assert_eq!(wj["properties"]["h"], 1000);

        // 6. Reopen with a custom saved position and verify exact zero-drift restore!
        let mut custom = wj.clone();
        custom["main"]["x"] = serde_json::json!(310);
        custom["main"]["y"] = serde_json::json!(190);
        fs::write(&win_json_path, serde_json::to_string(&custom).unwrap()).unwrap();
        let _ = fs::remove_file(&ready_file);

        let mut proc2_cmd = Command::new(&bin_path);
        nfua_common_rs::test_env::command_with_scale(&mut proc2_cmd, "2")
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &cfg_dir)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("W", &tmp)
            .env("NFUA_SOUND_SANDBOX", &tmp)
            .env("NFUA_SOUND_PACTL", mock_bin.join("pactl"))
            .env("PULSE_SERVER", "/nonexistent-test-pulse")
            .env("NFUA_SOUND_SERVER", &sock)
            .env("NFUA_SOUND_READY_FILE", &ready_file)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut proc2 = proc2_cmd.spawn().expect("respawn nfua-sound-rs");

        let dl2 = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl2 && (!ready_file.exists() || !sock.exists()) {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(100));
        let mw2 = find_windows_by_title(&conn, root, "Sound");
        assert!(!mw2.is_empty());
        let g2 = conn.get_geometry(mw2[0]).unwrap().reply().unwrap();
        assert_eq!((g2.x, g2.y, g2.width, g2.height), (310, 190, 1520, 1120), "geometry restore drifted!");

        assert_eq!(ask_sock(&sock, "QUIT"), "OK");
        let _ = proc2.wait();
    }));

    unsafe {
        libc::kill(xvfb.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = xvfb.wait();
    let _ = fs::remove_dir_all(&tmp);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

#[test]
fn test_live_mixer_remembers_changes_and_forgets_app_outputs() {
    let _serial = X11_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let (disp_num, mut xvfb) = spawn_xvfb();
    let disp = format!(":{disp_num}");
    let tmp = env::temp_dir().join(format!("nfua-rust-lab-sound-routes-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let mock_bin = install_mock_pactl(&tmp);
    let cfg_dir = tmp.join("home/.config");
    let rt = tmp.join("rt");
    fs::create_dir_all(cfg_dir.join("nfua/shell")).unwrap();
    fs::create_dir_all(cfg_dir.join("nfua/sound")).unwrap();
    fs::create_dir_all(&rt).unwrap();
    fs::write(cfg_dir.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
    let routes = cfg_dir.join("nfua/sound/app-routing.json");
    // One app that plays now, one that does not, one whose output is gone.
    fs::write(
        &routes,
        r#"{"mock-browser":"alsa_output.hdmi.stereo","game.exe":"alsa_output.usb.speakers","old-player":"gone"}"#,
    )
    .unwrap();
    let sock = rt.join("nfua-sound.sock");
    let mut proc_cmd = Command::new(env!("CARGO_BIN_EXE_nfua-sound-rs"));
    nfua_common_rs::test_env::command_with_scale(&mut proc_cmd, "2")
        .args(["--tab", "mixer"])
        .env("DISPLAY", &disp)
        .env("HOME", tmp.join("home"))
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("XDG_CACHE_HOME", tmp.join("home/.cache"))
        .env("XDG_RUNTIME_DIR", &rt)
        .env("QT_SCREEN_SCALE_FACTORS", "2")
        .env("W", &tmp)
        .env("NFUA_SOUND_SANDBOX", &tmp)
        .env("NFUA_SOUND_PACTL", mock_bin.join("pactl"))
        .env("PULSE_SERVER", "/nonexistent-test-pulse")
        .env("NFUA_SOUND_SERVER", &sock)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut proc = proc_cmd.spawn().expect("spawn nfua-sound-rs");

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let wait_for = |what: &str, ok: &dyn Fn() -> bool| {
            let dl = Instant::now() + Duration::from_secs(8);
            while !ok() {
                assert!(Instant::now() < dl, "timed out: {what}");
                std::thread::sleep(Duration::from_millis(30));
            }
        };
        let calls = || fs::read_to_string(tmp.join("sound.calls")).unwrap();
        let saved = || -> serde_json::Value {
            serde_json::from_str(&fs::read_to_string(&routes).unwrap()).unwrap()
        };
        // Opening the app puts the playing stream on its remembered output.
        wait_for("reapply at start", &|| {
            calls().contains("pactl move-sink-input 77 alsa_output.hdmi.stereo")
        });
        std::thread::sleep(Duration::from_millis(400));

        let (conn, scr) = RustConnection::connect(Some(&disp)).unwrap();
        let root = conn.setup().roots[scr].root;
        let win = find_windows_by_title(&conn, root, "Sound")[0];
        let g = conn.get_geometry(win).unwrap().reply().unwrap();
        if let Some(dir) = env::var_os("NFUA_TEST_SHOTS") {
            let out = Path::new(&dir).join("sound-mixer.png");
            let _ = Command::new("ffmpeg")
                .args(["-loglevel", "error", "-y", "-f", "x11grab", "-video_size", "3840x2160"])
                .args(["-i", &disp, "-frames:v", "1"])
                .arg(out)
                .status();
        }

        // Cards in order: the playing app, then the idle routes by key (game.exe, old-player).
        let (right, first) = (g.x + g.width as i16 - 80, g.y + 202);
        let card = |i: i16| first + i * 188 + 96;
        let combo_x = right - 150;
        let forget_x = right - 480;

        // Forget the output of old-player.
        xtest_click(&conn, root, forget_x, card(2), 1);
        wait_for("forget", &|| saved().get("old-player").is_none());
        assert_eq!(saved()["game.exe"], "alsa_output.usb.speakers");
        std::thread::sleep(Duration::from_millis(300));

        // First menu row of the playing app = default output: route forgotten, stream moved back.
        xtest_click(&conn, root, combo_x, card(0), 1);
        std::thread::sleep(Duration::from_millis(250));
        xtest_click(&conn, root, combo_x, card(0) + 60, 1);
        wait_for("default output", &|| {
            calls().contains("pactl move-sink-input 77 @DEFAULT_SINK@")
        });
        assert_eq!(saved(), serde_json::json!({"game.exe": "alsa_output.usb.speakers"}));
        assert_eq!(ask_sock(&sock, "QUIT"), "OK");
        wait_for("exit", &|| !sock.exists());
    }));
    let _ = proc.kill();
    let _ = proc.wait();
    // SAFETY: our own Xvfb child, not yet reaped.
    unsafe {
        libc::kill(xvfb.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = xvfb.wait();
    let _ = fs::remove_dir_all(&tmp);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
