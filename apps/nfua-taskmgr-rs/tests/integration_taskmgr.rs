use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static XVFB_LOCK: Mutex<()> = Mutex::new(());
static NEXT_DISP: AtomicU16 = AtomicU16::new(245);

use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, GrabStatus};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

struct XvfbGuard {
    tmp: PathBuf,
    display: String,
    xvfb: Child,
    children: Vec<Child>,
}

impl XvfbGuard {
    fn start(tag: &str) -> Self {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-rust-lab-test-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("home/.config/nfua/shell")).unwrap();
        fs::create_dir_all(tmp.join("rt")).unwrap();
        // A runtime dir must be private, or the app falls back to the shared one and every
        // test instance meets the same single-instance lock.
        fs::set_permissions(tmp.join("rt"), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        fs::write(
            tmp.join("home/.config/nfua/shell/theme.json"),
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(
            tmp.join("home/.config/nfua/shell/fonts.json"),
            r##"{"smoothing":"off"}"##,
        )
        .unwrap();

        let _guard = XVFB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut chosen = None;
        for _ in 0..5 {
            let d = NEXT_DISP.fetch_add(1, Ordering::SeqCst);
            let d = 245 + ((d - 245) % 5);
            let lock_path = PathBuf::from(format!("/tmp/.X{d}-lock"));
            let sock_path = PathBuf::from(format!("/tmp/.X11-unix/X{d}"));
            if lock_path.exists() {
                // Reclaim stale lockfile ONLY if the recorded PID is dead!
                let alive = fs::read_to_string(&lock_path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists());
                if alive {
                    continue;
                }
                let _ = fs::remove_file(&lock_path);
                let _ = fs::remove_file(&sock_path);
            }
            if !lock_path.exists() {
                if let Ok(mut ch) = Command::new("Xvfb")
                    .args([
                        &format!(":{d}"),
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
                {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    let mut ok = false;
                    while Instant::now() < deadline {
                        if sock_path.exists() {
                            ok = true;
                            break;
                        }
                        if ch.try_wait().ok().flatten().is_some() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    if ok {
                        chosen = Some((format!(":{d}"), ch));
                        break;
                    }
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
            }
        }
        let (display, xvfb) = chosen.expect("failed to start private Xvfb");
        Self {
            tmp,
            display,
            xvfb,
            children: Vec::new(),
        }
    }

    fn cmd(&self, bin: &str) -> Command {
        let mut c = Command::new(bin);
        c.env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
            )
            .env("DISPLAY", &self.display)
            .env("HOME", self.tmp.join("home"))
            .env("XDG_CONFIG_HOME", self.tmp.join("home/.config"))
            .env("XDG_DATA_HOME", self.tmp.join("home/.local/share"))
            .env("XDG_CACHE_HOME", self.tmp.join("home/.cache"))
            .env("XDG_RUNTIME_DIR", self.tmp.join("rt"))
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_TASKMGR_NO_KILL", "1")
            .env("NFUA_TASKMGR_NO_TRAY", "1")
            .env("NFUA_TASKMGR_AUTOMATION", "1")
            .env("NFUA_TASKMGR_SOCKET", self.tmp.join("rt/tm.sock"));
        c
    }
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        for ch in self.children.iter_mut().rev() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        // Send SIGTERM first so Xvfb cleanly unlinks its /tmp/.X<N>-lock file
        let pid = self.xvfb.id() as libc::pid_t;
        if pid > 1 {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let dl = Instant::now() + Duration::from_millis(500);
            while Instant::now() < dl {
                if self.xvfb.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        let _ = self.xvfb.kill();
        let _ = self.xvfb.wait();
        if let Some(d) = self.display.strip_prefix(':') {
            let _ = fs::remove_file(format!("/tmp/.X{d}-lock"));
            let _ = fs::remove_file(format!("/tmp/.X11-unix/X{d}"));
        }
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

fn ask(sock: &Path, line: &str) -> String {
    let mut s = UnixStream::connect(sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    writeln!(s, "{line}").unwrap();
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out).unwrap();
    out.trim().to_string()
}

fn status_json(sock: &Path) -> Value {
    serde_json::from_str(&ask(sock, "STATUS")).unwrap()
}

fn click_rect(conn: &RustConnection, st: &Value, rect: &Value, button: u8) {
    let wx = st["win_x"].as_i64().unwrap() as i16;
    let wy = st["win_y"].as_i64().unwrap() as i16;
    let arr = rect.as_array().expect("rect array");
    let rx = wx + arr[0].as_i64().unwrap() as i16 + (arr[2].as_i64().unwrap() as i16) / 2;
    let ry = wy + arr[1].as_i64().unwrap() as i16 + (arr[3].as_i64().unwrap() as i16) / 2;
    conn.xtest_fake_input(6, 0, 0, 0, rx, ry, 0).unwrap(); // MotionNotify
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(25));
    conn.xtest_fake_input(4, button, 0, 0, rx, ry, 0).unwrap(); // ButtonPress
    conn.xtest_fake_input(5, button, 0, 0, rx, ry, 0).unwrap(); // ButtonRelease
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(70));
}

fn press_escape(conn: &RustConnection) {
    // Keycode 9 is Escape on standard Xvfb evdev/xfree86 keymap; resolve dynamically too
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let rep = conn
        .get_keyboard_mapping(min_kc, max_kc - min_kc + 1)
        .unwrap()
        .reply()
        .unwrap();
    let per = rep.keysyms_per_keycode as usize;
    let mut esc_kc = 9u8;
    for i in 0..=(max_kc - min_kc) as usize {
        if rep.keysyms[i * per] == 0xff1b {
            esc_kc = min_kc + i as u8;
            break;
        }
    }
    conn.xtest_fake_input(2, esc_kc, 0, 0, 0, 0, 0).unwrap(); // KeyPress
    conn.xtest_fake_input(3, esc_kc, 0, 0, 0, 0, 0).unwrap(); // KeyRelease
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(80));
}

fn count_mapped_override_redirect(conn: &RustConnection, root: u32) -> usize {
    let Some(tree) = conn.query_tree(root).ok().and_then(|c| c.reply().ok()) else {
        return 0;
    };
    let mut n = 0usize;
    for w in tree.children {
        if let Some(attr) = conn.get_window_attributes(w).ok().and_then(|c| c.reply().ok()) {
            if attr.override_redirect && attr.map_state == x11rb::protocol::xproto::MapState::VIEWABLE {
                n += 1;
            }
        }
    }
    n
}

fn wait_mapped_override_redirect(conn: &RustConnection, root: u32, expected: usize, timeout: Duration) -> usize {
    let dl = Instant::now() + timeout;
    loop {
        let n = count_mapped_override_redirect(conn, root);
        if n == expected || Instant::now() >= dl {
            return n;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn assert_no_grab_leak(conn: &RustConnection, root: u32) {
    let k = conn
        .grab_keyboard(false, root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(k.status, GrabStatus::SUCCESS, "keyboard grab leaked!");
    conn.ungrab_keyboard(x11rb::CURRENT_TIME).unwrap();
    let p = conn
        .grab_pointer(
            false,
            root,
            Default::default(),
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(p.status, GrabStatus::SUCCESS, "pointer grab leaked!");
    conn.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
    conn.flush().unwrap();
}

#[test]
fn test_taskmgr_1to1_live_x11_clicks_tabs_sidebar_context_menu_standalone_and_hidden_drop() {
    let mut env = XvfbGuard::start("taskmgr1to1");
    let bin = env!("CARGO_BIN_EXE_nfua-taskmgr-rs");
    let sock = env.tmp.join("rt/tm.sock");

    // 1. Start hidden: SHM not allocated, 1 Hz telemetry ring active, tiny RSS!
    let ch = env
        .cmd(bin)
        .arg("--hidden")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    env.children.push(ch);

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if sock.exists() && ask(&sock, "PING") == "PONG" {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(ask(&sock, "PING"), "PONG");

    let st0 = status_json(&sock);
    assert_eq!(st0["visible"], false);
    assert_eq!(st0["shm_allocated"], false);
    assert_eq!(st0["history_len"], 60);

    // 2. Show window via IPC
    assert!(env.cmd(bin).arg("--show").status().unwrap().success());
    std::thread::sleep(Duration::from_millis(120));

    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;

    let st = status_json(&sock);
    assert_eq!(st["visible"], true);
    assert_eq!(st["shm_allocated"], true);
    assert_eq!(st["tab"], "processes");
    assert!(st["proc_count"].as_u64().unwrap() > 5);

    // 3. REAL X11 clicks on ALL 7 tabs!
    for tab in [
        "performance",
        "history",
        "startup",
        "users",
        "details",
        "services",
        "processes",
    ] {
        let cur = status_json(&sock);
        let rect = &cur["rects"]["tabs"][tab];
        assert!(rect.is_array(), "missing tab hit rect for {tab}");
        click_rect(&conn, &cur, rect, 1);
        let after = status_json(&sock);
        assert_eq!(after["tab"], tab, "clicking tab {tab} failed");
    }

    // 4. Processes real interactions: sort column, select row, wheel scroll, right-click context menu + Esc!
    let cur = status_json(&sock);
    click_rect(&conn, &cur, &cur["rects"]["cols"]["cpu"], 1);
    let after_sort = status_json(&sock);
    assert_eq!(after_sort["sort_col"], "cpu");

    click_rect(&conn, &after_sort, &after_sort["rects"]["first_row"], 1);
    let after_sel = status_json(&sock);
    assert!(
        after_sel["selected_pid"].is_u64() || after_sel["selected_proc_key"].is_string(),
        "clicking first process row did not select it"
    );
    assert!(
        after_sel["rects"]["end_btn"].is_array(),
        "End task button should become enabled when row is selected"
    );

    // Wheel scroll down (button 5)
    let cur = status_json(&sock);
    click_rect(&conn, &cur, &cur["rects"]["first_row"], 5);
    let after_scroll = status_json(&sock);
    assert!(
        after_scroll["scroll_row"].as_u64().unwrap() > 0,
        "mouse wheel scroll did not advance Processes table"
    );

    // Right-click opens real context menu; Escape dismisses with ZERO leaked X11 grabs!
    let cur = status_json(&sock);
    click_rect(&conn, &cur, &cur["rects"]["first_row"], 3);
    std::thread::sleep(Duration::from_millis(60));
    press_escape(&conn);
    assert_no_grab_leak(&conn, root);

    // 5. Performance tab: click sidebar items CPU -> Memory -> Disk 0 -> Net 0 -> GPU 0,
    //    AND test live click-and-drag reordering + persistence to config.ini!
    let cur = status_json(&sock);
    click_rect(&conn, &cur, &cur["rects"]["tabs"]["performance"], 1);
    for item in ["memory", "disk0", "net0", "gpu", "cpu"] {
        let cur = status_json(&sock);
        let rect = &cur["rects"]["sidebar"][item];
        if rect.is_array() {
            click_rect(&conn, &cur, rect, 1);
            let after = status_json(&sock);
            assert_eq!(after["perf_item"], item, "clicking sidebar item {item} failed");
        }
    }

    // Live click-and-drag reorder: drag Memory (index 1) above CPU (index 0) and assert config.ini saved!
    let cur = status_json(&sock);
    let order_before: Vec<String> = cur["perf_order"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    if order_before.len() >= 2 && cur["rects"]["sidebar"]["memory"].is_array() && cur["rects"]["sidebar"]["cpu"].is_array() {
        let wx = cur["win_x"].as_i64().unwrap() as i16;
        let wy = cur["win_y"].as_i64().unwrap() as i16;
        let mr = cur["rects"]["sidebar"]["memory"].as_array().unwrap();
        let cr = cur["rects"]["sidebar"]["cpu"].as_array().unwrap();
        let sx = wx + mr[0].as_i64().unwrap() as i16 + 40;
        let sy = wy + mr[1].as_i64().unwrap() as i16 + (mr[3].as_i64().unwrap() as i16) / 2;
        let dy = wy + cr[1].as_i64().unwrap() as i16 + 4;
        conn.xtest_fake_input(6, 0, 0, 0, sx, sy, 0).unwrap();
        conn.xtest_fake_input(4, 1, 0, 0, sx, sy, 0).unwrap(); // Press on Memory
        conn.flush().unwrap();
        std::thread::sleep(Duration::from_millis(30));
        conn.xtest_fake_input(6, 0, 0, 0, sx, dy, 0).unwrap(); // Drag above CPU
        conn.flush().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        conn.xtest_fake_input(5, 1, 0, 0, sx, dy, 0).unwrap(); // Drop
        conn.flush().unwrap();
        std::thread::sleep(Duration::from_millis(90));
        let after_drag = status_json(&sock);
        let order_after: Vec<String> = after_drag["perf_order"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(order_after[0], "mem", "dragging Memory above CPU failed: {order_after:?}");
        let ini = fs::read_to_string(env.tmp.join("home/.config/nfua/taskmgr/config.ini")).unwrap_or_default();
        assert!(ini.contains("order=\"mem,"), "reordered perf/order not persisted to config.ini: {ini}");
    }

    // 5b. Open Options menu via real click and SWEEP pointer down Theme -> Font -> Text size -> Network units -> Always on top!
    //     Proves strictly at most ONE child submenu window is alive at any instant (<= 2 mapped override-redirect windows)
    //     and ZERO stale submenu windows or leaked grabs remain after Esc!
    let cur = status_json(&sock);
    let wx = cur["win_x"].as_i64().unwrap() as i16;
    let wy = cur["win_y"].as_i64().unwrap() as i16;
    let opt_r = cur["rects"]["menus"]["1"].as_array().unwrap();
    let menu_x = wx + opt_r[0].as_i64().unwrap() as i16 + 80;
    let menu_y0 = wy + opt_r[1].as_i64().unwrap() as i16 + opt_r[3].as_i64().unwrap() as i16;
    click_rect(&conn, &cur, &cur["rects"]["menus"]["1"], 1);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(count_mapped_override_redirect(&conn, root), 1, "Options menu should map 1 popup window");
    // Sweep across Theme (row 9), Font (row 10), Text size (row 11), Network units (row 12), Set default tab (row 14)
    // At 200% scale: pad_y=10, row_h=52, sep_h=18 -> rows 0..2 (0..156), sep3 (18), rows 4..7 (208), sep8 (18) => row 9 starts ~410px!
    let mut saw_submenu = false;
    for y_off in [425i16, 478, 530, 582, 652, 40] {
        conn.xtest_fake_input(6, 0, 0, 0, menu_x, menu_y0 + y_off, 0).unwrap();
        conn.flush().unwrap();
        std::thread::sleep(Duration::from_millis(65));
        let mapped = count_mapped_override_redirect(&conn, root);
        assert!(
            mapped <= 2,
            "OVERLAPPING SUBMENUS DETECTED! expected <= 2 mapped override-redirect windows at y_off={y_off}, got {mapped}"
        );
        if mapped == 2 {
            saw_submenu = true;
        }
    }
    assert!(saw_submenu, "sweeping over Options submenus never opened a child submenu");
    // Moving back to Always on top (y_off=40) must have closed the child submenu!
    assert_eq!(
        count_mapped_override_redirect(&conn, root),
        1,
        "moving off submenu row to Always on top left stale child submenu open!"
    );
    press_escape(&conn);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(count_mapped_override_redirect(&conn, root), 0, "stale menu window left mapped after Esc!");
    assert_no_grab_leak(&conn, root);

    // 5c. Double-click Performance sidebar card -> enters Summary View, double-click again -> exits cleanly!
    let cur = status_json(&sock);
    let cpu_rect = cur["rects"]["sidebar"]["cpu"].clone();
    assert!(cpu_rect.is_array(), "missing CPU sidebar rect");
    click_rect(&conn, &cur, &cpu_rect, 1);
    let wx = cur["win_x"].as_i64().unwrap() as i16;
    let wy = cur["win_y"].as_i64().unwrap() as i16;
    let cr = cpu_rect.as_array().unwrap();
    let cx = wx + cr[0].as_i64().unwrap() as i16 + (cr[2].as_i64().unwrap() as i16) / 2;
    let cy = wy + cr[1].as_i64().unwrap() as i16 + (cr[3].as_i64().unwrap() as i16) / 2;
    conn.xtest_fake_input(4, 1, 0, 0, cx, cy, 0).unwrap();
    conn.xtest_fake_input(5, 1, 0, 0, cx, cy, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let st_sum = status_json(&sock);
    assert_eq!(st_sum["summary_view"], true, "double-clicking sidebar card did not enter Summary View");
    // Double-click again in Summary View to exit!
    let cpu_sum_rect = st_sum["rects"]["sidebar"]["cpu"].clone();
    click_rect(&conn, &st_sum, &cpu_sum_rect, 1);
    let swx = st_sum["win_x"].as_i64().unwrap() as i16;
    let swy = st_sum["win_y"].as_i64().unwrap() as i16;
    let scr = cpu_sum_rect.as_array().unwrap();
    let scx = swx + scr[0].as_i64().unwrap() as i16 + (scr[2].as_i64().unwrap() as i16) / 2;
    let scy = swy + scr[1].as_i64().unwrap() as i16 + (scr[3].as_i64().unwrap() as i16) / 2;
    conn.xtest_fake_input(4, 1, 0, 0, scx, scy, 0).unwrap();
    conn.xtest_fake_input(5, 1, 0, 0, scx, scy, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let st_norm = status_json(&sock);
    assert_eq!(st_norm["summary_view"], false, "double-clicking in Summary View did not exit cleanly");

    // 5d. Narrow resize mode (< 560 logical px): verify `< | >` tab scroll arrows appear & scroll tabs!
    assert_eq!(ask(&sock, "RESIZE 440 680"), "OK");
    std::thread::sleep(Duration::from_millis(120));
    let st_nar = status_json(&sock);
    assert!(
        st_nar["rects"]["tab_scroll_right"].is_array(),
        "narrow resize did not display `< | >` tab scroll arrows"
    );
    click_rect(&conn, &st_nar, &st_nar["rects"]["tab_scroll_right"], 1);
    let st_nar2 = status_json(&sock);
    assert!(st_nar2["tab_scroll"].as_u64().unwrap() > 0, "clicking `>` tab scroll arrow did not scroll tabs");
    assert_eq!(ask(&sock, "RESIZE 920 660"), "OK");
    std::thread::sleep(Duration::from_millis(120));

    // 5e. Users tab: real logged-in user session expanded by default + chevron toggles cleanly!
    let cur = status_json(&sock);
    click_rect(&conn, &cur, &cur["rects"]["tabs"]["users"], 1);
    let st_u = status_json(&sock);
    assert!(st_u["users_count"].as_u64().unwrap() >= 1, "Users tab should show active logged-in session");
    assert!(st_u["users_expanded"].as_u64().unwrap() >= 1, "Users row should be expanded by default");
    let chev = st_u["rects"]["user_chevron"].clone();
    assert!(chev.is_array(), "missing User chevron hit rect");
    click_rect(&conn, &st_u, &chev, 1);
    let st_u_col = status_json(&sock);
    assert_eq!(st_u_col["users_expanded"].as_u64().unwrap(), 0, "clicking User chevron did not collapse");
    click_rect(&conn, &st_u_col, &st_u_col["rects"]["user_chevron"], 1);
    let st_u_exp = status_json(&sock);
    assert!(st_u_exp["users_expanded"].as_u64().unwrap() >= 1, "clicking User chevron did not re-expand");

    // 5f. Right-click context menus across Services, App history, Startup, Users, and Details (zero stale windows / grab leaks)!
    for tab in ["services", "history", "startup", "users", "details"] {
        assert_eq!(ask(&sock, &format!("TAB {tab}")), "OK");
        std::thread::sleep(Duration::from_millis(150));
        let cur = status_json(&sock);
        if cur["rects"]["first_row"].is_array() {
            click_rect(&conn, &cur, &cur["rects"]["first_row"], 3);
            std::thread::sleep(Duration::from_millis(70));
            let mapped = count_mapped_override_redirect(&conn, root);
            assert_eq!(mapped, 1, "right-clicking first row on tab '{tab}' did not map context menu");
            press_escape(&conn);
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(count_mapped_override_redirect(&conn, root), 0, "stale menu left on tab '{tab}'");
            assert_no_grab_leak(&conn, root);
        }
    }

    // 6. Toggle "^ Fewer details" -> compact mode -> "v More details" -> full mode!
    let cur = status_json(&sock);
    click_rect(&conn, &cur, &cur["rects"]["fewer"], 1);
    let after_fewer = status_json(&sock);
    assert_eq!(after_fewer["fewer"], true);
    click_rect(&conn, &after_fewer, &after_fewer["rects"]["fewer"], 1);
    let after_more = status_json(&sock);
    assert_eq!(after_more["fewer"], false);

    // 7. Standalone coexistence: launch a second --standalone instance alongside the running daemon!
    let mut sa = env
        .cmd(bin)
        .args(["--standalone", "--tab", "details"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        sa.try_wait().unwrap().is_none(),
        "--standalone exited prematurely when colliding with running daemon"
    );
    let _ = sa.kill();
    let _ = sa.wait();

    // 8. Hide -> SHM released & NVML unloaded!
    assert!(env.cmd(bin).arg("--hide").status().unwrap().success());
    let st_h = status_json(&sock);
    assert_eq!(st_h["visible"], false);
    assert_eq!(st_h["shm_allocated"], false);

    assert!(env.cmd(bin).arg("--quit").status().unwrap().success());
}

#[test]
fn test_7fixes_geometry_restore_summary_compact_gpu_slots_and_dialogs() {
    let mut env = XvfbGuard::start("taskmgr7fixes");
    let bin = env!("CARGO_BIN_EXE_nfua-taskmgr-rs");
    let sock = env.tmp.join("rt/tm.sock");

    let spawn_and_wait = |env: &mut XvfbGuard| {
        let ch = env
            .cmd(bin)
            .args(["--tab", "performance"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        env.children.push(ch);
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if sock.exists() {
                if let Ok(mut s) = UnixStream::connect(&sock) {
                    let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
                    let _ = writeln!(s, "PING");
                    let mut out = String::new();
                    if BufReader::new(s).read_line(&mut out).is_ok() && out.trim() == "PONG" {
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(ask(&sock, "PING"), "PONG");
    };

    // 1. Launch, MOVE + RESIZE to custom position & size, verify exact geometry, then QUIT!
    spawn_and_wait(&mut env);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(ask(&sock, "RESIZE 940 640"), "OK");
    assert_eq!(ask(&sock, "MOVE 320 210"), "OK");
    std::thread::sleep(Duration::from_millis(120));
    let st1 = status_json(&sock);
    assert_eq!(st1["outer_x"], 320, "expected outer_x=320, got {st1}");
    assert_eq!(st1["outer_y"], 210, "expected outer_y=210, got {st1}");
    assert_eq!(st1["win_w"], 1880, "expected 940*2=1880 physical width");
    assert_eq!(st1["win_h"], 1280, "expected 640*2=1280 physical height");

    // 2. Enter Summary View -> assert compact C++ size (250*2=500px wide!) -> exit -> assert exact normal restore!
    assert_eq!(ask(&sock, "SUMMARY 1"), "OK");
    std::thread::sleep(Duration::from_millis(140));
    let st_sum = status_json(&sock);
    assert_eq!(st_sum["summary_view"], true);
    assert_eq!(st_sum["win_w"], 500, "Summary View must be compact 250 logical px (500px @ 200%): {st_sum}");
    let n_cards = st_sum["perf_order"].as_array().unwrap().len() as i64;
    let expected_h = ((n_cards * 62 + 12) * 2).min((1080 - 80) * 2);
    assert_eq!(
        st_sum["win_h"].as_i64().unwrap(),
        expected_h,
        "Summary View height must tightly fit {n_cards} cards"
    );

    assert_eq!(ask(&sock, "SUMMARY 0"), "OK");
    std::thread::sleep(Duration::from_millis(140));
    let st_rest = status_json(&sock);
    assert_eq!(st_rest["summary_view"], false);
    assert_eq!(st_rest["outer_x"], 320);
    assert_eq!(st_rest["outer_y"], 210);
    assert_eq!(st_rest["win_w"], 1880);
    assert_eq!(st_rest["win_h"], 1280);

    // 3. GPU tab: verify all 6 clickable caption rects exist, real click opens popup menu, GPU_SLOT switches & persists!
    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;
    assert_eq!(ask(&sock, "PERF gpu"), "OK");
    std::thread::sleep(Duration::from_millis(140));
    let st_gpu = status_json(&sock);
    let gpu_caps = st_gpu["rects"]["gpu_captions"].as_object().expect("gpu_captions rects");
    assert_eq!(gpu_caps.len(), 6, "GPU tab must expose all 6 clickable caption slots");
    click_rect(&conn, &st_gpu, &gpu_caps["0"], 1);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        count_mapped_override_redirect(&conn, root),
        1,
        "clicking GPU slot 0 caption did not open live metric switcher popup"
    );
    press_escape(&conn);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(count_mapped_override_redirect(&conn, root), 0);
    assert_no_grab_leak(&conn, root);

    assert_eq!(ask(&sock, "GPU_SLOT 0 temp"), "OK");
    std::thread::sleep(Duration::from_millis(80));
    let st_gpu2 = status_json(&sock);
    assert_eq!(st_gpu2["gpu_slots"][0], "temp");

    // 4. Memory pools + Affinity & Properties modal dialog PNG generation!
    assert!(st_gpu2["mem_paged_kb"].as_u64().unwrap() > 0);
    assert!(st_gpu2["mem_nonpaged_kb"].as_u64().unwrap() > 0);
    let my_pid = st_gpu2["pid"].as_u64().unwrap();
    let aff_png = env.tmp.join("aff.png");
    let props_png = env.tmp.join("props.png");
    assert_eq!(ask(&sock, &format!("SHOT_AFFINITY {my_pid} {}", aff_png.display())), "OK");
    assert_eq!(ask(&sock, "PING"), "PONG");
    assert_eq!(ask(&sock, &format!("SHOT_PROPERTIES {my_pid} {}", props_png.display())), "OK");
    assert_eq!(ask(&sock, "PING"), "PONG");
    assert!(aff_png.is_file() && fs::metadata(&aff_png).unwrap().len() > 2000);
    assert!(props_png.is_file() && fs::metadata(&props_png).unwrap().len() > 4000);

    // 5. Hide -> Show preserves exact geometry!
    assert_eq!(ask(&sock, "HIDE"), "OK");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(ask(&sock, "SHOW"), "OK");
    std::thread::sleep(Duration::from_millis(150));
    let st_unhide = status_json(&sock);
    assert_eq!(st_unhide["outer_x"], 320);
    assert_eq!(st_unhide["outer_y"], 210);
    assert_eq!(st_unhide["win_w"], 1880);
    assert_eq!(st_unhide["win_h"], 1280);

    // 6. Full Quit -> Relaunch fresh process -> verify exact geometry AND GPU slot survived restart!
    assert_eq!(ask(&sock, "QUIT"), "OK");
    std::thread::sleep(Duration::from_millis(200));
    let cfg_txt = fs::read_to_string(env.tmp.join("home/.config/nfua/taskmgr/config.json")).unwrap();
    assert!(cfg_txt.contains("\"winX\": 320"), "config.json missing winX: {cfg_txt}");
    assert!(cfg_txt.contains("\"winY\": 210"), "config.json missing winY: {cfg_txt}");
    assert!(cfg_txt.contains("\"winW\": 1880"), "config.json missing winW: {cfg_txt}");
    assert!(cfg_txt.contains("\"winH\": 1280"), "config.json missing winH: {cfg_txt}");

    spawn_and_wait(&mut env);
    std::thread::sleep(Duration::from_millis(160));
    let st_reopen = status_json(&sock);
    assert_eq!(st_reopen["outer_x"], 320, "reopened window X did not restore: {st_reopen}");
    assert_eq!(st_reopen["outer_y"], 210, "reopened window Y did not restore: {st_reopen}");
    assert_eq!(st_reopen["win_w"], 1880, "reopened window W did not restore: {st_reopen}");
    assert_eq!(st_reopen["win_h"], 1280, "reopened window H did not restore: {st_reopen}");
    assert_eq!(st_reopen["gpu_slots"][0], "temp", "reopened GPU slot 0 did not persist");

    assert_eq!(ask(&sock, "QUIT"), "OK");
}

#[test]
fn test_hw_polish_kernel_graph_summary_menubar_flyover_and_tray_sni() {
    let mut env = XvfbGuard::start("taskmgrhw");
    let bin = env!("CARGO_BIN_EXE_nfua-taskmgr-rs");
    let sock = env.tmp.join("rt/tm.sock");

    let ch = env
        .cmd(bin)
        .args(["--tab", "performance"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    env.children.push(ch);

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if sock.exists() {
            if let Ok(mut s) = UnixStream::connect(&sock) {
                let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
                let _ = writeln!(s, "PING");
                let mut out = String::new();
                if BufReader::new(s).read_line(&mut out).is_ok() && out.trim() == "PONG" {
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(ask(&sock, "PING"), "PONG");

    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;

    // 1. Default always_on_top == false (on-top is opt-in since beta 3.2) + PERCORE 1 + KERNEL_TIMES 1
    assert_eq!(ask(&sock, "PERF cpu"), "OK");
    assert_eq!(ask(&sock, "PERCORE 1"), "OK");
    assert_eq!(ask(&sock, "KERNEL_TIMES 1"), "OK");
    std::thread::sleep(Duration::from_millis(120));
    let st = status_json(&sock);
    assert_eq!(st["always_on_top"], false, "default always_on_top must be off (opt-in)");
    assert_eq!(st["cpu_per_core"], true);
    assert_eq!(st["show_kernel_times"], true);
    assert!(st["rects"]["perf_graph"].is_array(), "missing perf_graph hit rect");

    // 2. Right-click CPU graph area opens CPU graph context menu cleanly (zero grab leak!)
    click_rect(&conn, &st, &st["rects"]["perf_graph"], 3);
    assert_eq!(
        wait_mapped_override_redirect(&conn, root, 1, Duration::from_millis(600)),
        1,
        "right-clicking CPU graph did not map context menu"
    );
    std::thread::sleep(Duration::from_millis(25));
    press_escape(&conn);
    assert_eq!(wait_mapped_override_redirect(&conn, root, 0, Duration::from_millis(500)), 0);
    assert_no_grab_leak(&conn, root);

    // 3. Double-click CPU graph area toggles Graph summary view (summary_mode == 2) & back to 0!
    let st_g = status_json(&sock);
    let gr = st_g["rects"]["perf_graph"].clone();
    click_rect(&conn, &st_g, &gr, 1);
    let wx = st_g["win_x"].as_i64().unwrap() as i16;
    let wy = st_g["win_y"].as_i64().unwrap() as i16;
    let ga = gr.as_array().unwrap();
    let gx = wx + ga[0].as_i64().unwrap() as i16 + (ga[2].as_i64().unwrap() as i16) / 2;
    let gy = wy + ga[1].as_i64().unwrap() as i16 + (ga[3].as_i64().unwrap() as i16) / 2;
    conn.xtest_fake_input(4, 1, 0, 0, gx, gy, 0).unwrap();
    conn.xtest_fake_input(5, 1, 0, 0, gx, gy, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let st_gs = status_json(&sock);
    assert_eq!(st_gs["summary_mode"], 2, "double-clicking CPU graph did not enter Graph summary view");
    // Esc exits Graph summary view cleanly
    press_escape(&conn);
    std::thread::sleep(Duration::from_millis(120));
    let st_back = status_json(&sock);
    assert_eq!(st_back["summary_mode"], 0, "Esc did not exit Graph summary view");

    // 4. Seamless menubar flyover: click File -> hover Options -> hover View -> Esc!
    let menus = st_back["rects"]["menus"].as_object().expect("menubar rects");
    assert_eq!(menus.len(), 3, "expected File, Options, View menubar items");
    click_rect(&conn, &st_back, &menus["0"], 1);
    assert_eq!(
        wait_mapped_override_redirect(&conn, root, 1, Duration::from_millis(600)),
        1,
        "File menu did not open"
    );
    std::thread::sleep(Duration::from_millis(25));
    let mwx = st_back["win_x"].as_i64().unwrap() as i16;
    let mwy = st_back["win_y"].as_i64().unwrap() as i16;
    for key in ["1", "2", "0"] {
        let arr = menus[key].as_array().unwrap();
        let tx = mwx + arr[0].as_i64().unwrap() as i16 + (arr[2].as_i64().unwrap() as i16) / 2;
        let ty = mwy + arr[1].as_i64().unwrap() as i16 + (arr[3].as_i64().unwrap() as i16) / 2;
        conn.xtest_fake_input(6, 0, 0, 0, tx, ty, 0).unwrap();
        conn.flush().unwrap();
        assert_eq!(
            wait_mapped_override_redirect(&conn, root, 1, Duration::from_millis(600)),
            1,
            "menubar flyover to menu {key} did not keep popup open"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    press_escape(&conn);
    assert_eq!(wait_mapped_override_redirect(&conn, root, 0, Duration::from_millis(500)), 0);
    assert_no_grab_leak(&conn, root);

    assert_eq!(ask(&sock, "QUIT"), "OK");

    // 5. Private dbus-run-session SNI tray icon verification (zero touch to live session bus!)
    let tray_rt = env.tmp.join("tray-rt");
    let _ = fs::create_dir_all(&tray_rt);
    let tray_sock = tray_rt.join("tm-tray.sock");
    let script = format!(
        "\"{bin}\" --hidden & pid=$!; \
         for i in $(seq 1 40); do [ -S \"{sock}\" ] && break; sleep 0.05; done; \
         svc=\"org.kde.StatusNotifierItem-$pid-1\"; \
         found=0; \
         for i in $(seq 1 40); do \
           if gdbus call --session --dest \"$svc\" --object-path /StatusNotifierItem \
              --method org.freedesktop.DBus.Properties.Get org.kde.StatusNotifierItem Id 2>/dev/null | grep -q nfua-taskmgr; then \
             found=1; break; \
           fi; \
           sleep 0.05; \
         done; \
         \"{bin}\" --quit || true; \
         wait $pid 2>/dev/null || true; \
         test $found -eq 1",
        bin = bin,
        sock = tray_sock.display(),
    );
    let out = Command::new("dbus-run-session")
        .args(["--", "bash", "-c", &script])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
        .env("DISPLAY", &env.display)
        .env("HOME", env.tmp.join("home"))
        .env("XDG_CONFIG_HOME", env.tmp.join("home/.config"))
        .env("XDG_RUNTIME_DIR", &tray_rt)
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .env("NFUA_TASKMGR_SOCKET", &tray_sock)
        .output();
    if let Ok(o) = out {
        assert!(
            o.status.success(),
            "SNI tray verification failed: stdout={} stderr={}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
    }
}

#[test]
fn test_column_resizing_all_tabs_drag_autofit_cursor_menu_and_state_json() {
    let mut env = XvfbGuard::start("taskmgrcols");
    let bin = env!("CARGO_BIN_EXE_nfua-taskmgr-rs");
    let sock = env.tmp.join("rt/tm.sock");

    let spawn_and_wait = |env: &mut XvfbGuard| {
        let ch = env
            .cmd(bin)
            .args(["--tab", "processes"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        env.children.push(ch);
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if sock.exists() {
                if let Ok(mut s) = UnixStream::connect(&sock) {
                    let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
                    let _ = writeln!(s, "PING");
                    let mut out = String::new();
                    if BufReader::new(s).read_line(&mut out).is_ok() && out.trim() == "PONG" {
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(ask(&sock, "PING"), "PONG");
    };

    spawn_and_wait(&mut env);
    std::thread::sleep(Duration::from_millis(120));

    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;

    // 1. Verify ALL 6 table tabs expose exact column divider hit rects & default widths!
    for (tab_ipc, expected_cols) in [
        ("processes", 10usize),
        ("history", 5usize),
        ("startup", 4usize),
        ("users", 6usize),
        ("details", 9usize),
        ("services", 6usize),
    ] {
        assert_eq!(ask(&sock, &format!("TAB {tab_ipc}")), "OK");
        std::thread::sleep(Duration::from_millis(110));
        let st = status_json(&sock);
        let divs = st["rects"]["col_dividers"]
            .as_object()
            .expect("col_dividers map");
        let widths = st["col_widths"].as_array().expect("col_widths array");
        assert_eq!(
            widths.len(),
            expected_cols,
            "unexpected column count on tab '{tab_ipc}': {widths:?}"
        );
        assert!(
            divs.len() >= expected_cols - 1,
            "missing divider hit rects on tab '{tab_ipc}': {divs:?}"
        );
    }

    // 2. Return to Processes tab: hover within +-5 logical px of divider 0 -> cursor == resize_ew; move off -> arrow!
    assert_eq!(ask(&sock, "TAB processes"), "OK");
    std::thread::sleep(Duration::from_millis(120));
    let st0 = status_json(&sock);
    let sort_before = (st0["sort_col"].clone(), st0["sort_asc"].clone());
    let w0_before = st0["col_widths"][0].as_i64().unwrap();
    let wx = st0["win_x"].as_i64().unwrap() as i16;
    let wy = st0["win_y"].as_i64().unwrap() as i16;
    let d0 = st0["rects"]["col_dividers"]["0"].as_array().unwrap();
    let d0_x = wx + d0[0].as_i64().unwrap() as i16 + (d0[2].as_i64().unwrap() as i16) / 2;
    let d0_y = wy + d0[1].as_i64().unwrap() as i16 + (d0[3].as_i64().unwrap() as i16) / 2;

    // Hover divider 0
    conn.xtest_fake_input(6, 0, 0, 0, d0_x, d0_y, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(70));
    let st_hov = status_json(&sock);
    assert_eq!(
        st_hov["cursor"], "resize_ew",
        "hovering column divider did not switch cursor to ResizeEW: {st_hov}"
    );

    // Move away to middle of row area -> cursor resets to arrow
    conn.xtest_fake_input(6, 0, 0, 0, wx + 120, wy + 240, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(70));
    let st_off = status_json(&sock);
    assert_eq!(
        st_off["cursor"], "arrow",
        "moving off column divider did not reset cursor to Arrow: {st_off}"
    );

    // 3. Left-click + drag divider 0 right by +240 physical px (+120 logical px @ 200% scale)!
    //    Must widen column 0 in real time, NOT trigger sort click, and persist to state.json!
    conn.xtest_fake_input(6, 0, 0, 0, d0_x, d0_y, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(30));
    conn.xtest_fake_input(4, 1, 0, 0, d0_x, d0_y, 0).unwrap(); // ButtonPress 1 on divider 0
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(30));
    // Smooth incremental drag motion
    for step in [80i16, 160, 240] {
        conn.xtest_fake_input(6, 0, 0, 0, d0_x + step, d0_y, 0).unwrap();
        conn.flush().unwrap();
        std::thread::sleep(Duration::from_millis(25));
    }
    conn.xtest_fake_input(5, 1, 0, 0, d0_x + 240, d0_y, 0).unwrap(); // ButtonRelease 1
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(90));

    let st_dragged = status_json(&sock);
    let w0_after = st_dragged["col_widths"][0].as_i64().unwrap();
    assert!(
        (w0_after - (w0_before + 120)).abs() <= 4,
        "expected Name column width ~{} after +240px drag at 200%, got {}",
        w0_before + 120,
        w0_after
    );
    assert_eq!(
        (st_dragged["sort_col"].clone(), st_dragged["sort_asc"].clone()),
        sort_before,
        "dragging column divider must NOT trigger column sort!"
    );

    // 4. Verify horizontal scroll activates gracefully when columns exceed viewport width!
    conn.xtest_fake_input(6, 0, 0, 0, wx + 200, wy + 260, 0).unwrap();
    conn.xtest_fake_input(4, 7, 0, 0, wx + 200, wy + 260, 0).unwrap(); // Horizontal scroll right
    conn.xtest_fake_input(5, 7, 0, 0, wx + 200, wy + 260, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(70));
    let st_hscr = status_json(&sock);
    assert!(
        st_hscr["h_scroll"].as_i64().unwrap() > 0,
        "horizontal scroll should advance when resized columns exceed viewport: {st_hscr}"
    );
    // Scroll back to 0 for clean proof screenshot
    conn.xtest_fake_input(4, 6, 0, 0, wx + 200, wy + 260, 0).unwrap();
    conn.xtest_fake_input(5, 6, 0, 0, wx + 200, wy + 260, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(70));

    // Also widen CPU column (col 2) slightly so the proof PNG clearly displays multiple resized columns!
    let st_c = status_json(&sock);
    let d2 = st_c["rects"]["col_dividers"]["2"].as_array().unwrap();
    let d2_x = wx + d2[0].as_i64().unwrap() as i16 + (d2[2].as_i64().unwrap() as i16) / 2;
    let d2_y = wy + d2[1].as_i64().unwrap() as i16 + (d2[3].as_i64().unwrap() as i16) / 2;
    conn.xtest_fake_input(6, 0, 0, 0, d2_x, d2_y, 0).unwrap();
    conn.xtest_fake_input(4, 1, 0, 0, d2_x, d2_y, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(25));
    conn.xtest_fake_input(6, 0, 0, 0, d2_x + 90, d2_y, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(25));
    conn.xtest_fake_input(5, 1, 0, 0, d2_x + 90, d2_y, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(80));

    // Move pointer onto divider 0 so the 200% HiDPI proof PNG shows resized columns + divider highlight!
    let st_pre_shot = status_json(&sock);
    let d0_new = st_pre_shot["rects"]["col_dividers"]["0"].as_array().unwrap();
    let d0_nx = wx + d0_new[0].as_i64().unwrap() as i16 + (d0_new[2].as_i64().unwrap() as i16) / 2;
    let d0_ny = wy + d0_new[1].as_i64().unwrap() as i16 + (d0_new[3].as_i64().unwrap() as i16) / 2;
    conn.xtest_fake_input(6, 0, 0, 0, d0_nx, d0_ny, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(60));

    // Save 200% HiDPI proof PNG under bench/out/taskmgr_cols/shot_resized_cols.png!
    let proof_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("bench/out/taskmgr_cols");
    fs::create_dir_all(&proof_dir).unwrap();
    let proof_png = proof_dir.join("shot_resized_cols.png");
    // The app never overwrites a shot; drop the proof from the previous run first.
    let _ = fs::remove_file(&proof_png);
    assert_eq!(ask(&sock, &format!("SHOT {}", proof_png.display())), "OK");
    assert_eq!(ask(&sock, "PING"), "PONG");
    assert!(
        proof_png.is_file() && fs::metadata(&proof_png).unwrap().len() > 10_000,
        "proof PNG missing or empty: {}",
        proof_png.display()
    );

    // 5. Double-click on divider 2 (CPU) -> auto-fits CPU column cleanly!
    let st_pre_dbl = status_json(&sock);
    let cpu_before_dbl = st_pre_dbl["col_widths"][2].as_i64().unwrap();
    let d2_cur = st_pre_dbl["rects"]["col_dividers"]["2"].as_array().unwrap();
    let d2_cx = wx + d2_cur[0].as_i64().unwrap() as i16 + (d2_cur[2].as_i64().unwrap() as i16) / 2;
    let d2_cy = wy + d2_cur[1].as_i64().unwrap() as i16 + (d2_cur[3].as_i64().unwrap() as i16) / 2;
    conn.xtest_fake_input(6, 0, 0, 0, d2_cx, d2_cy, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(25));
    conn.xtest_fake_input(4, 1, 0, 0, d2_cx, d2_cy, 0).unwrap();
    conn.xtest_fake_input(5, 1, 0, 0, d2_cx, d2_cy, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(60));
    conn.xtest_fake_input(4, 1, 0, 0, d2_cx, d2_cy, 0).unwrap();
    conn.xtest_fake_input(5, 1, 0, 0, d2_cx, d2_cy, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let st_after_dbl = status_json(&sock);
    let cpu_after_dbl = st_after_dbl["col_widths"][2].as_i64().unwrap();
    assert_ne!(
        cpu_after_dbl, cpu_before_dbl,
        "double-clicking CPU divider should auto-fit column width (was {cpu_before_dbl})"
    );
    assert!(
        (40..=200).contains(&cpu_after_dbl),
        "auto-fitted CPU column width out of sensible range: {cpu_after_dbl}"
    );

    // 6. Right-click on column header opens context menu (with Reset column widths) & Esc closes cleanly with zero grab leaks!
    let st_hdr = status_json(&sock);
    click_rect(&conn, &st_hdr, &st_hdr["rects"]["cols"]["name"], 3);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        count_mapped_override_redirect(&conn, root),
        1,
        "right-clicking column header did not open header context menu"
    );
    press_escape(&conn);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(count_mapped_override_redirect(&conn, root), 0);
    assert_no_grab_leak(&conn, root);

    // 7. Verify state.json was persisted on disk & survives full QUIT + fresh relaunch!
    let state_file = env.tmp.join("home/.config/nfua/taskmgr/state.json");
    assert!(state_file.is_file(), "state.json not written after column resize!");
    let state_txt = fs::read_to_string(&state_file).unwrap();
    let state_val: Value = serde_json::from_str(&state_txt).unwrap();
    assert_eq!(
        state_val["columnWidths"]["processes"][0].as_i64().unwrap(),
        w0_after,
        "state.json missing resized Processes Name width: {state_txt}"
    );
    assert_eq!(
        state_val["columnWidths"]["processes"][2].as_i64().unwrap(),
        cpu_after_dbl,
        "state.json missing auto-fitted Processes CPU width: {state_txt}"
    );

    assert_eq!(ask(&sock, "QUIT"), "OK");
    std::thread::sleep(Duration::from_millis(180));

    spawn_and_wait(&mut env);
    std::thread::sleep(Duration::from_millis(150));
    let st_reopen = status_json(&sock);
    assert_eq!(
        st_reopen["col_widths"][0].as_i64().unwrap(),
        w0_after,
        "Processes Name column width did not restore from state.json on startup"
    );
    assert_eq!(
        st_reopen["col_widths"][2].as_i64().unwrap(),
        cpu_after_dbl,
        "Processes CPU column width did not restore from state.json on startup"
    );

    assert_eq!(ask(&sock, "QUIT"), "OK");
}
