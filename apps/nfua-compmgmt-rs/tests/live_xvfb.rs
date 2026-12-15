//! End-to-end CLI, live private-Xvfb (`:440..:444`) interactive X11, and XEmbed snap-in hosting tests.

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::paths;
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nfua-compmgmt-rs"))
}

struct XvfbGuard {
    child: Child,
    disp: String,
}

impl XvfbGuard {
    fn start() -> Option<Self> {
        // Strictly within assigned display slice :440..:444
        for d in 440..=444 {
            if !Path::new(&format!("/tmp/.X{d}-lock")).exists()
                && !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
            {
                if let Ok(mut ch) = Command::new("Xvfb")
                    .args([&format!(":{d}"), "-screen", "0", "2400x1600x24", "-noreset"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    let dl = Instant::now() + Duration::from_secs(3);
                    let mut ok = false;
                    while Instant::now() < dl {
                        if Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                            ok = true;
                            break;
                        }
                        if ch.try_wait().ok().flatten().is_some() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    if ok {
                        return Some(Self {
                            child: ch,
                            disp: format!(":{d}"),
                        });
                    }
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
            }
        }
        None
    }
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        let pid = self.child.id() as libc::pid_t;
        // SAFETY: Killing only our own spawned Xvfb by exact PID.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        let _ = self.child.wait();
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn wait_exit(&mut self, secs: u64) -> bool {
        let Some(ref mut ch) = self.0 else {
            return true;
        };
        let dl = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < dl {
            if ch.try_wait().ok().flatten().is_some() {
                self.0 = None;
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut ch) = self.0.take() {
            let pid = ch.id() as libc::pid_t;
            // SAFETY: Reaping only our own test child process by exact PID.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let _ = ch.wait();
        }
    }
}

fn mk_sandbox(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let tmp = env::temp_dir().join(format!(
        "nfua-rust-lab-compmgmt-{tag}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    let home = tmp.join("home");
    let run_dir = tmp.join("run");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&run_dir).unwrap();
    fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)).unwrap();
    (tmp, home, run_dir)
}

#[test]
fn test_cli_contracts_and_exit_codes() {
    let (tmp, home, run_dir) = mk_sandbox("cli");
    let bin = bin_path();

    let run = |args: &[&str]| {
        Command::new(&bin)
            .args(args)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("NFUA_COMPMGMT_APPS", tmp.join("noapps"))
            .env("NFUA_COMPMGMT_BIN", tmp.join("nobin"))
            .output()
            .expect("run cli")
    };

    let h = run(&["--help"]);
    assert_eq!(h.status.code(), Some(0));
    let hout = String::from_utf8_lossy(&h.stdout);
    assert!(hout.contains("compmgmt") && hout.contains("--status") && hout.contains("--standalone"));

    let lt = run(&["--list"]);
    assert_eq!(lt.status.code(), Some(0));
    let lout = String::from_utf8_lossy(&lt.stdout);
    assert!(lout.contains("Computer Management (Local)"));
    assert!(lout.contains("System Information"));
    assert!(!lout.contains("WMI Control") && !lout.contains("not available on this PC"));

    let lj = run(&["--list", "--json"]);
    assert_eq!(lj.status.code(), Some(0));
    let parsed: Value = serde_json::from_slice(&lj.stdout).unwrap();
    let nodes = parsed["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 18);
    assert!(nodes.iter().all(|n| n["kind"] != "absent" && n["state"] != "absent"));

    let kj = run(&["--keys", "--json"]);
    assert_eq!(kj.status.code(), Some(0));
    let kv: Value = serde_json::from_slice(&kj.stdout).unwrap();
    assert!(kv["theme"].is_object());
    assert!(kv["actions_pane"].is_object());
    assert!(kv["refresh"]["action"] == true);

    assert_eq!(run(&["--list", "--bad"]).status.code(), Some(2));
    assert_eq!(run(&["--unknown-opt"]).status.code(), Some(2));
    assert_eq!(run(&["nosuchsnapin"]).status.code(), Some(2));
    assert_eq!(run(&["devmgmt", "services"]).status.code(), Some(2));

    let st = run(&["--status"]);
    assert_eq!(st.status.code(), Some(0));
    let stj: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(stj["running"], false);
    assert_eq!(stj["visible"], false);
    assert_eq!(stj["settings"]["actions_pane"], true);

    assert_eq!(run(&["--set", "actions_pane=false"]).status.code(), Some(0));
    let g = run(&["--get", "actions_pane"]);
    assert_eq!(g.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&g.stdout).trim(), "false");

    assert_eq!(run(&["--set", "theme=purple"]).status.code(), Some(1));
    assert_eq!(run(&["--get", "nokey"]).status.code(), Some(1));
    assert_eq!(run(&["--quit"]).status.code(), Some(0));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_live_xvfb_gui_ipc_x11_input_and_embed_host() {
    let Some(xvfb) = XvfbGuard::start() else {
        return;
    };
    let (tmp, home, run_dir) = mk_sandbox("gui");
    let bin = bin_path();

    // Fixture for Local Users and Groups
    let users_fx = tmp.join("users.json");
    fs::write(
        &users_fx,
        serde_json::to_string(&json!({
            "login_defs": {"UID_MIN": 1000, "UID_MAX": 60000},
            "passwd": [
                "root:x:0:0:root:/root:/bin/bash",
                "alice:x:1000:1000:Alice Example,,,:/home/alice:/bin/bash",
                "bob:x:1001:1001:Bob Example,,,:/home/bob:/bin/bash"
            ],
            "group": [
                "root:x:0:",
                "sudo:x:27:alice",
                "alice:x:1000:",
                "bob:x:1001:"
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    // Stand-in embeddable Services snap-in verifying full XEmbed stdin/stdout line protocol
    let apps_dir = tmp.join("apps");
    let svc_dir = apps_dir.join("nfua-services");
    fs::create_dir_all(&svc_dir).unwrap();
    let trigger_log = tmp.join("triggered.log");
    fs::write(
        svc_dir.join("run.py"),
        format!(
            r#"#!/usr/bin/python3
# embed.parse(sys.argv) / embed.attach(win, spec)
import json, os, sys
log_path = {log:?}
assert os.environ.get("CLAUDE_SAFETY_TEST") == "keep_me", "automation gate env stripped!"
print("EMBED " + json.dumps({{"wid": 0, "pane": True, "toolbar": True, "tree": False}}), flush=True)
for raw in sys.stdin:
    line = raw.strip()
    if line.startswith("@MENUS"):
        print("MENUS " + json.dumps([
            {{"title": "&File", "items": [{{"id": 1, "text": "Export List...", "on": True}}, {{"id": 2, "text": "E&xit", "on": True}}]}},
            {{"title": "&Action", "items": [{{"id": 10, "text": "Re&fresh", "on": True}}, {{"id": 11, "text": "P&roperties", "on": False}}]}},
            {{"title": "&View", "items": [{{"id": 20, "text": "Detail", "on": True}}]}},
            {{"title": "&Help", "items": [{{"id": 30, "text": "About Services", "on": True}}]}}
        ]), flush=True)
    elif line.startswith("@TOOLBAR"):
        print("TOOLBAR " + json.dumps([
            {{"id": 10, "text": "Refresh", "std": "refresh", "on": True}},
            {{"id": 40, "text": "Scan for changes", "on": True}}
        ]), flush=True)
    elif line.startswith("@TRIGGER "):
        with open(log_path, "a") as f:
            f.write(line + "\n")
        print("R OK", flush=True)
    elif line == "STATE":
        print("R " + json.dumps({{"ok": True}}), flush=True)
    elif line == "@QUIT":
        print("R OK", flush=True)
        break
    else:
        print("R OK", flush=True)
"#,
            log = trigger_log.to_string_lossy().as_ref()
        ),
    )
    .unwrap();

    let sock = run_dir.join(format!("nfua-compmgmt-{}.sock", paths::real_uid()));

    let mut proc_cmd = Command::new(&bin);
    nfua_common_rs::test_env::command_with_scale(&mut proc_cmd, "2")
        .env("DISPLAY", &xvfb.disp)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_RUNTIME_DIR", &run_dir)
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .env("NFUA_SHELL_THEME", "dark")
        .env("NFUA_COMPMGMT_APPS", &apps_dir)
        .env("NFUA_COMPMGMT_BIN", tmp.join("nobin"))
        .env("NFUA_COMPMGMT_USERS_FIXTURE", &users_fx)
        .env("CLAUDE_SAFETY_TEST", "keep_me")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let proc = proc_cmd.spawn().expect("spawn nfua-compmgmt-rs");
    let mut guard = ChildGuard(Some(proc));

    let dl = Instant::now() + Duration::from_secs(8);
    let mut up = false;
    while Instant::now() < dl {
        if matches!(
            ipc::ask(&sock, "PING", Duration::from_millis(300)),
            AskResult::Reply(ref r) if r == "OK"
        ) {
            up = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(up, "nfua-compmgmt-rs did not answer PING on private Xvfb");

    let ask_json = |cmd: &str| -> Value {
        match ipc::ask(&sock, cmd, Duration::from_secs(3)) {
            AskResult::Reply(r) => {
                let body = r.strip_prefix("OK ").unwrap_or(&r);
                serde_json::from_str(body).expect("json reply")
            }
            other => panic!("{cmd} failed: {other:?}"),
        }
    };

    let st = ask_json("STATUS");
    assert_eq!(st["node"], "compmgmt");
    assert_eq!(st["visible"], true);
    assert_eq!(st["theme"], "dark");
    assert_eq!(
        st["page_rows"],
        json!(["systemtools", "storage", "servicesapps"])
    );

    // Navigate to Local Users and Groups > Users
    assert_eq!(
        ipc::ask(&sock, "NODE\tlusrmgr/users", Duration::from_secs(2)),
        AskResult::Reply("OK".to_string())
    );
    let st_u = ask_json("STATUS");
    assert_eq!(st_u["node"], "lusrmgr/users");
    assert_eq!(st_u["status_text"], "3 accounts (2 people), read-only");
    assert_eq!(
        ipc::ask(&sock, "PAGEROW\talice", Duration::from_secs(2)),
        AskResult::Reply("OK".to_string())
    );
    assert_eq!(ask_json("STATUS")["enabled"]["properties"], true);

    // Navigate to Performance
    assert_eq!(
        ipc::ask(&sock, "NODE\tperfmon", Duration::from_secs(2)),
        AskResult::Reply("OK".to_string())
    );
    let st_p = ask_json("STATUS");
    assert_eq!(st_p["node"], "perfmon");
    assert!(st_p["perf"]["total"].as_u64().unwrap_or(0) > 0);
    assert_eq!(st_p["enabled"]["back"], true);

    // Real X11 Back button click via XTest
    let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
    let root = conn.setup().roots[screen_num].root;
    let tree_reply = conn.query_tree(root).unwrap().reply().unwrap();
    if let Some(&win) = tree_reply.children.last() {
        let geom = conn.get_geometry(win).unwrap().reply().unwrap();
        let back_x = geom.x + 30;
        let back_y = geom.y + 72;
        let _ = xtest::fake_input(&conn, 6, 0, 0, root, back_x, back_y, 0);
        let _ = xtest::fake_input(&conn, 4, 1, 0, root, back_x, back_y, 0);
        let _ = xtest::fake_input(&conn, 5, 1, 0, root, back_x, back_y, 0);
        let _ = conn.flush();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            ask_json("STATUS")["node"],
            "lusrmgr/users",
            "Clicking Back toolbar button via X11 must navigate back"
        );
    }

    // Navigate to hosted Services snap-in & verify full embed protocol + merged menus + CLAUDE* safety gate
    assert_eq!(
        ipc::ask(&sock, "NODE\tservices", Duration::from_secs(2)),
        AskResult::Reply("OK".to_string())
    );
    let ready_dl = Instant::now() + Duration::from_secs(5);
    let mut svc_ready = false;
    while Instant::now() < ready_dl {
        let s = ask_json("STATUS");
        if s["hosted"]["services"]["state"] == "ready"
            && !s["snap_toolbar"].as_array().unwrap().is_empty()
        {
            svc_ready = true;
            assert_eq!(s["hosted"]["services"]["pane"], true);
            assert_eq!(
                s["actions_pane_visible"], false,
                "Our Actions pane hides when hosted app draws its own"
            );
            assert_eq!(s["snap_toolbar"], json!(["Scan for changes"]));
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(svc_ready, "Stand-in Services snap-in did not reach ready state");

    let file_menu = ask_json("MENU\tFile");
    let file_texts: Vec<&str> = file_menu
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["text"].as_str())
        .collect();
    assert!(file_texts.contains(&"Export List..."));
    assert_eq!(
        file_texts.iter().filter(|&&t| t == "Exit").count(),
        1,
        "Hosted Exit must be skipped so our Exit appears once"
    );

    assert_eq!(
        ipc::ask(&sock, "ACT\trefresh", Duration::from_secs(2)),
        AskResult::Reply("OK".to_string())
    );
    std::thread::sleep(Duration::from_millis(120));
    let log_txt = fs::read_to_string(&trigger_log).unwrap_or_default();
    assert!(
        log_txt.contains("@TRIGGER 10"),
        "Refresh must forward @TRIGGER 10 to hosted snap-in (got: {log_txt:?})"
    );

    // Live theme switch Dark -> Light via CLI `--set theme=light` against running daemon
    let set_cli = Command::new(&bin)
        .args(["--set", "theme=light"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_RUNTIME_DIR", &run_dir)
        .output()
        .expect("cli --set theme=light");
    assert_eq!(set_cli.status.code(), Some(0));
    assert_eq!(ask_json("STATUS")["theme"], "light");

    // Clean QUIT stops both host and embedded child cleanly
    assert_eq!(
        ipc::ask(&sock, "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".to_string())
    );
    assert!(
        guard.wait_exit(4),
        "nfua-compmgmt-rs did not exit cleanly on QUIT"
    );
    let _ = fs::remove_dir_all(&tmp);
}
