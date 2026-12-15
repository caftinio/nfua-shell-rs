//! End-to-end CLI, IPC, and live Xvfb (:522) interactive GUI parity tests for `nfua-studio-rs`.

use serde_json::Value;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn studio_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nfua-studio-rs"))
}

struct Sandbox {
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    data: PathBuf,
    state: PathBuf,
    cache: PathBuf,
    runtime: PathBuf,
    apps: PathBuf,
    icons_file: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let root = env::temp_dir().join(format!(
            "nfua-rust-lab-studio-it-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = home.join(".config");
        let data = home.join(".local/share");
        let state = home.join(".local/state");
        let cache = home.join(".cache");
        let runtime = root.join("rt");
        let apps = root.join("apps");
        for d in [&home, &cfg, &data, &state, &cache, &runtime, &apps] {
            fs::create_dir_all(d).unwrap();
        }
        fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
        fs::write(
            cfg.join("nfua/shell/theme.json"),
            "{\"mode\":\"dark\",\"apps\":\"dark\",\"shell\":\"dark\"}\n",
        )
        .unwrap();

        // Create stand-in app manifest
        let calc_assets = apps.join("nfua-calc/assets");
        fs::create_dir_all(&calc_assets).unwrap();
        fs::write(
            calc_assets.join("slots.json"),
            r#"{"format":1,"app":"calc","slots":[
                {"id":"calc.app","where":"calculator window icon","sizes":[16,32],"tint":false,"origin":"ours","fallback":"fluent:calculator"}
            ]}"#,
        )
        .unwrap();

        let icons_file = cfg.join("nfua/shell/icons.json");
        Self {
            root,
            home,
            cfg,
            data,
            state,
            cache,
            runtime,
            apps,
            icons_file,
        }
    }

    fn cmd(&self, readonly: bool) -> Command {
        let mut c = Command::new(studio_bin());
        c.env_clear();
        c.env("PATH", "/usr/bin:/bin");
        c.env("HOME", &self.home);
        c.env("XDG_CONFIG_HOME", &self.cfg);
        c.env("XDG_DATA_HOME", &self.data);
        c.env("XDG_STATE_HOME", &self.state);
        c.env("XDG_CACHE_HOME", &self.cache);
        c.env("XDG_RUNTIME_DIR", &self.runtime);
        c.env("NFUA_APPS_DIR", &self.apps);
        c.env("NFUA_ICONS_FILE", &self.icons_file);
        c.env("NFUA_HARNESS", "1");
        nfua_common_rs::test_env::command_with_scale(&mut c, "2");
        if readonly {
            c.env("NFUA_STUDIO_READONLY", "1");
        }
        c.stdin(Stdio::null());
        c
    }

    fn write_sample_svg(&self, name: &str) -> PathBuf {
        let p = self.root.join(name);
        fs::write(
            &p,
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect x="4" y="4" width="24" height="24" fill="#2b9df4"/></svg>"##,
        )
        .unwrap();
        p
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }
    fn kill_now(&mut self) {
        if let Some(mut c) = self.0.take() {
            stop_child(&mut c);
        }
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

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

fn ipc_send(sock: &Path, line: &str) -> Option<String> {
    let mut stream = UnixStream::connect(sock).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    stream.write_all(format!("{line}\n").as_bytes()).ok()?;
    let mut reader = BufReader::new(stream);
    let mut out = String::new();
    reader.read_line(&mut out).ok()?;
    Some(out.trim().to_string())
}

#[test]
fn test_cli_full_icon_and_preset_lifecycle() {
    let sb = Sandbox::new("cli");

    // --status while stopped
    let out = sb.cmd(false).arg("--status").output().unwrap();
    assert!(out.status.success());
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["running"], false);
    assert_eq!(st["visible"], false);
    assert_eq!(st["theme"], "dark");

    // --list --json
    let out = sb.cmd(false).args(["--list", "--json"]).output().unwrap();
    assert!(out.status.success());
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(list["slots"].as_array().unwrap().iter().any(|s| s["id"] == "calc.app"));
    assert!(list["presets"].as_array().unwrap().iter().any(|p| p["name"] == "NFUA default"));

    // --check FILE --slot ID
    let svg = sb.write_sample_svg("mycalc.svg");
    let out = sb
        .cmd(false)
        .args(["--check", svg.to_str().unwrap(), "--slot", "calc.app"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let chk: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(chk["slot"], "calc.app");
    assert_ne!(chk["result"], "error");

    // --assign, --export-pack, --import-pack --plan, --reset, --undo
    let out = sb
        .cmd(false)
        .args(["--assign", "calc.app", svg.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    let assigned: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(assigned["saved"], true);

    let pack_zip = sb.root.join("exported.zip");
    let out = sb
        .cmd(false)
        .args([
            "--export-pack",
            pack_zip.to_str().unwrap(),
            "--name",
            "MyPack",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(pack_zip.is_file());

    let out = sb
        .cmd(false)
        .args(["--import-pack", pack_zip.to_str().unwrap(), "--plan"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["usable"], 1);

    // --guide FILE
    let guide_html = sb.root.join("guide.html");
    let out = sb
        .cmd(false)
        .args(["--guide", guide_html.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(fs::read_to_string(&guide_html).unwrap().contains("calc.app"));

    // --reset & --undo
    let out = sb.cmd(false).args(["--reset", "calc.app"]).output().unwrap();
    assert!(out.status.success());
    let out = sb.cmd(false).arg("--undo").output().unwrap();
    assert!(out.status.success());

    // Presets lifecycle: --save-preset, --presets --json, --export, --import --plan, --apply --plan, --apply, --roll-back
    let out = sb.cmd(false).args(["--save-preset", "TestLook"]).output().unwrap();
    assert!(out.status.success());

    let out = sb.cmd(false).args(["--presets", "--json"]).output().unwrap();
    assert!(out.status.success());
    let pl: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(pl["presets"].as_array().unwrap().iter().any(|p| p["name"] == "TestLook"));

    let bundle = sb.root.join("testlook.nfua-theme");
    let out = sb
        .cmd(false)
        .args(["--export", bundle.to_str().unwrap(), "--preset", "TestLook"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(bundle.is_file());

    let out = sb
        .cmd(true) // read-only plan MUST succeed!
        .args(["--import", bundle.to_str().unwrap(), "--plan"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let iplan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(iplan["name"], "TestLook");
    assert_eq!(iplan["name_taken"], true);

    let out = sb
        .cmd(false)
        .args(["--apply", "NFUA default"])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = sb.cmd(false).arg("--roll-back").output().unwrap();
    assert!(out.status.success());

    // Read-only gate refuses writes
    let out = sb.cmd(true).arg("--reset-all").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn test_live_x11_gui_ipc_and_tab_switching() {
    let sb = Sandbox::new("x11");
    let disp = ":522";

    let xvfb_child = Command::new("prlimit")
        .args([
            "--core=1:1",
            "Xvfb",
            disp,
            "-screen",
            "0",
            "2560x1600x24",
            "-dpi",
            "192",
            "-nolisten",
            "tcp",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn Xvfb :522");
    let mut xvfb = ChildGuard::new(xvfb_child);
    thread::sleep(Duration::from_millis(500));

    let sock_path = sb.runtime.join("nfua-studio-test.sock");
    let app_child = sb
        .cmd(true)
        .env("DISPLAY", disp)
        .env("NFUA_STUDIO_SERVER", &sock_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nfua-studio-rs");
    let mut app = ChildGuard::new(app_child);

    // Wait for IPC socket to come online
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut ready = false;
    while Instant::now() < deadline {
        if let Some(reply) = ipc_send(&sock_path, "PING") {
            if reply == "PONG" || reply == "OK" {
                ready = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(80));
    }
    assert!(ready, "nfua-studio-rs IPC did not answer PING within 6s");

    // Verify --status over IPC
    let st_raw = ipc_send(&sock_path, "STATUS").expect("STATUS reply");
    let st: Value = serde_json::from_str(&st_raw).unwrap();
    assert_eq!(st["running"], true);
    assert_eq!(st["visible"], true);
    assert_eq!(st["painted"], true);
    assert_eq!(st["page"], "presets");

    // Verify PAGE\tdesktop, PAGE\tstart-logo, and SHOW\tcalc.app IPC switching
    assert_eq!(ipc_send(&sock_path, "PAGE\tstart-logo").as_deref(), Some("OK"));
    let st_logo: Value = serde_json::from_str(&ipc_send(&sock_path, "STATUS").unwrap()).unwrap();
    assert_eq!(st_logo["page"], "start-logo");

    assert_eq!(ipc_send(&sock_path, "PAGE\tdesktop").as_deref(), Some("OK"));
    let st2: Value = serde_json::from_str(&ipc_send(&sock_path, "STATUS").unwrap()).unwrap();
    assert_eq!(st2["page"], "desktop");

    assert_eq!(ipc_send(&sock_path, "SHOW\tcalc.app").as_deref(), Some("OK"));
    let st3: Value = serde_json::from_str(&ipc_send(&sock_path, "STATUS").unwrap()).unwrap();
    assert_eq!(st3["page"], "icons");
    assert_eq!(st3["selected"], "calc.app");

    // Verify live --set theme=light over IPC
    let set_r = sb
        .cmd(true)
        .env("DISPLAY", disp)
        .env("NFUA_STUDIO_SERVER", &sock_path)
        .args(["--set", "theme=light"])
        .output()
        .unwrap();
    assert!(set_r.status.success());
    let st4: Value = serde_json::from_str(&ipc_send(&sock_path, "STATUS").unwrap()).unwrap();
    assert_eq!(st4["theme"], "light");

    // Send real X11 click via x11rb::xtest on the "Themes & Presets" tab (around x=140, y=130 at 2x scale)
    if let Ok((conn, _)) = x11rb::rust_connection::RustConnection::connect(Some(disp)) {
        use x11rb::connection::Connection;
        use x11rb::protocol::xtest::ConnectionExt as XTestExt;
        // Click around (140, 130) physical px (Themes & Presets tab is x=4..290, y=104..168 with banner)
        let _ = conn.xtest_fake_input(6, 0, 0, 0, 140, 130, 0); // MotionNotify
        let _ = conn.xtest_fake_input(4, 1, 0, 0, 140, 130, 0); // ButtonPress 1
        let _ = conn.xtest_fake_input(5, 1, 0, 0, 140, 130, 0); // ButtonRelease 1
        let _ = conn.flush();
        thread::sleep(Duration::from_millis(250));
    }

    // Clean quit via IPC
    assert_eq!(ipc_send(&sock_path, "QUIT").as_deref(), Some("OK"));
    thread::sleep(Duration::from_millis(300));
    app.kill_now();
    xvfb.kill_now();
}
