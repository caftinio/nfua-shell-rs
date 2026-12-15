//! Comprehensive 1:1 CLI, engine, profile, safety-gate, and live X11 parity tests for `nfua-startup-rs`.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, Window};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_nfua-startup-rs")
}

struct Sandbox {
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    run_dir: PathBuf,
    fake_bin: PathBuf,
    projects: PathBuf,
    sysroot: PathBuf,
    tag: String,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!(
            "/tmp/nfua-rust-lab-startup-test-{name}-{}-{id}",
            std::process::id()
        ));
        let home = root.join("home");
        let cfg = home.join(".config");
        let data = home.join(".local/share");
        let cache = home.join(".cache");
        let run_dir = root.join("run");
        let fake_bin = root.join("fake_bin");
        let projects = root.join("projects");
        let sysroot = root.join("sysroot");

        for d in [
            &home,
            &cfg,
            &data,
            &cache,
            &run_dir,
            &fake_bin,
            &projects,
            &sysroot,
            &cfg.join("autostart"),
            &cfg.join("nfua/shell"),
            &cfg.join("nfua/startup"),
            &home.join(".local/bin"),
            &sysroot.join("proc"),
            &sysroot.join("sys/class/drm/card0-HDMI-A-1"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let _ = fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700));

        // 16 GiB RAM + connected HDMI -> Full recommended
        fs::write(sysroot.join("proc/meminfo"), "MemTotal:       16777216 kB\n").unwrap();
        fs::write(sysroot.join("sys/class/drm/card0-HDMI-A-1/status"), "connected\n").unwrap();

        fs::write(
            cfg.join("nfua/shell/theme.json"),
            r##"{"apps":"dark","shell":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

        // Fake systemctl + systemd-run
        let sc = fake_bin.join("systemctl");
        fs::write(
            &sc,
            r#"#!/bin/sh
if [ "$1" = "--user" ] && [ "$2" = "show" ]; then
  cat <<'EOF'
Id=nfua-search.service
LoadState=loaded
ActiveState=active
SubState=running
Result=success
UnitFileState=enabled
MainPID=0
EOF
  exit 0
fi
exit 0
"#,
        )
        .unwrap();
        fs::set_permissions(&sc, fs::Permissions::from_mode(0o755)).unwrap();

        let sr = fake_bin.join("systemd-run");
        fs::write(&sr, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&sr, fs::Permissions::from_mode(0o755)).unwrap();

        let sb = Self {
            root,
            home,
            cfg,
            data,
            cache,
            run_dir,
            fake_bin,
            projects,
            sysroot,
            tag: format!("test-{}-{id}", std::process::id()),
        };
        sb.populate_standard_entries();
        sb
    }

    fn populate_standard_entries(&self) {
        let p = self.projects.to_string_lossy();
        let h = self.home.to_string_lossy();
        let entries = [
            ("nfua-startmenu.desktop", "Start menu", format!("python3 {p}/nfua-startmenu/nfua-startmenu.py")),
            ("nfua-explorer-background.desktop", "File Explorer", format!("python3 {p}/nfua-explorer/run.py --background")),
            ("nfua-photoviewer-background.desktop", "Photo Viewer", format!("python3 {p}/nfua-photoviewer/run.py --background")),
            ("nfua-search-flyout.desktop", "Search Flyout", format!("python3 {p}/nfua-search/run.py --daemon")),
            ("nfua-taskmgr.desktop", "Task Manager", format!("{h}/.local/bin/nfua-taskmgr --hidden")),
            ("nfua-clipboard.desktop", "Clipboard", format!("python3 {p}/nfua-clipboard/run.py")),
            ("snip-daemon.desktop", "Snip", format!("{h}/.local/bin/snip --daemon")),
            ("snip-print-watch.desktop", "Snip Watch", format!("{h}/.local/bin/snip-print-watch")),
            ("nfua-osd.desktop", "OSD", format!("python3 {p}/nfua-osd/run.py --daemon")),
            ("nfua-cad.desktop", "CAD", format!("python3 {p}/nfua-cad/run.py --daemon")),
            ("nfua-presets.desktop", "Presets", format!("python3 {p}/nfua-presets/run.py --daemon")),
            ("nfua-sticky.desktop", "Sticky Notes", format!("python3 {p}/nfua-sticky/run.py --restore")),
            ("nfua-taskbar.desktop", "Taskbar", format!("python3 {p}/nfua-taskbar/taskbar.py")),
            ("nfua-desktop.desktop", "Desktop", format!("python3 {p}/nfua-desktop/desktop.py")),
        ];
        for (fname, name, exec_cmd) in entries {
            fs::write(
                self.cfg.join("autostart").join(fname),
                format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec_cmd}\n"),
            )
            .unwrap();
        }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(bin_path());
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_CACHE_HOME", &self.cache)
            .env("XDG_RUNTIME_DIR", &self.run_dir)
            .env("XDG_CURRENT_DESKTOP", "XFCE")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_STARTUP_SANDBOX", &self.tag)
            .env("NFUA_STARTUP_FAKE_BIN", &self.fake_bin)
            .env("NFUA_STARTUP_PROJECTS", &self.projects)
            .env("NFUA_STARTUP_SYSROOT", &self.sysroot);
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn cli_help_unknown_and_dry_run_errors() {
    let sb = Sandbox::new("cli-basic");

    let h = sb.run(&["--help"]);
    assert_eq!(h.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&h.stdout).contains("NFUA Startup:"));

    let u = sb.run(&["--not-a-real-flag"]);
    assert_eq!(u.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&u.stderr).contains("unknown option"));

    let d = sb.run(&["--dry-run"]);
    assert_eq!(d.status.code(), Some(2));
}

#[test]
fn cli_status_and_keys_json_contract() {
    let sb = Sandbox::new("status-keys");

    let st = sb.run(&["--status", "--json"]);
    assert_eq!(st.status.code(), Some(0));
    let v: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert!(v["items"].is_array());
    assert!(v["hidden"].is_array());
    assert_eq!(v["desktop"], "XFCE");
    assert_eq!(v["theme"], "dark");
    assert_eq!(v["theme_which"], "apps");
    assert_eq!(v["profile"]["current"], "full");
    assert_eq!(v["profile"]["recommended"], "full");
    assert!(v["user_catalog"]["file"].is_string());

    let keys = sb.run(&["--keys", "--json"]);
    assert_eq!(keys.status.code(), Some(0));
    let kv: Value = serde_json::from_slice(&keys.stdout).unwrap();
    assert_eq!(kv["startmenu"]["kind"], "bool");
    assert_eq!(kv["startmenu"]["default"], true);
    assert_eq!(kv["startmenu"]["takes"], "on | off");

    let keys_md = sb.run(&["--keys"]);
    assert_eq!(keys_md.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&keys_md.stdout).contains("| `startmenu` |"));
}

#[test]
fn set_get_byte_identical_roundtrip_and_essential_gate() {
    let sb = Sandbox::new("set-get");
    let sm_file = sb.cfg.join("autostart/nfua-startmenu.desktop");
    let orig = fs::read_to_string(&sm_file).unwrap();

    let g1 = sb.run(&["--get", "startmenu"]);
    assert_eq!(g1.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&g1.stdout).trim(), "on");

    // Turn off
    let off = sb.run(&["--set", "startmenu", "off"]);
    assert_eq!(off.status.code(), Some(0));
    assert!(fs::read_to_string(&sm_file).unwrap().contains("Hidden=true"));
    assert_eq!(
        String::from_utf8_lossy(&sb.run(&["--get", "startmenu"]).stdout).trim(),
        "off"
    );
    // Originals backup created
    assert!(sb.data.join("nfua/startup/originals").exists());

    // Turn back on -> byte-identical!
    let on = sb.run(&["--set", "startmenu", "on"]);
    assert_eq!(on.status.code(), Some(0));
    assert_eq!(fs::read_to_string(&sm_file).unwrap(), orig);

    // Essential item without --yes -> exit 3, file untouched
    let tb_file = sb.cfg.join("autostart/nfua-taskbar.desktop");
    let tb_orig = fs::read_to_string(&tb_file).unwrap();
    let ref_off = sb.run(&["--set", "nfua-taskbar", "off"]);
    assert_eq!(ref_off.status.code(), Some(3));
    assert_eq!(fs::read_to_string(&tb_file).unwrap(), tb_orig);

    // Essential item with --yes -> succeeds
    let ok_off = sb.run(&["--set", "nfua-taskbar", "off", "--yes"]);
    assert_eq!(ok_off.status.code(), Some(0));
    assert!(fs::read_to_string(&tb_file).unwrap().contains("Hidden=true"));

    // Unknown item -> exit 2
    assert_eq!(sb.run(&["--set", "no-such-id", "off"]).status.code(), Some(2));
}

#[test]
fn profiles_apply_undo_r215_and_hardware_recommend() {
    let sb = Sandbox::new("profiles");
    let pv_file = sb.cfg.join("autostart/nfua-photoviewer-background.desktop");
    let pv_orig = fs::read_to_string(&pv_file).unwrap();

    // Dry run writes nothing
    let dry = sb.run(&["--profile", "apply", "balanced", "--dry-run"]);
    assert_eq!(dry.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&dry.stdout).contains("dry run, nothing changed"));
    assert_eq!(fs::read_to_string(&pv_file).unwrap(), pv_orig);

    // Apply balanced (no essential items -> no --yes needed)
    let ap = sb.run(&["--profile", "apply", "balanced"]);
    assert_eq!(ap.status.code(), Some(0));
    assert!(fs::read_to_string(&pv_file).unwrap().contains("Hidden=true"));

    let st: Value = serde_json::from_slice(&sb.run(&["--profile", "status", "--json"]).stdout).unwrap();
    assert_eq!(st["current"], "balanced");
    assert_eq!(st["undo"]["to"], "full");

    // Low-RAM turns off essential nfua-cad -> refuses without --yes (exit 3)
    let lr_ref = sb.run(&["--profile", "apply", "lite"]);
    assert_eq!(lr_ref.status.code(), Some(3));

    // Low-RAM with --yes -> succeeds and keeps snipwatch ON (R2-15!)
    let lr_ok = sb.run(&["--profile", "apply", "low-ram", "--yes"]);
    assert_eq!(lr_ok.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&sb.run(&["--get", "snipwatch"]).stdout).trim(),
        "on"
    );
    assert_eq!(
        String::from_utf8_lossy(&sb.run(&["--get", "snipdaemon"]).stdout).trim(),
        "off"
    );

    // Chained undo: low-ram -> balanced -> full (byte-identical)
    let u1 = sb.run(&["--profile", "undo"]);
    assert_eq!(u1.status.code(), Some(0));
    let st1: Value = serde_json::from_slice(&sb.run(&["--profile", "status", "--json"]).stdout).unwrap();
    assert_eq!(st1["current"], "balanced");

    let u2 = sb.run(&["--profile", "undo"]);
    assert_eq!(u2.status.code(), Some(0));
    let st2: Value = serde_json::from_slice(&sb.run(&["--profile", "status", "--json"]).stdout).unwrap();
    assert_eq!(st2["current"], "full");
    assert_eq!(fs::read_to_string(&pv_file).unwrap(), pv_orig);

    // Hardware recommendations on fake sysroots: 4 GB -> low-ram
    fs::write(sb.sysroot.join("proc/meminfo"), "MemTotal:        4194304 kB\n").unwrap();
    let st_low: Value = serde_json::from_slice(&sb.run(&["--profile", "status", "--json"]).stdout).unwrap();
    assert_eq!(st_low["recommended"], "low-ram");

    // Disconnected display -> headless wins over RAM
    fs::write(sb.sysroot.join("sys/class/drm/card0-HDMI-A-1/status"), "disconnected\n").unwrap();
    let st_hd: Value = serde_json::from_slice(&sb.run(&["--profile", "status", "--json"]).stdout).unwrap();
    assert_eq!(st_hd["recommended"], "headless");
}

#[test]
fn login_check_reapplies_saved_choice_and_packaged_override() {
    let sb = Sandbox::new("check-pkg");

    // Disable startmenu via --set
    assert_eq!(sb.run(&["--set", "startmenu", "off"]).status.code(), Some(0));
    // Simulate a project reinstall overwriting the desktop file without Hidden=true
    let sm_file = sb.cfg.join("autostart/nfua-startmenu.desktop");
    fs::write(
        &sm_file,
        "[Desktop Entry]\nType=Application\nName=Start menu\nExec=python3 /tmp/x.py\n",
    )
    .unwrap();

    let chk = sb.run(&["--check", "--no-live", "--no-wait"]);
    assert_eq!(chk.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&chk.stdout).contains("re-applied startmenu"));
    assert!(fs::read_to_string(&sm_file).unwrap().contains("Hidden=true"));

    // Packaged autostart override (in /etc/xdg/xdg-nfua/autostart): off creates user copy, on removes it
    let pkg_dir = sb.sysroot.join("etc/xdg/xdg-nfua/autostart");
    fs::create_dir_all(&pkg_dir).unwrap();
    fs::write(
        pkg_dir.join("nfua-edge-grab.desktop"),
        "[Desktop Entry]\nType=Application\nName=Edge Grab\nExec=/usr/bin/nfua-edge-grab\n",
    )
    .unwrap();
    let user_eg = sb.cfg.join("autostart/nfua-edge-grab.desktop");
    assert!(!user_eg.exists());

    assert_eq!(
        String::from_utf8_lossy(&sb.run(&["--get", "nfua-edge-grab"]).stdout).trim(),
        "on"
    );
    assert_eq!(sb.run(&["--set", "nfua-edge-grab", "off"]).status.code(), Some(0));
    assert!(user_eg.exists());
    assert!(fs::read_to_string(&user_eg).unwrap().contains("Hidden=true"));

    assert_eq!(sb.run(&["--set", "nfua-edge-grab", "on"]).status.code(), Some(0));
    assert!(!user_eg.exists(), "turning packaged item back on removes redundant user override");
}

#[test]
fn user_catalog_and_automation_readonly_gate() {
    let sb = Sandbox::new("user-cat-gate");
    fs::write(
        sb.cfg.join("nfua/startup/catalog.json"),
        r#"{
          "items": [
            {"id": "my-custom", "group": "Custom Tools", "kind": "xdg",
             "file": "{config}/autostart/my-custom.desktop",
             "name": "My Custom Helper", "owner": "user", "desc": "Custom helper"},
            {"id": "startmenu", "group": "Custom Tools", "kind": "xdg",
             "file": "{config}/autostart/dup.desktop", "name": "Dup"}
          ],
          "ignored_files": ["ignore-me.desktop"]
        }"#,
    )
    .unwrap();
    fs::write(
        sb.cfg.join("autostart/my-custom.desktop"),
        "[Desktop Entry]\nType=Application\nName=My Custom Helper\nExec=/bin/true\n",
    )
    .unwrap();
    fs::write(
        sb.cfg.join("autostart/ignore-me.desktop"),
        "[Desktop Entry]\nType=Application\nName=Ignored\nExec=/bin/true\n",
    )
    .unwrap();

    let st: Value = serde_json::from_slice(&sb.run(&["--status", "--json"]).stdout).unwrap();
    let ids: Vec<&str> = st["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert!(ids.contains(&"my-custom"));
    assert!(!ids.contains(&"other:ignore-me"));
    // Duplicate built-in id was rejected and reported in errors
    assert!(!st["user_catalog"]["errors"].as_array().unwrap().is_empty());

    // Agent read-only gate: without NFUA_STARTUP_SANDBOX, NFUA_AUTOMATION=1 blocks mutations
    let mut ro_cmd = Command::new(bin_path());
    ro_cmd
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &sb.home)
        .env("XDG_CONFIG_HOME", &sb.cfg)
        .env("XDG_DATA_HOME", &sb.data)
        .env("XDG_CACHE_HOME", &sb.cache)
        .env("XDG_RUNTIME_DIR", &sb.run_dir)
        .env("XDG_CURRENT_DESKTOP", "XFCE")
        .env("NFUA_AUTOMATION", "1")
        .env("NFUA_STARTUP_PROJECTS", &sb.projects)
        .env("NFUA_STARTUP_SYSROOT", &sb.sysroot)
        .args(["--set", "startmenu", "off"]);
    let ro_out = ro_cmd.output().unwrap();
    assert_ne!(ro_out.status.code(), Some(0));
}

#[test]
fn live_x11_interactive_toggle_and_save_on_xvfb() {
    // Strictly inside allowed :515..:519 slice!
    let disp = ":517";
    let sb = Sandbox::new("x11-live");

    let xvfb = Command::new("prlimit")
        .args([
            "--core=1:1",
            "Xvfb",
            disp,
            "-screen",
            "0",
            "2560x1600x24",
            "-nolisten",
            "tcp",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn Xvfb :517");

    struct Guard {
        xvfb: std::process::Child,
        app: Option<std::process::Child>,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(ref mut a) = self.app {
                let _ = a.kill();
                let _ = a.wait();
            }
            let _ = self.xvfb.kill();
            let _ = self.xvfb.wait();
        }
    }

    // Wait for Xvfb socket to accept connections
    let mut conn_opt = None;
    for _ in 0..40 {
        if let Ok((c, _)) = RustConnection::connect(Some(disp)) {
            conn_opt = Some(c);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let conn = conn_opt.expect("connect to Xvfb :517");

    let mut app_cmd = sb.cmd();
    nfua_common_rs::test_env::command_with_scale(&mut app_cmd, "2")
        .env("DISPLAY", disp)
        .arg("--standalone")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let app_child = app_cmd.spawn().expect("spawn nfua-startup-rs");

    let mut guard = Guard {
        xvfb,
        app: Some(app_child),
    };

    // Find mapped top-level window on :517
    let root = conn.setup().roots[0].root;
    let mut target_win: Option<(Window, i32, i32, u16, u16)> = None;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if let Ok(tree) = conn.query_tree(root).unwrap().reply() {
            for w in tree.children {
                if let (Ok(attr), Ok(geom)) = (
                    conn.get_window_attributes(w).unwrap().reply(),
                    conn.get_geometry(w).unwrap().reply(),
                ) {
                    if attr.map_state == x11rb::protocol::xproto::MapState::VIEWABLE
                        && geom.width >= 1000
                        && geom.height >= 700
                    {
                        target_win = Some((w, geom.x as i32, geom.y as i32, geom.width, geom.height));
                        break;
                    }
                }
            }
        }
        if target_win.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }

    let (_w, wx, wy, ww, wh) = target_win.expect("nfua-startup-rs window mapped on Xvfb :517");
    assert_eq!((ww, wh), (2160, 1400), "exact 200% HiDPI 1080x700 window size");

    let click = |cx: i32, cy: i32| {
        let _ = conn.xtest_fake_input(6, 0, 0, root, cx as i16, cy as i16, 0); // MotionNotify
        let _ = conn.flush();
        std::thread::sleep(Duration::from_millis(30));
        let _ = conn.xtest_fake_input(4, 1, 0, root, cx as i16, cy as i16, 0); // ButtonPress 1
        let _ = conn.flush();
        std::thread::sleep(Duration::from_millis(40));
        let _ = conn.xtest_fake_input(5, 1, 0, root, cx as i16, cy as i16, 0); // ButtonRelease 1
        let _ = conn.flush();
        std::thread::sleep(Duration::from_millis(80));
    };

    // Click first row toggle switch (startmenu):
    // Logical Y: Header(64) + ProfileBar(36) + FilterBar(36) + y_pad(4) + Head(34) + toggle_center(24) = 198 -> *2 = 396
    // Logical X: toggle center = 32 -> *2 = 64
    click(wx + 64, wy + 396);

    // Click "Save (1)" button in footer bar:
    // Footer center logical Y = 700 - 22 = 678 -> *2 = 1356
    // Right buttons from right edge (1080 - 12 = 1068): Close(~80), gap(8), Save&Apply(~104), gap(8), Save(1)(~80) -> center ~825 * 2 = 1650
    // Let's also verify via Ctrl+S or clicking Save! Let's click Save(1) at logical x=825 (1650 px)
    click(wx + 1650, wy + 1356);

    // Wait up to 2s for Hidden=true to appear on disk
    let sm_file = sb.cfg.join("autostart/nfua-startmenu.desktop");
    let mut saved = false;
    for _ in 0..30 {
        if fs::read_to_string(&sm_file)
            .map(|t| t.contains("Hidden=true"))
            .unwrap_or(false)
        {
            saved = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(saved, "real X11 click on toggle + Save button persisted Hidden=true to disk");

    // Click Close button (logical x = 1028 -> 2056 px, y = 678 -> 1356 px)
    click(wx + 2056, wy + 1356);

    // Verify clean exit + saved windows.json
    let mut exited = false;
    if let Some(ref mut child) = guard.app {
        for _ in 0..30 {
            if let Ok(Some(st)) = child.try_wait() {
                assert_eq!(st.code(), Some(0));
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    assert!(exited, "Close button cleanly exited the GUI process");
    assert!(
        sb.cfg.join("nfua/startup/windows.json").is_file(),
        "window geometry persisted to ~/.config/nfua/startup/windows.json"
    );
    let _ = Path::new(disp);
}
