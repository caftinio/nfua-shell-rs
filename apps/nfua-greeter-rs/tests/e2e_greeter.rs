//! End-to-end X11 + XTEST integration tests for `nfua-greeter-rs` on private hidden `Xvfb`.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::shm_surface::{PhysicalKeys, XK_ESCAPE, XK_RETURN};
use x11rb::connection::Connection;
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;

struct XvfbGuard {
    child: Child,
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        let dl = Instant::now() + Duration::from_millis(500);
        while Instant::now() < dl {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct ProcGuard {
    child: Child,
}

impl Drop for ProcGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_hidden_xvfb() -> (String, XvfbGuard) {
    let mut chosen_disp: Option<String> = env::var("NFUA_GREETER_TEST_DISPLAY")
        .ok()
        .filter(|d| {
            d.strip_prefix(':')
                .and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|n| n >= 100)
        });
    let candidates: Vec<u32> = if chosen_disp.is_some() {
        Vec::new()
    } else {
        (336u32..=339).chain(630u32..=649).collect()
    };
    for d in candidates {
        let lock = format!("/tmp/.X{d}-lock");
        let sock = format!("/tmp/.X11-unix/X{d}");
        if !std::path::Path::new(&lock).exists() && !std::path::Path::new(&sock).exists() {
            chosen_disp = Some(format!(":{d}"));
            break;
        }
    }
    let disp = chosen_disp.expect("free display in :336..:339 or :630..:649");
    let disp_num = &disp[1..];
    let xvfb = Command::new("prlimit")
        .args([
            "--core=1:1",
            "Xvfb",
            &disp,
            "-screen",
            "0",
            "1280x720x24",
            "-nolisten",
            "tcp",
            "-dpi",
            "96",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn Xvfb");
    let guard = XvfbGuard { child: xvfb };

    let sock_path = format!("/tmp/.X11-unix/X{disp_num}");
    let dl = Instant::now() + Duration::from_secs(4);
    while !std::path::Path::new(&sock_path).exists() {
        assert!(Instant::now() < dl, "Xvfb timed out");
        std::thread::sleep(Duration::from_millis(25));
    }
    (disp, guard)
}

#[test]
fn test_live_x11_xtest_interactive_preview_and_language_picker() {
    let (disp, _xvfb_guard) = spawn_hidden_xvfb();

    let tmp = env::temp_dir().join(format!("nfua-greeter-xtest-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join("cfg/nfua/shell")).unwrap();
    fs::create_dir_all(tmp.join("cache")).unwrap();
    let state_file = tmp.join("ui-state.json");
    let theme_file = tmp.join("cfg/nfua/shell/theme.json");
    // Enable Modern rounded corners + Vivid Rose accent for the E2E run
    fs::write(
        &theme_file,
        r##"{"shell":"dark","accent":"#e81123","ui_style":"modern"}"##,
    )
    .unwrap();

    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-greeter-rs"));

    let mut cmd = Command::new("prlimit");
    nfua_common_rs::test_env::command_with_scale(&mut cmd, "1")
        .args([
            "--core=1:1",
            bin.to_str().unwrap(),
            "--preview",
            "--users",
            "2",
            "--size",
            "1280x720",
            "--time",
            "2026-12-02 10:24",
            "--ui-state",
            state_file.to_str().unwrap(),
        ])
        .env("DISPLAY", &disp)
        .env("HOME", &tmp)
        .env("XDG_RUNTIME_DIR", &tmp)
        .env("XDG_CONFIG_HOME", tmp.join("cfg"))
        .env("XDG_CACHE_HOME", tmp.join("cache"))
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = cmd.spawn().expect("spawn nfua-greeter-rs preview");
    let _proc_guard = ProcGuard { child };

    let read_state = || -> Option<serde_json::Value> {
        let txt = fs::read_to_string(&state_file).ok()?;
        serde_json::from_str(&txt).ok()
    };
    let wait_for = |pred: &dyn Fn(&serde_json::Value) -> bool| -> serde_json::Value {
        let until = Instant::now() + Duration::from_secs(4);
        while Instant::now() < until {
            if let Some(v) = read_state() {
                if pred(&v) {
                    return v;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("timed out waiting for UI state; last={:?}", read_state());
    };

    let st0 = wait_for(&|v| v["state"] == "lock");
    assert_eq!(st0["slide"], 0.0);

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb");
    let root = conn.setup().roots[screen_num].root;
    let pkeys = PhysicalKeys::from_connection(&conn);

    let click = |x: i16, y: i16| {
        let _ = conn.xtest_fake_input(6, 0, 0, root, x, y, 0);
        let _ = conn.flush();
        std::thread::sleep(Duration::from_millis(20));
        let _ = conn.xtest_fake_input(4, 1, 0, root, x, y, 0);
        let _ = conn.flush();
        std::thread::sleep(Duration::from_millis(20));
        let _ = conn.xtest_fake_input(5, 1, 0, root, x, y, 0);
        let _ = conn.flush();
    };
    let click_rect = |v: &serde_json::Value, key: &str| {
        let r = v["rects"][key]
            .as_array()
            .unwrap_or_else(|| panic!("missing rect {key} in {v}"));
        let x = (r[0].as_i64().unwrap() + r[2].as_i64().unwrap() / 2) as i16;
        let y = (r[1].as_i64().unwrap() + r[3].as_i64().unwrap() / 2) as i16;
        click(x, y);
    };
    let tap_key = |sym: u32| {
        let kc = pkeys.code_for_keysym(sym).expect("keycode");
        let _ = conn.xtest_fake_input(2, kc, 0, root, 0, 0, 0);
        let _ = conn.flush();
        std::thread::sleep(Duration::from_millis(15));
        let _ = conn.xtest_fake_input(3, kc, 0, root, 0, 0, 0);
        let _ = conn.flush();
    };

    // 1. Click clock curtain -> lifts smoothly to signin!
    click(640, 360);
    let st1 = wait_for(&|v| v["state"] == "signin" && v["slide"].as_f64().unwrap_or(0.0) >= 0.99);
    assert_eq!(st1["prompt"], "Password");
    assert!(st1["rects"]["lang"].is_array());

    // 2. Type 4 chars via real XTEST KeyPress -> dots == 4
    for ch in ['a', 'b', 'c', 'd'] {
        tap_key(ch as u32);
    }
    let st2 = wait_for(&|v| v["dots"] == 4 && v["rects"]["eye"].is_array());

    // 3. Click reveal-eye button -> revealed == true
    click_rect(&st2, "eye");
    let st3 = wait_for(&|v| v["revealed"] == true);

    // 4. Click submit arrow with wrong password -> state == "wrong"
    click_rect(&st3, "arrow");
    let st4 = wait_for(&|v| v["state"] == "wrong" && v["rects"]["ok"].is_array());

    // 5. Click OK button -> back to signin
    click_rect(&st4, "ok");
    let st5 = wait_for(&|v| v["state"] == "signin" && v["dots"] == 0);

    // 6. Click Layout button -> pick Ukrainian -> layout == "УКР"
    click_rect(&st5, "layout");
    let st6 = wait_for(&|v| v["layout_menu"] == true && v["rects"]["lmenu:1"].is_array());
    click_rect(&st6, "lmenu:1");
    let st7 = wait_for(&|v| v["layout"] == "УКР" && v["layout_menu"] == false);

    // 7. Click Accessibility button -> toggle High contrast
    click_rect(&st7, "a11y");
    let st8 = wait_for(&|v| v["a11y_menu"] == true && v["rects"]["amenu:high_contrast"].is_array());
    click_rect(&st8, "amenu:high_contrast");
    let st9 = wait_for(&|v| v["high_contrast"] == true);

    // 8. Click Session button -> select session 0
    click_rect(&st9, "session");
    let st10 = wait_for(&|v| v["session_menu"] == true && v["rects"]["smenu:0"].is_array());
    click_rect(&st10, "smenu:0");
    let st11 = wait_for(&|v| v["session_menu"] == false);

    // 9. Click "Other user" in bottom-left user switcher -> sel == -1, non-secret prompt
    click_rect(&st11, "user:other");
    let st12 = wait_for(&|v| v["sel"] == -1 && v["secret"] == false && v["prompt"] == "User name");

    // 10. Click Power -> Shut down -> safe preview notice (never touches host power!)
    click_rect(&st12, "power");
    let st13 = wait_for(&|v| v["power_menu"] == true && v["rects"]["menu:Shut down"].is_array());
    click_rect(&st13, "menu:Shut down");
    let st14 = wait_for(&|v| v["state"] == "notice");
    assert!(st14["notice"].as_str().unwrap_or("").contains("Preview mode"));

    // 11. Dismiss notice (OK) -> Open 50-Language Picker -> filter & pick Ukrainian (`uk`)!
    click_rect(&st14, "ok");
    let st_back = wait_for(&|v| v["state"] == "signin");
    click_rect(&st_back, "lang");
    let st_lang_open = wait_for(&|v| {
        v["lang_menu"] == true && v["lang_count"] == 111 && v["rects"]["langmenu"].is_array()
    });
    assert!(st_lang_open["rects"]["lang:uk"].is_array());
    click_rect(&st_lang_open, "lang:uk");
    let st_uk = wait_for(&|v| v["locale"] == "uk" && v["lang_menu"] == false);
    assert_eq!(st_uk["prompt"], "Ім'я користувача");

    // Verify sandboxed persistence inside isolated XDG dir
    let saved_locale = fs::read_to_string(tmp.join("cfg/nfua/locale.json")).unwrap_or_default();
    assert!(saved_locale.contains("\"uk\""));

    // Also test keyboard search filter inside the Language Picker (switch layout back to ENG first)
    click_rect(&st_uk, "layout");
    let st_lay_back = wait_for(&|v| v["layout_menu"] == true && v["rects"]["lmenu:0"].is_array());
    click_rect(&st_lay_back, "lmenu:0");
    let st_eng = wait_for(&|v| v["layout"] == "ENG" && v["layout_menu"] == false);

    click_rect(&st_eng, "lang");
    let _ = wait_for(&|v| v["lang_menu"] == true);
    for ch in ['d', 'e', 'u', 't'] {
        tap_key(ch as u32);
    }
    let st_filt = wait_for(&|v| v["lang_count"].as_u64().unwrap_or(50) == 1);
    assert!(st_filt["rects"]["lang:de"].is_array());
    tap_key(XK_RETURN);
    let _ = wait_for(&|v| v["locale"] == "de" && v["lang_menu"] == false);

    // 12. Escape -> slides back to clock curtain!
    tap_key(XK_ESCAPE);
    let st15 = wait_for(&|v| v["state"] == "lock" && v["slide"].as_f64().unwrap_or(1.0) <= 0.01);
    assert_eq!(st15["state"], "lock");

    drop(_proc_guard);

    // 13. Verify `--demo language` & Cozy Warm Cream `--demo signin` banded renders on hidden Xvfb
    let shot_lang = tmp.join("demo-language.png");
    let mut demo_cmd = Command::new(&bin);
    nfua_common_rs::test_env::command_with_scale(&mut demo_cmd, "1")
        .args([
            "--demo",
            "language",
            "--size",
            "1280x720",
            "--shot",
            shot_lang.to_str().unwrap(),
        ])
        .env("DISPLAY", &disp)
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", tmp.join("cfg"))
        .env("XDG_CACHE_HOME", tmp.join("cache"));
    let demo_out = demo_cmd.output().expect("run --demo language");
    assert!(
        demo_out.status.success(),
        "--demo language failed: {}",
        String::from_utf8_lossy(&demo_out.stderr)
    );
    let lang_img = image::open(&shot_lang).expect("open demo-language png").to_rgb8();
    assert_eq!((lang_img.width(), lang_img.height()), (1280, 720));
    let top_left = lang_img.get_pixel(28, 24).0;
    assert_eq!(
        (top_left[0], top_left[1], top_left[2]),
        nfua_common_rs::dialogs::NFUA_LOGO_BLUE,
        "Greeter NFUA 3x3 emblem top-left corner must stay sharp 90° blue (rx=0)"
    );
    let mut saw_yellow = false;
    for py in 24..50 {
        for px in 28..54 {
            let p = lang_img.get_pixel(px, py).0;
            if (p[0], p[1], p[2]) == nfua_common_rs::dialogs::NFUA_LOGO_YELLOW {
                saw_yellow = true;
            }
        }
    }
    assert!(saw_yellow, "Greeter NFUA 3x3 emblem must render yellow center square");

    let _ = fs::remove_dir_all(&tmp);
}
