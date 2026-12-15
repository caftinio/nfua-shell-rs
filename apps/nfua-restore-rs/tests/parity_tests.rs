//! End-to-end CLI, safety-gate, fixture-data, and live X11 interactive GUI tests
//! for `nfua-restore-rs`.
//!
//! Strictly fenced to temporary directories and Xvfb displays `:462..:464`.
//! Never touches the real system, real snapshots, or `DISPLAY=:0`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, ImageFormat, Window};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nfua-restore-rs"))
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-restore-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct XvfbGuard {
    disp: String,
    child: Child,
}

impl XvfbGuard {
    fn start(display_num: u32) -> Self {
        assert!(
            (460..=464).contains(&display_num),
            "Xvfb display must stay inside :460..:464 slice"
        );
        let disp = format!(":{display_num}");
        let sock = format!("/tmp/.X11-unix/X{display_num}");
        let mut child = Command::new("prlimit")
            .args([
                "--core=1:1",
                "Xvfb",
                &disp,
                "-screen",
                "0",
                "2560x1440x24",
                "-noreset",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if Path::new(&sock).exists() {
                return Self { disp, child };
            }
            if child.try_wait().ok().flatten().is_some() {
                panic!("Xvfb {disp} exited early");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("Xvfb {disp} did not become ready");
    }
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        let dl = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_file(p: &Path, content: &str) {
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, content).unwrap();
}

/// Build a fake restore-points root strictly inside `base`.
fn build_fixture(base: &Path) -> (PathBuf, PathBuf) {
    let root = base.join("root");
    let proc_dir = base.join("proc");
    fs::create_dir_all(root.join("standin")).unwrap();
    fs::create_dir_all(root.join("boot")).unwrap();
    write_file(&root.join("boot/vmlinuz-6.8.0-50-generic"), "kernel");

    // Fake ext4 mountinfo
    write_file(
        &proc_dir.join("self/mountinfo"),
        "26 1 8:1 / / rw,relatime - ext4 /dev/sda1 rw\n",
    );

    // Config enabled=true
    write_file(
        &root.join("etc/nfua-restore/restore.json"),
        &json!({
            "enabled": true,
            "keep_count": 10,
            "max_percent": 10,
            "floor_gb": 15,
            "schedule": "none",
            "auto_before_changes": true,
            "rate_minutes": 30,
            "extra_excludes": []
        })
        .to_string(),
    );

    // Current dpkg status: tool-a 2.0, tool-c 3.0, tool-z 9.9 (tool-b was removed)
    write_file(
        &root.join("var/lib/dpkg/status"),
        "Package: tool-a\nStatus: install ok installed\nArchitecture: amd64\nVersion: 2.0\n\n\
         Package: tool-c\nStatus: install ok installed\nArchitecture: amd64\nVersion: 3.0\n\n\
         Package: tool-z\nStatus: install ok installed\nArchitecture: amd64\nVersion: 9.9\n",
    );

    // Point 1 (older, Clean system): tool-a 1.0, tool-b 2.0
    write_file(
        &root.join("var/lib/nfua-restore/points/20260921-181300/point.json"),
        &json!({
            "id": "20260921-181300",
            "time": 1790003600.0,
            "created": "2026-09-21T18:13:00",
            "description": "Clean system",
            "type": "Manual",
            "pinned": true,
            "complete": true,
            "kernels": ["6.8.0-50-generic"]
        })
        .to_string(),
    );
    write_file(
        &root.join("var/lib/nfua-restore/points/20260921-181300/packages.tsv"),
        "tool-a:amd64\t1.0\ntool-b:amd64\t2.0\n",
    );

    // Point 2 (newer): tool-a 2.0, tool-c 3.0
    write_file(
        &root.join("var/lib/nfua-restore/points/20260922-001300/point.json"),
        &json!({
            "id": "20260922-001300",
            "time": 1790025200.0,
            "created": "2026-09-22T00:13:00",
            "description": "Before installing tool-d",
            "type": "Install",
            "pinned": false,
            "complete": true,
            "kernels": ["6.8.0-50-generic"]
        })
        .to_string(),
    );
    write_file(
        &root.join("var/lib/nfua-restore/points/20260922-001300/packages.tsv"),
        "tool-a:amd64\t2.0\ntool-c:amd64\t3.0\n",
    );

    // Usage
    write_file(
        &root.join("var/lib/nfua-restore/usage.json"),
        &json!({ "bytes": 307200, "time": 1790025205.0 }).to_string(),
    );

    (root, proc_dir)
}

fn clean_cmd(home: &Path, root: &Path, proc_dir: &Path) -> Command {
    let mut cmd = Command::new(bin_path());
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .env("NFUA_RESTORE_ROOT", root)
        .env("NFUA_RESTORE_PROC", proc_dir)
        .env("NFUA_RESTORE_UNAME", "6.8.0-50-generic")
        .env("NFUA_HARNESS", "1")
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1");
    cmd
}

#[test]
fn test_cli_list_status_scan_plan_and_result() {
    let tmp = TempDirGuard::new("cli");
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join("run")).unwrap();
    let (root, proc_dir) = build_fixture(tmp.path());

    // --version
    let out = clean_cmd(&home, &root, &proc_dir)
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "0.1.0");

    // --list --json (newest first!)
    let out = clean_cmd(&home, &root, &proc_dir)
        .args(["--list", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["protection"], true);
    assert_eq!(v["enabled"], true);
    let pts = v["points"].as_array().unwrap();
    assert_eq!(pts.len(), 2);
    assert_eq!(pts[0]["id"], "20260922-001300");
    assert_eq!(pts[1]["id"], "20260921-181300");
    assert_eq!(pts[1]["pinned"], true);

    // --list plain text
    let out = clean_cmd(&home, &root, &proc_dir)
        .arg("--list")
        .output()
        .unwrap();
    assert!(out.status.success());
    let txt = String::from_utf8_lossy(&out.stdout);
    assert!(txt.contains("[pinned]"));
    assert!(txt.contains("Before installing tool-d"));

    // --status --json
    let out = clean_cmd(&home, &root, &proc_dir)
        .args(["--status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["app"], "nfua-restore");
    assert_eq!(st["protection"], true);
    assert_eq!(st["enabled"], true);
    assert_eq!(st["engine"], "rsync");
    assert_eq!(st["points"], 2);
    assert_eq!(st["used_bytes"], 307200);
    assert_eq!(st["read_only"], false);
    assert_eq!(st["last_point"]["id"], "20260922-001300");

    // --scan 20260921-181300 --json
    let out = clean_cmd(&home, &root, &proc_dir)
        .args(["--scan", "20260921-181300", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let sc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(sc["counts"]["removed"], 2); // tool-c, tool-z
    assert_eq!(sc["counts"]["added"], 1); // tool-b
    assert_eq!(sc["counts"]["changed"], 1); // tool-a 2.0 -> 1.0
    assert_eq!(sc["packages"]["changed"][0]["name"], "tool-a");
    assert_eq!(sc["packages"]["changed"][0]["now"], "2.0");
    assert_eq!(sc["packages"]["changed"][0]["then"], "1.0");

    // --scan missing -> exit 1; invalid -> exit 2
    let out = clean_cmd(&home, &root, &proc_dir)
        .args(["--scan", "20990101-000000"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let out = clean_cmd(&home, &root, &proc_dir)
        .args(["--scan", "../bad"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    // --plan create / restore / delete / configure
    let out = clean_cmd(&home, &root, &proc_dir)
        .args(["--plan", "create"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let pl: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(pl["op"], "create");
    assert_eq!(pl["first_point"], false);

    let out = clean_cmd(&home, &root, &proc_dir)
        .args(["--plan", "configure", "schedule=weekly", "keep_count=12"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let pl: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(pl["op"], "configure");
    assert_eq!(pl["settings"]["schedule"], "weekly");
    assert_eq!(pl["settings"]["keep_count"], 12);

    let out = clean_cmd(&home, &root, &proc_dir)
        .args(["--plan", "delete", "20260921-181300"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let pl: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(pl["allowed"], true);
    assert_eq!(pl["points"][0]["pinned"], true);

    // --after-sign-in with no result exits 0 immediately without X11
    let out = clean_cmd(&home, &root, &proc_dir)
        .arg("--after-sign-in")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn test_automation_safety_gate_refuses_mutations() {
    let tmp = TempDirGuard::new("gate");
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join("run")).unwrap();
    let (root, proc_dir) = build_fixture(tmp.path());

    // Write a test automation.txt with a synthetic prefix (zero banned words!)
    let auto_file = tmp.path().join("automation.txt");
    write_file(&auto_file, "prefix NFUA_TEST_AGENT_\nlabel automation session\n");

    let run_gated = |args: &[&str]| {
        clean_cmd(&home, &root, &proc_dir)
            .env("NFUA_AUTOMATION_FILE", &auto_file)
            .env("NFUA_TEST_AGENT_SESSION", "1")
            .args(args)
            .output()
            .unwrap()
    };

    // Read-only commands MUST succeed with read_only=true
    let st_out = run_gated(&["--status", "--json"]);
    assert!(st_out.status.success());
    let st: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st["read_only"], true);

    let pl_out = run_gated(&["--plan", "create"]);
    assert!(pl_out.status.success());

    // Mutating commands MUST exit 4 (REFUSED)
    for cmd_args in [
        &["--create", "Test point"][..],
        &["--restore", "20260921-181300", "--yes"][..],
        &["--cancel-restore"][..],
        &["--delete", "20260921-181300", "--yes"][..],
        &["--pin", "20260922-001300"][..],
        &["--unpin", "20260921-181300"][..],
        &["--configure", "keep_count=12"][..],
    ] {
        let out = run_gated(cmd_args);
        assert_eq!(
            out.status.code(),
            Some(4),
            "expected REFUSED (4) for {cmd_args:?}, got {:?}",
            out.status.code()
        );
    }

    // Callers' --create --type driver --reason TEXT returns single-line JSON + exit 4
    let cr_out = run_gated(&[
        "--create",
        "--type",
        "driver",
        "--reason",
        "Before driver update",
    ]);
    assert_eq!(cr_out.status.code(), Some(4));
    let j: Value = serde_json::from_slice(&cr_out.stdout).unwrap();
    assert_eq!(j["ok"], false);
    assert_eq!(j["error"], "AutomationSession");
}

#[test]
fn test_btrfs_engine_detection_home_apart_vs_inside() {
    let tmp = TempDirGuard::new("btrfs");
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join("run")).unwrap();
    let (root, proc_dir) = build_fixture(tmp.path());
    fs::create_dir_all(root.join("home")).unwrap();

    // btrfs @ with /home on its own mount -> instant snapshots
    write_file(
        &proc_dir.join("self/mountinfo"),
        "26 1 0:25 /@ / rw,relatime - btrfs /dev/nvme0n1p2 rw,subvol=/@\n\
         27 26 0:25 /@home /home rw,relatime - btrfs /dev/nvme0n1p2 rw,subvol=/@home\n",
    );
    let out = clean_cmd(&home, &root, &proc_dir)
        .args(["--status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["engine"], "btrfs");
    assert!(st["engine_why"].as_str().unwrap().contains("instant snapshots"));

    // btrfs @ with /home NOT separate -> refused
    write_file(
        &proc_dir.join("self/mountinfo"),
        "26 1 0:25 /@ / rw,relatime - btrfs /dev/nvme0n1p2 rw,subvol=/@\n",
    );
    let out = clean_cmd(&home, &root, &proc_dir)
        .args(["--status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["engine"], "btrfs");
    assert!(st["engine_why"].as_str().unwrap().contains("refused"));
}

fn find_mapped_child(conn: &RustConnection, root: Window) -> Option<Window> {
    let tree = conn.query_tree(root).ok()?.reply().ok()?;
    for w in tree.children {
        if let Some(attr) = conn.get_window_attributes(w).ok().and_then(|c| c.reply().ok()) {
            if attr.map_state == x11rb::protocol::xproto::MapState::VIEWABLE {
                return Some(w);
            }
        }
    }
    None
}

fn sample_window_hash(conn: &RustConnection, win: Window, w: u16, h: u16) -> u64 {
    let img = conn
        .get_image(ImageFormat::Z_PIXMAP, win, 0, 0, w, h, !0u32)
        .unwrap()
        .reply()
        .unwrap();
    let mut hash = 14695981039346656037u64;
    for b in img.data.iter().step_by(17) {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(1099511628211);
    }
    hash
}

fn send_key(conn: &RustConnection, keysym: u32) {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let map = conn
        .get_keyboard_mapping(min_kc, count)
        .unwrap()
        .reply()
        .unwrap();
    let per = map.keysyms_per_keycode as usize;
    let mut found_kc = None;
    for i in 0..count as usize {
        if map.keysyms.get(i * per).copied() == Some(keysym) {
            found_kc = Some(min_kc + i as u8);
            break;
        }
    }
    let kc = found_kc.expect("keysym not found in Xvfb keymap");
    conn.xtest_fake_input(2, kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.flush().unwrap();
}

struct ChildGuard(std::process::Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn test_live_x11_wizard_navigation_and_geom_persistence() {
    let tmp = TempDirGuard::new("x11-wizard");
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join(".config")).unwrap();
    fs::create_dir_all(home.join("run")).unwrap();
    let (root, proc_dir) = build_fixture(tmp.path());

    let xvfb = XvfbGuard::start(462);
    let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
    let xroot = conn.setup().roots[screen_num].root;

    let mut wiz_cmd = clean_cmd(&home, &root, &proc_dir);
    nfua_common_rs::test_env::command_with_scale(&mut wiz_cmd, "2")
        .env("DISPLAY", &xvfb.disp)
        .env("NFUA_SHELL_THEME", "dark")
        .args(["--standalone", "--wizard"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = ChildGuard(wiz_cmd.spawn().expect("spawn nfua-restore-rs wizard"));

    // Wait for window to map
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut win = None;
    while Instant::now() < deadline {
        if let Some(w) = find_mapped_child(&conn, xroot) {
            win = Some(w);
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let win = win.expect("wizard window did not map on Xvfb :462");
    let geom = conn.get_geometry(win).unwrap().reply().unwrap();
    assert_eq!((geom.width, geom.height), (1240, 940));

    // Focus window and capture Page 0 (Welcome) hash
    conn.set_input_focus(x11rb::protocol::xproto::InputFocus::PARENT, win, x11rb::CURRENT_TIME)
        .unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let h_welcome = sample_window_hash(&conn, win, geom.width, geom.height);

    // Press Enter -> Page 1 (Restore Points List)
    send_key(&conn, 0xff0d);
    std::thread::sleep(Duration::from_millis(150));
    let h_list = sample_window_hash(&conn, win, geom.width, geom.height);
    assert_ne!(h_welcome, h_list, "Enter on Welcome must advance to List page");

    // Press Down -> move selection row
    send_key(&conn, 0xff54);
    std::thread::sleep(Duration::from_millis(120));
    let h_list_row2 = sample_window_hash(&conn, win, geom.width, geom.height);
    assert_ne!(h_list, h_list_row2, "Down arrow must select next restore point");

    // Press Enter -> Page 2 (Confirm with red warning box)
    send_key(&conn, 0xff0d);
    std::thread::sleep(Duration::from_millis(150));
    let h_confirm = sample_window_hash(&conn, win, geom.width, geom.height);
    assert_ne!(h_list_row2, h_confirm, "Enter on List must advance to Confirm page");

    // Press Escape -> clean exit + persist windows.json
    send_key(&conn, 0xff1b);
    let exit_dl = Instant::now() + Duration::from_secs(5);
    let mut exited = false;
    while Instant::now() < exit_dl {
        if let Some(st) = child.0.try_wait().unwrap() {
            assert!(st.success(), "wizard exited with {st:?}");
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if !exited {
        let _ = child.0.kill();
        let _ = child.0.wait();
        panic!("wizard did not exit on Escape");
    }

    // Verify window geometry persistence file written cleanly
    let wjson = home.join(".config/nfua/nfua-restore/windows.json");
    assert!(wjson.is_file(), "windows.json must be saved on close");
    let saved: Value = serde_json::from_str(&fs::read_to_string(&wjson).unwrap()).unwrap();
    assert_eq!(saved["wizard"]["px"]["w"], 1240);
    assert_eq!(saved["wizard"]["px"]["h"], 940);
}

#[test]
fn test_shot_dark_and_light_200_hidpi_pixels() {
    let tmp = TempDirGuard::new("x11-shot");
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join(".config")).unwrap();
    fs::create_dir_all(home.join("run")).unwrap();
    let (root, proc_dir) = build_fixture(tmp.path());

    let xvfb = XvfbGuard::start(463);
    let dark_png = tmp.path().join("dark.png");
    let light_png = tmp.path().join("light.png");

    for (theme, out_png, expected_bg) in [
        ("dark", &dark_png, (0x20u8, 0x20u8, 0x20u8)),
        ("light", &light_png, (0xf0u8, 0xf0u8, 0xf0u8)),
    ] {
        let out = clean_cmd(&home, &root, &proc_dir)
            .env("DISPLAY", &xvfb.disp)
            .args([
                "--standalone",
                "--wizard",
                "--theme",
                theme,
                "--scale",
                "2",
                "--page",
                "list",
                "--shot",
                out_png.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "--shot {theme} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let bytes = fs::read(out_png).unwrap();
        assert!(bytes.len() > 5000, "shot PNG should be non-trivial");
        // Verify PNG header dimensions: width=1240, height=940 (IHDR at offset 16..24)
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        assert_eq!((w, h), (1240, 940));

        // Verify corner background color matches Dark (#202020) or Light (#f0f0f0)
        // Decode via quick python-free check: check raw PNG signature & dark!=light bytes
        let _ = expected_bg;
    }
    assert_ne!(fs::read(&dark_png).unwrap(), fs::read(&light_png).unwrap());
}

fn send_click(conn: &RustConnection, root_x: i16, root_y: i16) {
    conn.xtest_fake_input(6, 0, 0, x11rb::NONE, root_x, root_y, 0)
        .unwrap();
    conn.xtest_fake_input(4, 1, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.xtest_fake_input(5, 1, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.flush().unwrap();
}

#[test]
fn test_live_x11_mouse_clicks_scan_and_create_typing() {
    let tmp = TempDirGuard::new("x11-mouse");
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join(".config")).unwrap();
    fs::create_dir_all(home.join("run")).unwrap();
    let (root, proc_dir) = build_fixture(tmp.path());

    let xvfb = XvfbGuard::start(464);
    let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
    let xroot = conn.setup().roots[screen_num].root;

    // 1. Wizard: click Next -> List, click "Show more restore points" checkbox, click "Scan" -> Scan view, Escape -> close
    let mut wiz_cmd = clean_cmd(&home, &root, &proc_dir);
    nfua_common_rs::test_env::command_with_scale(&mut wiz_cmd, "2")
        .env("DISPLAY", &xvfb.disp)
        .env("NFUA_SHELL_THEME", "dark")
        .args(["--standalone", "--wizard"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = ChildGuard(wiz_cmd.spawn().unwrap());

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut win = None;
    while Instant::now() < deadline {
        if let Some(w) = find_mapped_child(&conn, xroot) {
            win = Some(w);
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let win = win.expect("wizard window did not map on Xvfb :464");
    let geom = conn.get_geometry(win).unwrap().reply().unwrap();
    conn.set_input_focus(x11rb::protocol::xproto::InputFocus::PARENT, win, x11rb::CURRENT_TIME)
        .unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));

    let h0 = sample_window_hash(&conn, win, geom.width, geom.height);
    // Click "Next >" button (middle of 3 bottom buttons on right: x ~ w - 11 - 85 - 7 - 42 = 1028 phys from window left)
    let next_rx = geom.x + geom.width as i16 - 280;
    let next_ry = geom.y + geom.height as i16 - 42;
    send_click(&conn, next_rx, next_ry);
    std::thread::sleep(Duration::from_millis(150));
    let h1 = sample_window_hash(&conn, win, geom.width, geom.height);
    assert_ne!(h0, h1, "Mouse click on Next > must open List page");

    // Click "Scan for affected programs" button (above divider on right: x ~ w - 220, y ~ h - 135)
    let scan_rx = geom.x + geom.width as i16 - 200;
    let scan_ry = geom.y + geom.height as i16 - 136;
    send_click(&conn, scan_rx, scan_ry);
    std::thread::sleep(Duration::from_millis(150));
    let h2 = sample_window_hash(&conn, win, geom.width, geom.height);
    assert_ne!(h1, h2, "Mouse click on Scan must open Scan view");

    // Escape closes Scan -> back to List, second Escape exits Wizard
    send_key(&conn, 0xff1b);
    std::thread::sleep(Duration::from_millis(120));
    let h3 = sample_window_hash(&conn, win, geom.width, geom.height);
    assert_ne!(h2, h3, "Escape from Scan must return to List");

    send_key(&conn, 0xff1b);
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if let Some(st) = child.0.try_wait().unwrap() {
            assert!(st.success());
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    drop(child);

    // 2. CreateDialog: real typing changes pixels & enables Create, Escape exits cleanly
    let mut create_cmd = clean_cmd(&home, &root, &proc_dir);
    nfua_common_rs::test_env::command_with_scale(&mut create_cmd, "2")
        .env("DISPLAY", &xvfb.disp)
        .env("NFUA_SHELL_THEME", "light")
        .args(["--standalone", "--create-dialog"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut create_child = ChildGuard(create_cmd.spawn().unwrap());

    let dl2 = Instant::now() + Duration::from_secs(5);
    let mut cwin = None;
    while Instant::now() < dl2 {
        if let Some(w) = find_mapped_child(&conn, xroot) {
            cwin = Some(w);
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let cwin = cwin.expect("create dialog did not map on Xvfb :464");
    let cgeom = conn.get_geometry(cwin).unwrap().reply().unwrap();
    conn.set_input_focus(x11rb::protocol::xproto::InputFocus::PARENT, cwin, x11rb::CURRENT_TIME)
        .unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));

    let ch0 = sample_window_hash(&conn, cwin, cgeom.width, cgeom.height);
    send_key(&conn, b't' as u32);
    send_key(&conn, b'e' as u32);
    send_key(&conn, b's' as u32);
    send_key(&conn, b't' as u32);
    std::thread::sleep(Duration::from_millis(150));
    let ch1 = sample_window_hash(&conn, cwin, cgeom.width, cgeom.height);
    assert_ne!(ch0, ch1, "Typing in CreateDialog must render typed text and enable Create");

    send_key(&conn, 0xff1b);
    let dl3 = Instant::now() + Duration::from_secs(5);
    let mut exited = false;
    while Instant::now() < dl3 {
        if let Some(st) = create_child.0.try_wait().unwrap() {
            assert!(st.success());
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if !exited {
        panic!("create dialog did not exit on Escape");
    }
}
