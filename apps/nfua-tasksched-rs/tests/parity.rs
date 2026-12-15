//! End-to-end CLI, IPC, guard, and live X11 interactive parity tests for `nfua-tasksched-rs`.
//!
//! Safety & isolation:
//! - Every test creates a fresh temp dir with fake stand-in tools (`NFUA_TASKSCHED_BIN`).
//! - Never mutates real systemd timers, real crontabs, real HOME, or DISPLAY=:0.
//! - Uses hidden Xvfb on display `:431` (within `:430..:434`) with guaranteed Drop cleanup.

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_nfua-tasksched-rs");

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir().join(format!(
            "nfua-rust-lab-ts-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(c: Child) -> Self {
        Self(Some(c))
    }

    fn take(&mut self) -> Option<Child> {
        self.0.take()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            unsafe {
                libc::kill(c.id() as libc::pid_t, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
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

struct MockEnv {
    _tmp: TempDir,
    home: PathBuf,
    cfg: PathBuf,
    data: PathBuf,
    run_dir: PathBuf,
    bin_dir: PathBuf,
    unit_dir: PathBuf,
    etc_dir: PathBuf,
    xdg_dirs: PathBuf,
}

impl MockEnv {
    fn new(tag: &str) -> Self {
        let tmp = TempDir::new(tag);
        let base = tmp.path();
        let home = base.join("home");
        let cfg = home.join(".config");
        let data = home.join(".local").join("share");
        let run_dir = base.join("run");
        let bin_dir = base.join("bin");
        let unit_dir = cfg.join("systemd").join("user");
        let etc_dir = base.join("etc");
        let xdg_dirs = base.join("xdg");

        for d in [
            &home,
            &cfg,
            &data,
            &run_dir,
            &bin_dir,
            &unit_dir,
            &etc_dir.join("cron.d"),
            &xdg_dirs.join("autostart"),
            &cfg.join("autostart"),
            &cfg.join("nfua").join("shell"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let _ = fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700));
        fs::write(
            cfg.join("nfua").join("shell").join("theme.json"),
            r##"{"apps":"dark","shell":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(
            cfg.join("nfua").join("shell").join("fonts.json"),
            r#"{"smoothing":"off"}"#,
        )
        .unwrap();

        // Write mock user timers
        fs::write(
            unit_dir.join("backup-photos.timer"),
            "[Unit]\nDescription=Back up photos\n\n[Timer]\nOnCalendar=*-*-* 03:00:00\nPersistent=true\nRandomizedDelaySec=30min\n\n[Install]\nWantedBy=timers.target\n",
        )
        .unwrap();
        fs::write(
            unit_dir.join("backup-photos.service"),
            "[Unit]\nDescription=Back up photos\n\n[Service]\nType=oneshot\nExecStart=/usr/bin/true backup\n",
        )
        .unwrap();
        fs::write(
            unit_dir.join("nfua-task-water-plants.timer"),
            "# nfua-tasksched: created by Task Scheduler (nfua-tasksched); edit or delete it there.\n\
             # nfua-tasksched-task: {\"name\":\"Water plants\",\"description\":\"Morning reminder\",\"author\":\"tester\",\"created\":1790000000,\"triggers\":[{\"kind\":\"daily\",\"time\":\"07:15\"}],\"actions\":[{\"program\":\"/usr/bin/true\",\"arguments\":\"water\",\"start_in\":\"\"}],\"settings\":{\"persistent\":true,\"random_delay\":0,\"timeout\":3600,\"ac_power\":false},\"enabled\":true}\n\
             [Unit]\nDescription=Water plants\n\n[Timer]\nOnCalendar=*-*-* 07:15:00\nPersistent=true\nUnit=nfua-task-water-plants.service\n\n[Install]\nWantedBy=timers.target\n",
        )
        .unwrap();
        fs::write(
            unit_dir.join("nfua-task-water-plants.service"),
            "# nfua-tasksched: created by Task Scheduler (nfua-tasksched); edit or delete it there.\n\
             [Unit]\nDescription=Water plants\n\n[Service]\nType=oneshot\nExecStart=/usr/bin/true water\n",
        )
        .unwrap();

        // Mock /etc/crontab
        fs::write(
            etc_dir.join("crontab"),
            "SHELL=/bin/sh\n0 4 * * * root /usr/bin/true sysjob\n#nfua-task-disabled# 30 5 * * * root /usr/bin/true paused\n",
        )
        .unwrap();

        // Mock autostart desktop entry
        fs::write(
            cfg.join("autostart").join("demo-tray.desktop"),
            "[Desktop Entry]\nType=Application\nName=Demo Tray\nComment=Starts at log on\nExec=/usr/bin/true tray\n",
        )
        .unwrap();

        // Stand-in tools
        let ud_s = unit_dir.display().to_string();
        let systemctl_sh = format!(
            r#"#!/bin/sh
if [ "$1" = "--user" ]; then
  shift
  SCOPE="user"
else
  SCOPE="system"
fi
CMD="$1"
case "$CMD" in
  list-unit-files)
    if [ "$SCOPE" = "user" ]; then
      printf '[{{"unit_file":"backup-photos.timer","state":"enabled"}},{{"unit_file":"nfua-task-water-plants.timer","state":"enabled"}}]\n'
    else
      printf '[]\n'
    fi
    ;;
  list-timers)
    if [ "$SCOPE" = "user" ]; then
      printf '[{{"unit":"backup-photos.timer","next":1890000000000000,"last":1790000000000000}},{{"unit":"nfua-task-water-plants.timer","next":1890010000000000,"last":1790005000000000}}]\n'
    else
      printf '[]\n'
    fi
    ;;
  show)
    if [ "$SCOPE" = "user" ]; then
      for a in "$@"; do
        case "$a" in
          backup-photos.timer)
            printf 'Id=backup-photos.timer\nDescription=Back up photos\nUnitFileState=enabled\nActiveState=active\nLoadState=loaded\nFragmentPath={ud_s}/backup-photos.timer\nDropInPaths=\nUnit=backup-photos.service\nNextElapseUSecRealtime=@1890000000\nLastTriggerUSec=@1790000000\n\n'
            ;;
          backup-photos.service)
            printf 'Id=backup-photos.service\nDescription=Back up photos\nActiveState=inactive\nSubState=dead\nResult=success\nExecMainStatus=0\nExecMainCode=1\nExecMainStartTimestamp=@1790000000\nExecMainExitTimestamp=@1790000002\nFragmentPath={ud_s}/backup-photos.service\nDropInPaths=\nLoadState=loaded\n\n'
            ;;
          nfua-task-water-plants.timer)
            printf 'Id=nfua-task-water-plants.timer\nDescription=Water plants\nUnitFileState=enabled\nActiveState=active\nLoadState=loaded\nFragmentPath={ud_s}/nfua-task-water-plants.timer\nDropInPaths=\nUnit=nfua-task-water-plants.service\nNextElapseUSecRealtime=@1890010000\nLastTriggerUSec=@1790005000\n\n'
            ;;
          nfua-task-water-plants.service)
            printf 'Id=nfua-task-water-plants.service\nDescription=Water plants\nActiveState=inactive\nSubState=dead\nResult=success\nExecMainStatus=0\nExecMainCode=1\nExecMainStartTimestamp=@1790005000\nExecMainExitTimestamp=@1790005001\nFragmentPath={ud_s}/nfua-task-water-plants.service\nDropInPaths=\nLoadState=loaded\n\n'
            ;;
        esac
      done
    fi
    ;;
  *)
    exit 0
    ;;
esac
"#
        );
        Self::write_exec(&bin_dir.join("systemctl"), &systemctl_sh);
        Self::write_exec(&bin_dir.join("journalctl"), "#!/bin/sh\nexit 0\n");
        Self::write_exec(
            &bin_dir.join("crontab"),
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then printf '15 6 * * * /usr/bin/true usercron\\n'; fi\nexit 0\n",
        );
        Self::write_exec(&bin_dir.join("systemd-run"), "#!/bin/sh\nexit 0\n");
        Self::write_exec(&bin_dir.join("dpkg-query"), "#!/bin/sh\nexit 1\n");

        Self {
            _tmp: tmp,
            home,
            cfg,
            data,
            run_dir,
            bin_dir,
            unit_dir,
            etc_dir,
            xdg_dirs,
        }
    }

    fn write_exec(path: &Path, content: &str) {
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(BIN);
        c.env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.cfg)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_RUNTIME_DIR", &self.run_dir)
            .env("XDG_CONFIG_DIRS", &self.xdg_dirs)
            .env("NFUA_TASKSCHED_BIN", &self.bin_dir)
            .env("NFUA_TASKSCHED_UNIT_DIR", &self.unit_dir)
            .env("NFUA_TASKSCHED_ETC", &self.etc_dir)
            .env("NFUA_TASKSCHED_BUS", "off")
            .env("NFUA_HARNESS", "parity")
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}/no-bus", self.run_dir.display()),
            )
            .env("NFUA_SHELL_REGION", "en_US:en_US:12")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env_remove("SESSION_MANAGER")
            .env_remove("NFUA_TASKSCHED_READONLY");
        c
    }
}

fn ask_sock(sock: &Path, line: &str) -> Option<String> {
    let mut stream = UnixStream::connect(sock).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    stream.set_write_timeout(Some(Duration::from_secs(3))).ok()?;
    writeln!(stream, "{line}").ok()?;
    stream.flush().ok()?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    reader.read_line(&mut reply).ok()?;
    Some(reply.trim_end_matches(['\r', '\n']).to_string())
}

#[test]
fn cli_list_json_and_dry_run_and_hooks() {
    let env = MockEnv::new("cli");

    // 1. --list --json
    let out = env.cmd().args(["--list", "--json"]).output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["counts"]["Task Scheduler Library"], 1);
    assert_eq!(v["counts"]["User timers"], 1);
    assert_eq!(v["counts"]["Cron"], 3); // 1 user + 2 /etc/crontab (1 enabled + 1 disabled)
    assert_eq!(v["counts"]["At log on"], 1);
    let tasks = v["tasks"].as_array().unwrap();
    assert!(tasks.iter().any(|t| t["name"] == "Water plants" && t["owned"] == true));
    assert!(tasks.iter().any(|t| t["name"] == "backup-photos" && t["owned"] == false));
    assert!(tasks.iter().any(|t| t["folder"] == "Cron" && t["status"] == "Disabled"));

    // 2. --create ... --dry-run writes NOTHING
    let before: Vec<_> = fs::read_dir(&env.unit_dir).unwrap().flatten().collect();
    let dry = env
        .cmd()
        .args([
            "--create",
            "--name",
            "Nightly Check",
            "--program",
            "/usr/bin/true",
            "--trigger",
            "daily",
            "--time",
            "03:40",
            "--random-delay",
            "10min",
            "--timeout",
            "2h",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(dry.status.success(), "stderr: {}", String::from_utf8_lossy(&dry.stderr));
    let dry_s = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_s.contains("nfua-task-nightly-check.timer"));
    assert!(dry_s.contains("OnCalendar=*-*-* 03:40:00"));
    assert!(dry_s.contains("RandomizedDelaySec=10min"));
    assert!(dry_s.contains("TimeoutStartSec=2h"));
    let after: Vec<_> = fs::read_dir(&env.unit_dir).unwrap().flatten().collect();
    assert_eq!(before.len(), after.len(), "--dry-run must not write files");

    // 3. --status / --get / --set / --keys
    let st = env.cmd().arg("--status").output().unwrap();
    assert!(st.status.success());
    let st_v: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(st_v["running"], false);
    assert_eq!(st_v["visible"], false);
    assert_eq!(st_v["has_light"], true);
    assert_eq!(st_v["counts"]["Cron"], 3);

    let set_r = env.cmd().args(["--set", "theme=light", "actions_pane=false"]).output().unwrap();
    assert!(set_r.status.success());
    let get_t = env.cmd().args(["--get", "theme"]).output().unwrap();
    assert!(get_t.status.success());
    assert_eq!(String::from_utf8_lossy(&get_t.stdout).trim(), "\"light\"");

    let bad = env.cmd().args(["--set", "theme=neon"]).output().unwrap();
    assert_eq!(bad.status.code(), Some(1));

    let keys_j = env.cmd().args(["--keys", "--json"]).output().unwrap();
    assert!(keys_j.status.success());
    let kv: Value = serde_json::from_slice(&keys_j.stdout).unwrap();
    assert!(kv.get("theme").is_some());
    assert!(kv.get("actions_pane").is_some());
    assert!(kv.get("refresh").is_some());

    // 4. --embed-into fails cleanly without X11 display
    let emb = env
        .cmd()
        .env_remove("DISPLAY")
        .args(["--embed-into", "12345"])
        .output()
        .unwrap();
    assert_eq!(emb.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&emb.stderr).contains("cannot embed"));
}

#[test]
fn live_x11_window_ipc_and_input_on_hidden_xvfb() {
    let env = MockEnv::new("x11");
    let disp = ":432";
    let sock = env.run_dir.join("ts-live-test.sock");
    let x11_sock = PathBuf::from(format!("/tmp/.X11-unix/X{}", &disp[1..]));
    let _ = fs::remove_file(&x11_sock);

    let _xvfb = ChildGuard::new(
        Command::new("prlimit")
            .args(["--core=1:1", "Xvfb", disp, "-screen", "0", "2560x1600x24", "-nolisten", "tcp"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb"),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while !x11_sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(x11_sock.exists(), "Xvfb {disp} did not start");

    let mut app_cmd = env.cmd();
    nfua_common_rs::test_env::command_with_scale(&mut app_cmd, "2")
        .env("DISPLAY", disp)
        .env("NFUA_TASKSCHED_SERVER", &sock)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut app_guard = ChildGuard::new(app_cmd.spawn().expect("spawn nfua-tasksched-rs"));

    // Wait for socket server to come up
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut ping_ok = false;
    while Instant::now() < deadline {
        if let Some(r) = ask_sock(&sock, "PING") {
            if r == "OK" || r == "PONG" {
                ping_ok = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(ping_ok, "nfua-tasksched-rs IPC socket did not respond");

    // 1. STATUS while running
    let st_raw = ask_sock(&sock, "STATUS").expect("STATUS reply");
    let st: Value = serde_json::from_str(&st_raw).unwrap();
    assert_eq!(st["running"], true);
    assert_eq!(st["visible"], true);
    assert_eq!(st["actions_pane"], true);

    // 2. SELECT task via IPC
    let sel = ask_sock(&sock, "SELECT\tbackup-photos").expect("SELECT reply");
    assert_eq!(sel, "OK user:backup-photos.timer");

    let st2: Value = serde_json::from_str(&ask_sock(&sock, "STATUS").unwrap()).unwrap();
    assert_eq!(st2["folder"], "User timers");
    assert_eq!(st2["selected"], "user:backup-photos.timer");

    // 3. Live SET/GET via IPC
    assert_eq!(ask_sock(&sock, "SET actions_pane false").as_deref(), Some("OK false"));
    let st3: Value = serde_json::from_str(&ask_sock(&sock, "STATUS").unwrap()).unwrap();
    assert_eq!(st3["actions_pane"], false);
    assert_eq!(ask_sock(&sock, "SET actions_pane true").as_deref(), Some("OK true"));

    // 4. DO refresh increments scans
    let scans_before = st3["scans"].as_u64().unwrap();
    assert_eq!(ask_sock(&sock, "DO refresh").as_deref(), Some("OK"));
    let st4: Value = serde_json::from_str(&ask_sock(&sock, "STATUS").unwrap()).unwrap();
    assert!(st4["scans"].as_u64().unwrap() > scans_before);

    // 5. Real X11 pointer click on Console Tree ("Cron") & Details tab ("Triggers") via XTEST
    {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt;
        use x11rb::protocol::xtest::ConnectionExt as XTestExt;
        use x11rb::rust_connection::RustConnection;
        let (conn, _sn) = RustConnection::connect(Some(disp)).expect("connect Xvfb :431");
        // Find our mapped window geometry so clicks land directly on "Cron" tree row
        let root = conn.setup().roots[0].root;
        let tree = conn.query_tree(root).unwrap().reply().unwrap();
        let mut target_geom = None;
        for &w in &tree.children {
            if let Ok(attr) = conn.get_window_attributes(w).unwrap().reply() {
                if attr.map_state == x11rb::protocol::xproto::MapState::VIEWABLE {
                    if let Ok(g) = conn.get_geometry(w).unwrap().reply() {
                        if g.width >= 800 && g.height >= 400 {
                            target_geom = Some((g.x as i32, g.y as i32));
                            break;
                        }
                    }
                }
            }
        }
        let (wx, wy) = target_geom.expect("found mapped nfua-tasksched-rs window");
        // At 200% scale: Header Row 1 = 104px, Row 2 = 92px -> filter chips at y = 122..178 (center 150).
        // Chips (pad_x=32, gap=12): All(112), My Tasks(176), System Timers(240), Cron(128 at x=596..724).
        let click_x = (wx + 660) as i16;
        let click_y = (wy + 150) as i16;
        conn.xtest_fake_input(6, 0, 0, root, click_x, click_y, 0).unwrap(); // MotionNotify
        conn.xtest_fake_input(4, 1, 0, root, click_x, click_y, 0).unwrap(); // ButtonPress 1
        conn.xtest_fake_input(5, 1, 0, root, click_x, click_y, 0).unwrap(); // ButtonRelease 1
        conn.flush().unwrap();
        std::thread::sleep(Duration::from_millis(120));
    }

    let st5: Value = serde_json::from_str(&ask_sock(&sock, "STATUS").unwrap()).unwrap();
    assert_eq!(st5["folder"], "Cron", "Real X11 click must switch to Cron folder");

    // 6. Clean QUIT via IPC
    assert_eq!(ask_sock(&sock, "QUIT").as_deref(), Some("OK"));
    let exit = app_guard.take().unwrap().wait().expect("wait app");
    assert!(exit.success(), "app should exit 0 after QUIT");
}
