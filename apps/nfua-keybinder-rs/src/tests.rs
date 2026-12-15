//! Comprehensive unit & fenced X11 integration tests for `nfua-keybinder-rs`.
//! Strictly isolated to temp dirs and display slice `:525..:529`.

use crate::combo::{self, Mods};
use crate::look::{self, DARK, LIGHT};
use crate::{apply, catalog, gate, journal, kb_view, keyboard, layouts, overlay, plan, readers, store, ui, xkb, xkbapply};
use nfua_common_rs::i18n;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = env::temp_dir().join(format!(
            "nfua-rust-lab-kb-{tag}-{}-{}",
            std::process::id(),
            store::now_stamp()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self { path: p }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn test_combo_parse_and_format() {
    let (m, k) = combo::parse_accel("<Primary><Alt>Delete").unwrap();
    assert_eq!(m, Mods::from_names(["ctrl", "alt"]));
    assert_eq!(k, "Delete");
    assert_eq!(combo::text(&m, Some(&k), None), "Ctrl+Alt+Delete");
    assert_eq!(combo::to_accel(&m, Some(&k)), "<Primary><Alt>Delete");
    assert_eq!(combo::layer_name(&m), "Ctrl+Alt");
    assert_eq!(combo::layer_name(&Mods::new()), "none");
    assert_eq!(combo::layer_from_text("alt+ctrl").unwrap(), m);
    assert!(combo::layer_from_text("bogus").is_err());
    assert!(combo::parse_accel("<Bogus>x").is_none());
    assert!(combo::parse_accel("<Alt>").is_none());
    assert_eq!(combo::key_text(Some("XF86AudioRaiseVolume")), "Volume Up");
    assert_eq!(combo::key_text(Some("KP_Enter")), "Num Enter");
    assert_eq!(combo::key_text(Some("a")), "A");
    assert_eq!(combo::all_layers().len(), 16);
}

#[test]
fn test_keyboard_geometry_104_keys() {
    let b = keyboard::board();
    assert_eq!(b.len(), 104);
    let names = keyboard::all_keys();
    assert!(names.contains("ESC"));
    assert!(names.contains("AC02"));
    assert!(names.contains("CAPS"));
    assert!(names.contains("COMP"));
    assert!(names.contains("KPEN"));
}

#[test]
fn test_xkb_compile_and_option_diff() {
    let spec = xkb::parse_env("rules=evdev;model=pc105;layout=us,ua;variant=;options=caps:menu,compose:menu");
    let km = xkb::keymap(&spec).expect("xkbcommon compiles evdev us,ua");
    assert_eq!(km.layout_names.len(), 2);
    assert_eq!(km.find("s"), vec!["AC02".to_string()]);
    assert_eq!(xkb::keysym_value("Page_Up"), xkb::keysym_value("Prior"));
    assert_eq!(kb_view::key_label("AC02", Some(&km), 0, None), ("S".into(), String::new()));
    let (ua_lbl, _) = kb_view::key_label("AC02", Some(&km), 1, None);
    assert_ne!(ua_lbl, "S");

    let changes = xkb::option_changes(&spec);
    assert!(
        changes
            .iter()
            .any(|c| c.option == "caps:menu" && c.key.as_deref() == Some("CAPS") && c.after.as_deref() == Some("Menu")),
        "caps:menu must remap CAPS -> Menu"
    );
    assert!(
        changes
            .iter()
            .any(|c| c.option == "compose:menu" && c.key.as_deref() == Some("COMP") && c.after.as_deref() == Some("Multi_key")),
        "compose:menu must remap COMP -> Multi_key"
    );
}

#[test]
fn test_catalog_shell_wm_and_shlex() {
    assert_eq!(
        catalog::shlex_split("env FOO=1 python3 /opt/nfua-settings/run.py --project"),
        vec!["env", "FOO=1", "python3", "/opt/nfua-settings/run.py", "--project"]
    );
    let act = catalog::shell_action("nfua-settings --project").unwrap();
    assert_eq!(act.id, "project-switcher");
    let act2 = catalog::shell_action("nfua-settings").unwrap();
    assert_eq!(act2.id, "settings");
    assert_eq!(catalog::wm_label("close_window_key"), "Close window");
    assert_eq!(catalog::wm_label("workspace_3_key"), "Go to desktop 3");
    assert!(catalog::wm_modal("cancel_key"));
    assert!(!catalog::wm_modal("close_window_key"));
}

#[test]
fn test_look_wcag_contrast() {
    // Every light body-text color >= 4.5:1 on board (#f7f9fc), outlines/large-text >= 3.0:1
    for (name, col) in [
        ("text", LIGHT.text),
        ("text_dim", LIGHT.text_dim),
        ("search", LIGHT.search),
        ("layer_mod", LIGHT.layer_mod),
        ("conflict", LIGHT.conflict),
        ("program", LIGHT.program),
        ("shell", LIGHT.shell),
        ("window", LIGHT.window),
        ("remap", LIGHT.remap),
    ] {
        let ratio = look::wcag_contrast_rgb(col, LIGHT.board);
        assert!(ratio >= 4.5, "LIGHT.{name} contrast on board = {ratio:.2} < 4.5");
    }
    assert!(look::wcag_contrast_rgb(LIGHT.select, LIGHT.board) >= 3.0);
    assert!(look::wcag_contrast_rgb(DARK.text, DARK.board) > 10.0);
    assert!(look::wcag_contrast_rgb(DARK.select, DARK.board) > 10.0);
}

#[test]
fn test_gate_blocks_real_allows_standin() {
    let _g = env_lock();
    let tmp = TempDir::new("gate");
    let old_auto = env::var("NFUA_AUTOMATION").ok();
    let old_bus = env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    let old_cfg = env::var("XDG_CONFIG_HOME").ok();
    let old_disp = env::var("DISPLAY").ok();

    env::set_var("NFUA_AUTOMATION", "1");
    env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus");
    env::set_var("XDG_CONFIG_HOME", tmp.path.join("cfg"));
    env::set_var("DISPLAY", ":0");
    assert!(!gate::writes_allowed(false).0, "real bus must be refused");
    assert!(!gate::writes_allowed(true).0, "real display must be refused");

    env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/private-test-bus");
    assert!(gate::writes_allowed(false).0, "stand-in bus + cfg allowed when no display needed");
    assert!(!gate::writes_allowed(true).0, ":0 still refused when display needed");

    env::set_var("DISPLAY", ":526");
    assert!(gate::writes_allowed(true).0, "stand-in bus + cfg + :526 allowed");

    match old_auto { Some(v) => env::set_var("NFUA_AUTOMATION", v), None => env::remove_var("NFUA_AUTOMATION") }
    match old_bus { Some(v) => env::set_var("DBUS_SESSION_BUS_ADDRESS", v), None => env::remove_var("DBUS_SESSION_BUS_ADDRESS") }
    match old_cfg { Some(v) => env::set_var("XDG_CONFIG_HOME", v), None => env::remove_var("XDG_CONFIG_HOME") }
    match old_disp { Some(v) => env::set_var("DISPLAY", v), None => env::remove_var("DISPLAY") }
}

fn setup_isolated_fixture(base: &Path) {
    let sys_xml_dir = base.join("sys/xfce4/xfconf/xfce-perchannel-xml");
    let usr_xml_dir = base.join("config/xfce4/xfconf/xfce-perchannel-xml");
    let apps_dir = base.join("share/applications");
    let auto_dir = base.join("config/autostart");
    fs::create_dir_all(&sys_xml_dir).unwrap();
    fs::create_dir_all(&usr_xml_dir).unwrap();
    fs::create_dir_all(&apps_dir).unwrap();
    fs::create_dir_all(&auto_dir).unwrap();

    fs::write(
        sys_xml_dir.join("xfce4-keyboard-shortcuts.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<channel name="xfce4-keyboard-shortcuts" version="1.0">
  <property name="commands" type="empty">
    <property name="default" type="empty">
      <property name="&lt;Alt&gt;F2" type="string" value="xfce4-appfinder"/>
      <property name="&lt;Super&gt;e" type="string" value="exo-open --launch FileManager"/>
    </property>
  </property>
  <property name="xfwm4" type="empty">
    <property name="default" type="empty">
      <property name="&lt;Alt&gt;F4" type="string" value="close_window_key"/>
      <property name="&lt;Alt&gt;F10" type="string" value="maximize_window_key"/>
    </property>
  </property>
</channel>
"#,
    )
    .unwrap();

    fs::write(
        usr_xml_dir.join("xfce4-keyboard-shortcuts.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<channel name="xfce4-keyboard-shortcuts" version="1.0">
  <property name="commands" type="empty">
    <property name="custom" type="empty">
      <property name="override" type="bool" value="true"/>
      <property name="&lt;Alt&gt;F2" type="string" value="nfua-run"/>
      <property name="&lt;Alt&gt;g" type="string" value="game-launcher"/>
      <property name="&lt;Alt&gt;h" type="string" value="xdg-open https://example.org/a%20b"/>
      <property name="&lt;Primary&gt;q" type="string" value=""/>
    </property>
  </property>
  <property name="xfwm4" type="empty">
    <property name="custom" type="empty">
      <property name="override" type="bool" value="true"/>
      <property name="&lt;Alt&gt;F4" type="string" value="close_window_key"/>
      <property name="&lt;Alt&gt;F10" type="string" value="fullscreen_key"/>
    </property>
  </property>
</channel>
"#,
    )
    .unwrap();

    fs::write(
        apps_dir.join("game-launcher.desktop"),
        "[Desktop Entry]\nType=Application\nName=Game Launcher\nExec=game-launcher %u\n",
    )
    .unwrap();

    fs::write(
        auto_dir.join("nfua-keys.desktop"),
        "[Desktop Entry]\nType=Application\nName=nfua-keys\nExec=nfua-keys\n",
    )
    .unwrap();
    fs::write(
        auto_dir.join("ctrl-shift-layout.desktop"),
        "[Desktop Entry]\nType=Application\nName=ctrl-shift-layout\nExec=ctrl-shift-layout\n",
    )
    .unwrap();
    fs::write(
        auto_dir.join("nfua-alttab.desktop"),
        "[Desktop Entry]\nType=Application\nName=nfua-alttab\nExec=nfua-alttab\nHidden=true\n",
    )
    .unwrap();

    fs::write(
        base.join("apps.toml"),
        "[[app]]\nid = \"search\"\nhotkeys = [\"<Super>s\"]\n",
    )
    .unwrap();
}

#[test]
fn test_readers_planner_and_conflicts_on_fixture() {
    let _g = env_lock();
    let tmp = TempDir::new("fx");
    setup_isolated_fixture(&tmp.path);

    env::set_var("XDG_CONFIG_HOME", tmp.path.join("config"));
    env::set_var("XDG_CONFIG_DIRS", tmp.path.join("sys"));
    env::set_var("XDG_DATA_HOME", tmp.path.join("share"));
    env::set_var("XDG_DATA_DIRS", tmp.path.join("empty_share"));
    env::set_var("NFUA_KEYBINDER_XFCONF", "files");
    env::set_var("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"));
    env::set_var(
        "NFUA_KEYBINDER_XKB",
        "rules=evdev;model=pc105;layout=us,ua;variant=;options=caps:menu,compose:menu",
    );

    let r = readers::collect();
    assert!(r.errors.is_empty(), "errors: {:?}", r.errors);

    // Alt+F2 was overridden from xfce4-appfinder to nfua-run -> shell, changed=true
    let f2 = r
        .bindings
        .iter()
        .find(|b| b.id == "xfconf-commands:custom:<Alt>F2")
        .expect("Alt+F2 binding");
    assert_eq!(f2.kind, "shell");
    assert_eq!(f2.label, "Run box");
    assert!(f2.changed);
    assert_eq!(f2.keys, vec!["FK02".to_string()]);

    // Alt+G -> Game Launcher from .desktop
    let g = r
        .bindings
        .iter()
        .find(|b| b.id == "xfconf-commands:custom:<Alt>g")
        .expect("Alt+G binding");
    assert_eq!(g.kind, "program");
    assert_eq!(g.label, "Game Launcher");

    // Alt+H -> URL decoded xdg-open
    let h = r
        .bindings
        .iter()
        .find(|b| b.id == "xfconf-commands:custom:<Alt>h")
        .expect("Alt+H binding");
    assert_eq!(h.label, "Open https://example.org/a b");

    // Ctrl+Q -> disabled
    let q = r
        .bindings
        .iter()
        .find(|b| b.id == "xfconf-commands:custom:<Primary>q")
        .expect("Ctrl+Q binding");
    assert_eq!(q.kind, "disabled");

    // Super+S -> missing shell expectation
    let miss = r
        .bindings
        .iter()
        .find(|b| b.state == "missing" && b.id.contains("search"))
        .expect("missing Super+S");
    assert_eq!(miss.keys, vec!["AC02".to_string()]);

    // XKB options -> CAPS & COMP
    assert!(r.bindings.iter().any(|b| b.source.id == "xkb" && b.keys == vec!["CAPS".to_string()]));

    // Planner tests
    if !nfua_common_rs::session::cad_rebind_allowed() {
        for spec in ["Ctrl+Alt+Delete=program:xterm", "<Alt><Control>KP_Delete=none", "ctrl+alt+delete=wm:close_window_key"] {
            let why = plan::make(spec, &r).unwrap_err();
            assert!(why.contains("reserved") && why.contains("/etc/nfua/allow-rebind-cad"), "{spec}: {why}");
        }
    }
    assert!(plan::make("Ctrl+Alt+Delete=shell:security-screen", &r).is_ok());
    let p_cad = plan::make("Ctrl+Alt+Delete=default", &r).unwrap();
    assert_eq!(p_cad["safety"]["level"], "red");
    assert_eq!(p_cad["safety"]["keep_or_revert_s"], 15);

    let p_game = plan::make("space=program:xterm", &r).unwrap();
    assert!(p_game["game_warning"].is_string());

    let p_remap = plan::make("Scroll Lock=key:Delete", &r).unwrap();
    assert_eq!(p_remap["safety"]["level"], "red");
    assert_eq!(p_remap["keys"], json!(["SCLK"]));
    assert!(plan::make("Alt+S=key:Delete", &r).is_err());

    let ra = plan::restore_all(&r);
    assert_eq!(ra["safety"]["level"], "red");
    assert!(ra["counts"]["back_to_default"].as_u64().unwrap() >= 2);
}

#[test]
fn test_journal_remaps_symbols_and_profile_validation() {
    let _g = env_lock();
    let tmp = TempDir::new("store");
    env::set_var("XDG_CONFIG_HOME", tmp.path.join("config"));

    let mut rem = BTreeMap::new();
    rem.insert("SCLK".to_string(), "Delete".to_string());
    rem.insert("CAPS".to_string(), "Control_L".to_string());
    let sym_txt = store::symbols_text(&rem);
    assert!(sym_txt.contains("key <SCLK> { type= \"ONE_LEVEL\", symbols[Group1]= [ Delete ] };"));
    assert!(sym_txt.contains("modifier_map Control { <CAPS> };"));
    store::write_remaps(&rem).unwrap();
    assert_eq!(store::read_remaps(), rem);

    let desc = "xkb_keymap {\n  xkb_symbols { include \"pc+us+ua:2+inet(evdev)\" };\n};\n";
    let patched = xkbapply::with_remaps(desc, 2).unwrap();
    assert!(patched.contains("+nfua-keybinder(remaps):1+nfua-keybinder(remaps):2"));

    // Journal entries & changed_keys
    let mut e1 = serde_json::Map::new();
    e1.insert("what".into(), json!("bind Alt+K"));
    e1.insert("ops".into(), json!([
        {"kind": "xfconf", "path": "/commands/custom/<Alt>k", "before": Value::Null, "after": "xterm"},
        {"kind": "xfconf", "path": "/commands/custom/override", "before": "false", "after": "true"},
    ]));
    let added = journal::add(e1).unwrap();
    assert_eq!(added["id"], 1);
    assert_eq!(journal::changed_keys(), vec!["/commands/custom/<Alt>k".to_string()]);
    assert!(journal::last_undoable().is_some());

    // Undo entry clears changed_keys
    let mut u1 = serde_json::Map::new();
    u1.insert("what".into(), json!("undo: bind Alt+K"));
    u1.insert("undo_of".into(), json!(1));
    u1.insert("ops".into(), json!([]));
    journal::add(u1).unwrap();
    assert!(journal::changed_keys().is_empty());
    assert!(journal::last_undoable().is_none());

    // Profile validation refuses paths outside shortcut lists
    let bad_prof = tmp.path.join("bad.json");
    fs::write(
        &bad_prof,
        serde_json::to_string(&json!({
            "format": 1,
            "xfconf": {"/evil/path": {"type": "string", "value": "x"}}
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(apply::read_profile(&bad_prof).is_err());

    let good_prof = tmp.path.join("good.json");
    fs::write(
        &good_prof,
        serde_json::to_string(&json!({
            "format": 1,
            "xfconf": {"/commands/custom/<Alt>k": {"type": "string", "value": "xterm"}}
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(apply::read_profile(&good_prof).is_ok());
}

#[test]
fn test_remap_injection_and_corrupt_inputs_are_refused() {
    let _g = env_lock();
    let tmp = TempDir::new("chaos");
    env::set_var("XDG_CONFIG_HOME", tmp.path.join("config"));

    // Plain XKB names pass; anything that could escape the `key <..> { [ .. ] };` line fails.
    assert!(store::valid_remap("CAPS", "Menu"));
    assert!(store::valid_remap("AC01", "XF86AudioMute"));
    assert!(store::valid_remap("LWIN", "U0444"));
    for (k, v) in [
        ("CAPS", "Menu ] }; key <ESC> { [ a"),
        ("CAPS> { [ a ] }; key <ESC", "Menu"),
        ("CAPS", ""),
        ("", "Menu"),
        ("CAPS", "Menu\"x"),
        ("CA PS", "Menu"),
        ("CAPS", "Мену"),
    ] {
        assert!(!store::valid_remap(k, v), "{k:?} -> {v:?} must be refused");
    }
    let long = "A".repeat(65);
    assert!(!store::valid_remap("CAPS", &long));

    // symbols_text never emits a hostile entry, even if handed one directly.
    let mut rem = BTreeMap::new();
    rem.insert("CAPS".to_string(), "Menu ] }; key <ESC> { [ a".to_string());
    rem.insert("SCLK".to_string(), "Delete".to_string());
    let txt = store::symbols_text(&rem);
    assert!(txt.contains("key <SCLK>"));
    assert!(!txt.contains("<ESC>") && !txt.contains("<CAPS>"));

    // Corrupt / truncated / hostile remaps.json -> empty or filtered, never a panic.
    let rf = store::folder().join("remaps.json");
    fs::create_dir_all(rf.parent().unwrap()).unwrap();
    for body in ["", "{", "null", "[]", "{\"remaps\": 5}", "{\"remaps\": {\"CAPS\": 7}}"] {
        fs::write(&rf, body).unwrap();
        assert!(store::read_remaps().is_empty(), "body {body:?}");
    }
    fs::write(&rf, b"\xff\xfe\x00garbage").unwrap();
    assert!(store::read_remaps().is_empty());
    fs::write(&rf, r#"{"remaps": {"CAPS": "Menu ] };", "SCLK": "Delete"}}"#).unwrap();
    let got = store::read_remaps();
    assert_eq!(got.len(), 1);
    assert_eq!(got.get("SCLK").map(String::as_str), Some("Delete"));

    // Profiles: hostile remap refused; corrupt / wrong-shape / missing files are errors.
    let prof = tmp.path.join("evil.json");
    fs::write(
        &prof,
        json!({
            "format": 1,
            "xfconf": {},
            "xkb": {"remaps": {"CAPS": "Menu ] }; key <ESC> { [ a"}}
        })
        .to_string(),
    )
    .unwrap();
    assert!(apply::read_profile(&prof).unwrap_err().contains("invalid key remap"));
    for body in ["", "{", "[]", "{\"format\": 2, \"xfconf\": {}}", "{\"format\": 1}",
                 "{\"format\": 1, \"xfconf\": {\"/commands/custom/x\": 5}}"] {
        fs::write(&prof, body).unwrap();
        assert!(apply::read_profile(&prof).is_err(), "body {body:?}");
    }
    assert!(apply::read_profile(&tmp.path.join("missing.json")).is_err());

    // Journal with garbage lines: bad lines skipped, ids keep counting.
    let jp = journal::path();
    fs::write(&jp, "not json\n{\"id\": 4, \"what\": \"x\", \"ops\": []}\n{trunc").unwrap();
    assert_eq!(journal::entries().len(), 1);
    let added = journal::add(serde_json::Map::new()).unwrap();
    assert_eq!(added["id"], 5);
}

#[test]
fn test_overlay_settings_and_layer_of() {
    let _g = env_lock();
    // Put the environment back even if an assertion fails: later tests read the bus and
    // automation variables through the write gate.
    struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            for (k, v) in self.0.drain(..) {
                match v {
                    Some(v) => env::set_var(k, v),
                    None => env::remove_var(k),
                }
            }
        }
    }
    let _restore = Restore(
        ["XDG_CONFIG_HOME", "NFUA_AUTOMATION", "DBUS_SESSION_BUS_ADDRESS"].into_iter().map(|k| (k, env::var_os(k))).collect(),
    );
    let tmp = TempDir::new("ov");
    env::set_var("XDG_CONFIG_HOME", tmp.path.join("config"));
    env::set_var("NFUA_AUTOMATION", "1");
    env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/private-test-bus");

    let saved = overlay::save_settings(&overlay::OverlaySettings {
        mode: "hold".into(),
        idle_s: 9999,
    })
    .unwrap();
    assert_eq!(saved.mode, "hold");
    assert_eq!(saved.idle_s, 600);
    let read_back = overlay::settings();
    assert_eq!(read_back.mode, "hold");
    assert_eq!(read_back.idle_s, 600);

    let spec = xkb::Spec::default();
    let km = xkb::keymap(&spec).unwrap();
    let mut held = std::collections::HashSet::new();
    held.insert(*km.codes.get("LALT").unwrap());
    held.insert(*km.codes.get("LCTL").unwrap());
    assert_eq!(overlay::layer_of(&held, Some(&km)), Mods::from_names(["ctrl", "alt"]));
}

#[test]
fn test_x11_hidpi_render_and_live_input_on_xvfb_527() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let _g = env_lock();
    let tmp = TempDir::new("x11");
    setup_isolated_fixture(&tmp.path);

    let mut xvfb = None;
    let mut disp_str = String::new();
    for d in 525..=529 {
        if !Path::new(&format!("/tmp/.X{d}-lock")).exists()
            && !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
        {
            if let Ok(mut ch) = Command::new("prlimit")
                .args([
                    "--core=1:1",
                    "Xvfb",
                    &format!(":{d}"),
                    "-screen",
                    "0",
                    "3840x2160x24",
                    "-noreset",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let dl = Instant::now() + Duration::from_secs(4);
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
                    disp_str = format!(":{d}");
                    xvfb = Some(ch);
                    break;
                }
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
    }
    let Some(mut xvfb_child) = xvfb else {
        panic!("could not start Xvfb on :525..:529");
    };

    let res = std::panic::catch_unwind(|| {
        let exe = env::current_exe().unwrap();
        let mut dir = exe.parent().unwrap();
        let mut bin = dir.join("nfua-keybinder-rs");
        for _ in 0..4 {
            if bin.is_file() {
                break;
            }
            if let Some(p) = dir.parent() {
                dir = p;
                bin = dir.join("nfua-keybinder-rs");
            }
        }
        if !bin.is_file() {
            let cargo_bin = option_env!("CARGO").unwrap_or("cargo");
            let _ = Command::new(cargo_bin)
                .args(["build", "-p", "nfua-keybinder-rs", "--bin", "nfua-keybinder-rs"])
                .output();
            let mut d2 = exe.parent().unwrap();
            for _ in 0..5 {
                let cand = d2.join("nfua-keybinder-rs");
                if cand.is_file() {
                    bin = cand;
                    break;
                }
                if let Some(p) = d2.parent() {
                    d2 = p;
                }
            }
        }
        assert!(bin.is_file(), "compiled nfua-keybinder-rs binary not found near {:?}", exe);
        let run_dir = tmp.path.join("run");
        fs::create_dir_all(&run_dir).unwrap();

        // Additional live X11 check: Warm Cream Cozy Warm theme + 4 layouts (`de,fr,pl,ua`) renders
        // `#faf5eb` background cleanly on Xvfb without crashing or panicking.
        let cozy_cfg = tmp.path.join("cozy_cfg");
        let cozy_shell = cozy_cfg.join("nfua/shell");
        fs::create_dir_all(&cozy_shell).unwrap();
        fs::write(
            cozy_shell.join("theme.json"),
            serde_json::to_string_pretty(&json!({
                "apps": "light",
                "shell": "light",
                "ui_style": "modern",
                "accent": "#c85a32",
                "modern_colors": {
                    "canvas": "#faf5eb",
                    "card": "#fffdf8",
                    "text": "#2c241e",
                    "muted": "#645549"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let warm_shot = tmp.path.join("warm_4layouts.png");
        let mut warm_cmd = Command::new("prlimit");
        warm_cmd
            .args(["--core=1:1"])
            .arg(&bin)
            .args(["--standalone", "--group", "1", "--shot"])
            .arg(&warm_shot)
            .env_clear()
            .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
            .env("HOME", tmp.path.join("home"))
            .env("XDG_CONFIG_HOME", &cozy_cfg)
            .env("XDG_CONFIG_DIRS", tmp.path.join("sys"))
            .env("XDG_DATA_HOME", tmp.path.join("share"))
            .env("XDG_DATA_DIRS", tmp.path.join("empty_share"))
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("DISPLAY", &disp_str);
        nfua_common_rs::test_env::command_with_scale(&mut warm_cmd, "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_KEYBINDER_XFCONF", "files")
            .env("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"))
            .env(
                "NFUA_KEYBINDER_XKB",
                "rules=evdev;model=pc105;layout=de,fr,pl,ua;variant=;options=caps:menu",
            );
        let warm_out = warm_cmd.output().unwrap();
        assert!(
            warm_out.status.success(),
            "Cozy Warm 4-layout shot failed: {}",
            String::from_utf8_lossy(&warm_out.stderr)
        );
        assert!(fs::metadata(&warm_shot).unwrap().len() > 20_000);
        // Verify live Warm Cream top-left pixel (#faf5eb) in mapped window
        let mut warm_win_cmd = Command::new("prlimit");
        warm_win_cmd
            .args(["--core=1:1"])
            .arg(&bin)
            .args(["--standalone", "--group", "0"])
            .env_clear()
            .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
            .env("HOME", tmp.path.join("home"))
            .env("XDG_CONFIG_HOME", &cozy_cfg)
            .env("XDG_CONFIG_DIRS", tmp.path.join("sys"))
            .env("XDG_DATA_HOME", tmp.path.join("share"))
            .env("XDG_DATA_DIRS", tmp.path.join("empty_share"))
            .env("XDG_RUNTIME_DIR", &run_dir)
            .env("DISPLAY", &disp_str);
        nfua_common_rs::test_env::command_with_scale(&mut warm_win_cmd, "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_KEYBINDER_XFCONF", "files")
            .env("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"))
            .env(
                "NFUA_KEYBINDER_XKB",
                "rules=evdev;model=pc105;layout=de,fr,pl,ua;variant=;options=caps:menu",
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut warm_win = warm_win_cmd.spawn().unwrap();
        {
            use x11rb::connection::Connection;
            use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};
            let (wconn, wsnum) = x11rb::rust_connection::RustConnection::connect(Some(&disp_str)).unwrap();
            let wroot = wconn.setup().roots[wsnum].root;
            let mut found_w = 0u32;
            let wdl = Instant::now() + Duration::from_secs(5);
            while Instant::now() < wdl {
                if let Some(tree) = wconn.query_tree(wroot).ok().and_then(|c| c.reply().ok()) {
                    if let Some(&w) = tree.children.last() {
                        if let Some(attr) = wconn.get_window_attributes(w).ok().and_then(|c| c.reply().ok()) {
                            if attr.map_state == x11rb::protocol::xproto::MapState::VIEWABLE {
                                found_w = w;
                                break;
                            }
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            assert!(found_w != 0, "Warm Cream window failed to map on Xvfb");
            std::thread::sleep(Duration::from_millis(120));
            let pxw = wconn
                .get_image(ImageFormat::Z_PIXMAP, found_w, 6, 6, 1, 1, !0u32)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!(
                (pxw.data[2], pxw.data[1], pxw.data[0]),
                (0xfa, 0xf5, 0xeb),
                "Follow mode must pick up Warm Cream canvas (#faf5eb)"
            );
            unsafe {
                libc::kill(warm_win.id() as libc::pid_t, libc::SIGTERM);
            }
            let _ = warm_win.wait();
        }
        let dark_png = tmp.path.join("dark.png");
        let light_png = tmp.path.join("light.png");

        let mk_cmd = |theme: &str, out: &Path| {
            let mut c = Command::new("prlimit");
            c.args(["--core=1:1"])
                .arg(&bin)
                .args([
                    "--standalone",
                    "--layer",
                    "alt",
                    "--theme",
                    theme,
                    "--shot",
                ])
                .arg(out)
                .env_clear()
                .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                .env("HOME", tmp.path.join("home"))
                .env("XDG_CONFIG_HOME", tmp.path.join("config"))
                .env("XDG_CONFIG_DIRS", tmp.path.join("sys"))
                .env("XDG_DATA_HOME", tmp.path.join("share"))
                .env("XDG_DATA_DIRS", tmp.path.join("empty_share"))
                .env("XDG_RUNTIME_DIR", &run_dir)
                .env("DISPLAY", &disp_str);
            nfua_common_rs::test_env::command_with_scale(&mut c, "2")
                .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
                .env("NFUA_KEYBINDER_XFCONF", "files")
                .env("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"))
                .env(
                    "NFUA_KEYBINDER_XKB",
                    "rules=evdev;model=pc105;layout=us,ua;variant=;options=caps:menu,compose:menu",
                );
            c
        };

        {
            let o1 = mk_cmd("dark", &dark_png).output().unwrap();
            assert!(o1.status.success(), "dark shot failed: {}", String::from_utf8_lossy(&o1.stderr));
            assert!(fs::metadata(&dark_png).unwrap().len() > 20_000);

            let o2 = mk_cmd("light", &light_png).output().unwrap();
            assert!(o2.status.success(), "light shot failed: {}", String::from_utf8_lossy(&o2.stderr));
            assert!(fs::metadata(&light_png).unwrap().len() > 20_000);

            // Also verify --status and --list --json CLI contract
            let st = Command::new(&bin)
                .arg("--status")
                .env_clear()
                .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                .env("HOME", tmp.path.join("home"))
                .env("XDG_CONFIG_HOME", tmp.path.join("config"))
                .env("XDG_CONFIG_DIRS", tmp.path.join("sys"))
                .env("XDG_DATA_HOME", tmp.path.join("share"))
                .env("XDG_DATA_DIRS", tmp.path.join("empty_share"))
                .env("XDG_RUNTIME_DIR", &run_dir)
                .env("NFUA_KEYBINDER_XFCONF", "files")
                .env("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"))
                .env("NFUA_KEYBINDER_XKB", "rules=evdev;model=pc105;layout=us,ua;variant=;options=caps:menu")
                .env("NFUA_SHELL_THEME", "light")
                .output()
                .unwrap();
            assert!(st.status.success());
            let sv: Value = serde_json::from_slice(&st.stdout).unwrap();
            assert_eq!(sv["app"], "nfua-keybinder");
            assert_eq!(sv["theme"], "light");
            assert_eq!(sv["theme_has_light"], true);
            assert!(sv["bindings"].as_u64().unwrap() > 5);

            // Live interactive X11 test: launch window, send real XTest clicks & keys, close cleanly
            let mut app_cmd = Command::new("prlimit");
            app_cmd
                .args(["--core=1:1"])
                .arg(&bin)
                .args(["--standalone", "--layer", "alt", "--theme", "dark"])
                .env_clear()
                .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                .env("HOME", tmp.path.join("home"))
                .env("XDG_CONFIG_HOME", tmp.path.join("config"))
                .env("XDG_CONFIG_DIRS", tmp.path.join("sys"))
                .env("XDG_DATA_HOME", tmp.path.join("share"))
                .env("XDG_DATA_DIRS", tmp.path.join("empty_share"))
                .env("XDG_RUNTIME_DIR", &run_dir)
                .env("DISPLAY", &disp_str);
            nfua_common_rs::test_env::command_with_scale(&mut app_cmd, "2")
                .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
                .env("NFUA_KEYBINDER_XFCONF", "files")
                .env("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"))
                .env(
                    "NFUA_KEYBINDER_XKB",
                    "rules=evdev;model=pc105;layout=us,ua;variant=;options=caps:menu,compose:menu",
                )
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut app = app_cmd.spawn().unwrap();

            use x11rb::connection::Connection;
            use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};
            use x11rb::protocol::xtest::ConnectionExt as XTestExt;
            let (conn, snum) = x11rb::rust_connection::RustConnection::connect(Some(&disp_str)).unwrap();
            let root = conn.setup().roots[snum].root;

            // Wait for window to map
            let mut app_win = 0u32;
            let dl = Instant::now() + Duration::from_secs(5);
            while Instant::now() < dl {
                if let Some(tree) = conn.query_tree(root).ok().and_then(|c| c.reply().ok()) {
                    if let Some(&w) = tree.children.last() {
                        if let Some(attr) = conn.get_window_attributes(w).ok().and_then(|c| c.reply().ok()) {
                            if attr.map_state == x11rb::protocol::xproto::MapState::VIEWABLE {
                                app_win = w;
                                break;
                            }
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            assert!(app_win != 0, "live window failed to map on Xvfb");
            std::thread::sleep(Duration::from_millis(120));

            // Verify top-left pixel is DARK.bg (#090b10)
            let px0 = conn
                .get_image(ImageFormat::Z_PIXMAP, app_win, 6, 6, 1, 1, !0u32)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!((px0.data[2], px0.data[1], px0.data[0]), DARK.bg);

            // Send real XTest motion + click on Alt modifier pill (left column) & keyboard area
            let geom = conn.get_geometry(app_win).unwrap().reply().unwrap();
            let click_x = geom.x + 120;
            let click_y = geom.y + 620;
            let _ = conn.xtest_fake_input(6, 0, 0, root, click_x, click_y, 0);
            let _ = conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0);
            let _ = conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0);
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(120));
            // Process must still be alive & responsive after real X11 input
            assert!(app.try_wait().unwrap().is_none(), "app exited unexpectedly after XTest click");

            unsafe {
                libc::kill(app.id() as libc::pid_t, libc::SIGTERM);
            }
            let _ = app.wait();

            // Live Overlay toggle + STATUS + close test on private Xvfb
            let mut ov_cmd = Command::new("prlimit");
            ov_cmd
                .args(["--core=1:1"])
                .arg(&bin)
                .arg("--overlay")
                .env_clear()
                .env("PATH", env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
                .env("HOME", tmp.path.join("home"))
                .env("XDG_CONFIG_HOME", tmp.path.join("config"))
                .env("XDG_CONFIG_DIRS", tmp.path.join("sys"))
                .env("XDG_DATA_HOME", tmp.path.join("share"))
                .env("XDG_DATA_DIRS", tmp.path.join("empty_share"))
                .env("XDG_RUNTIME_DIR", &run_dir)
                .env("DISPLAY", &disp_str);
            nfua_common_rs::test_env::command_with_scale(&mut ov_cmd, "2")
                .env("NFUA_KEYBINDER_XFCONF", "files")
                .env("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"))
                .env("NFUA_KEYBINDER_XKB", "rules=evdev;model=pc105;layout=us,ua;variant=;options=caps:menu")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let ov = ov_cmd.spawn().unwrap();

            let mut ov_visible = false;
            let ov_dl = Instant::now() + Duration::from_secs(5);
            while Instant::now() < ov_dl {
                let s = Command::new(&bin)
                    .arg("--overlay-status")
                    .env_clear()
                    .env("XDG_RUNTIME_DIR", &run_dir)
                    .env("DISPLAY", &disp_str)
                    .output()
                    .unwrap();
                if let Ok(v) = serde_json::from_slice::<Value>(&s.stdout) {
                    if v["visible"] == json!(true) && v["painted"] == json!(true) {
                        assert_eq!(v["masked"], json!(true));
                        ov_visible = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            assert!(ov_visible, "overlay did not report visible+painted via --overlay-status");

            // Toggle overlay off with second --overlay invocation
            let tog = Command::new(&bin)
                .arg("--overlay")
                .env_clear()
                .env("XDG_RUNTIME_DIR", &run_dir)
                .env("DISPLAY", &disp_str)
                .output()
                .unwrap();
            assert!(tog.status.success());
            let ov_out = ov.wait_with_output().unwrap();
            assert!(ov_out.status.success());
            assert!(String::from_utf8_lossy(&ov_out.stdout).contains("overlay closed: toggle"));
        }
    });

    unsafe {
        libc::kill(xvfb_child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = xvfb_child.wait();
    if let Err(e) = res {
        std::panic::resume_unwind(e);
    }
}

#[test]
fn test_dynamic_xkb_discovery_sources_and_defaults() {
    let _g = env_lock();
    let tmp = TempDir::new("xkb_disc");
    let old_xkb = env::var(xkb::ENV_SPEC).ok();
    let old_disp = env::var("DISPLAY").ok();
    let old_cfg = env::var("XDG_CONFIG_HOME").ok();
    let old_etc = env::var(xkb::ENV_ETC_KEYBOARD).ok();

    // 1. Single-layout default fallback: isolated machine with no config yields ["us"], never "ua"
    env::remove_var(xkb::ENV_SPEC);
    env::remove_var("DISPLAY");
    env::remove_var(xkb::ENV_ETC_KEYBOARD);
    let iso_cfg = tmp.path.join("empty_cfg");
    fs::create_dir_all(&iso_cfg).unwrap();
    env::set_var("XDG_CONFIG_HOME", &iso_cfg);

    let dflt = xkb::query_names(None);
    assert_eq!(dflt.layouts(), vec!["us".to_string()]);
    assert_eq!(dflt.badges(), vec!["US".to_string()]);
    assert_eq!(dflt.origin, "default");

    // 2. Session keyboard.json discovery (isolated TempDir)
    let ses_dir = iso_cfg.join("nfua/session");
    fs::create_dir_all(&ses_dir).unwrap();
    fs::write(
        ses_dir.join("keyboard.json"),
        r#"{"layouts": ["de", "fr", "pl"], "variants": ["nodeadkeys", "", ""], "options": ["compose:menu"]}"#,
    )
    .unwrap();
    let ses = xkb::query_names(None);
    assert_eq!(ses.origin, "session");
    assert_eq!(ses.layouts(), vec!["de", "fr", "pl"]);
    assert_eq!(ses.variants(), vec!["nodeadkeys", "", ""]);
    assert_eq!(ses.badges(), vec!["DE", "FR", "PL"]);
    assert_eq!(ses.option_list(), vec!["compose:menu"]);

    // 3. Single layout in keyboard.json (`["jp"]` / `["us", "jp"]`)
    fs::write(ses_dir.join("keyboard.json"), r#"{"layouts": ["us", "jp"]}"#).unwrap();
    let usjp = xkb::query_names(None);
    assert_eq!(usjp.layouts(), vec!["us", "jp"]);
    assert_eq!(usjp.badges(), vec!["US", "JP"]);

    // 4. Xfce keyboard-layout.xml when keyboard.json is empty
    fs::remove_file(ses_dir.join("keyboard.json")).unwrap();
    let xfce_dir = iso_cfg.join("xfce4/xfconf/xfce-perchannel-xml");
    fs::create_dir_all(&xfce_dir).unwrap();
    fs::write(
        xfce_dir.join("keyboard-layout.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<channel name="keyboard-layout" version="1.0">
  <property name="Default" type="empty">
    <property name="XkbDisable" type="bool" value="false"/>
    <property name="XkbLayout" type="string" value="es,it,pt"/>
    <property name="XkbVariant" type="string" value=",,"/>
    <property name="XkbOptions" type="empty">
      <property name="Compose" type="string" value="compose:menu"/>
    </property>
  </property>
</channel>"#,
    )
    .unwrap();
    let xf = xkb::query_names(None);
    assert_eq!(xf.origin, "xfconf");
    assert_eq!(xf.layouts(), vec!["es", "it", "pt"]);
    assert_eq!(xf.badges(), vec!["ES", "IT", "PT"]);
    assert_eq!(xf.option_list(), vec!["compose:menu"]);

    // 5. /etc/default/keyboard override when Xfce XML is absent/disabled
    fs::remove_file(xfce_dir.join("keyboard-layout.xml")).unwrap();
    let etc_f = tmp.path.join("etc_keyboard");
    fs::write(
        &etc_f,
        "# system keyboard\nXKBMODEL=\"pc105\"\nXKBLAYOUT=\"gb,cz,tr\"\nXKBVARIANT=\"\"\nXKBOPTIONS=\"caps:menu\"\n",
    )
    .unwrap();
    env::set_var(xkb::ENV_ETC_KEYBOARD, &etc_f);
    let sys_s = xkb::query_names(None);
    assert_eq!(sys_s.origin, "system");
    assert_eq!(sys_s.layouts(), vec!["gb", "cz", "tr"]);
    assert_eq!(sys_s.badges(), vec!["GB", "CZ", "TR"]);

    // 6. Pure precedence & parser checks across all 6 sources
    let rules_bytes = b"evdev\0pc105\0se,no,dk,fi,pt\0,,,,\0compose:menu\0";
    let from_x11 = xkb::query_names_from(
        None,
        Some(rules_bytes),
        Some("layout: us,ua"),
        Some(r#"{"layouts":["de"]}"#),
        None,
        None,
    );
    assert_eq!(from_x11.origin, "display");
    // Capped at 4 XKB groups
    assert_eq!(from_x11.layouts(), vec!["se", "no", "dk", "fi"]);
    assert_eq!(from_x11.badges(), vec!["SE", "NO", "DK", "FI"]);

    let from_setxkb = xkb::query_names_from(
        None,
        None,
        Some("rules:      evdev\nmodel:      pc105\nlayout:     us,ua\nvariant:    ,\noptions:    caps:menu\n"),
        Some(r#"{"layouts":["de"]}"#),
        None,
        None,
    );
    assert_eq!(from_setxkb.origin, "display");
    assert_eq!(from_setxkb.layouts(), vec!["us", "ua"]);
    assert_eq!(from_setxkb.badges(), vec!["US", "UA"]);

    match old_xkb { Some(v) => env::set_var(xkb::ENV_SPEC, v), None => env::remove_var(xkb::ENV_SPEC) }
    match old_disp { Some(v) => env::set_var("DISPLAY", v), None => env::remove_var("DISPLAY") }
    match old_cfg { Some(v) => env::set_var("XDG_CONFIG_HOME", v), None => env::remove_var("XDG_CONFIG_HOME") }
    match old_etc { Some(v) => env::set_var(xkb::ENV_ETC_KEYBOARD, v), None => env::remove_var(xkb::ENV_ETC_KEYBOARD) }
}

#[test]
fn test_no_russian_layout_default_or_badge_ever() {
    for blocked in ["ru", "RU", "ru-RU", "ru_RU", "rus", "russian", "ru(winkeys)"] {
        assert!(layouts::is_blocked_layout(blocked), "{blocked} must be blocked");
        assert_eq!(layouts::layout_badge(blocked), "US");
        let s = xkb::Spec::new(None, None, Some(blocked), None, None);
        assert_eq!(s.layouts(), vec!["us".to_string()]);
        assert_ne!(layouts::fallback_key_legend(blocked, "AD01").unwrap().main, "Й");
        assert_eq!(layouts::fallback_key_legend(blocked, "AD01").unwrap().main, "Q");
    }

    // Strip `ru` cleanly while keeping aligned variants of remaining layouts
    let filtered = xkb::Spec::new(
        None,
        None,
        Some("us,ru,de,fr"),
        Some(",winkeys,nodeadkeys,oss"),
        None,
    );
    assert_eq!(filtered.layouts(), vec!["us", "de", "fr"]);
    assert_eq!(filtered.variants(), vec!["", "nodeadkeys", "oss"]);
    assert_eq!(filtered.badges(), vec!["US", "DE", "FR"]);

    // Input parsers never pass `ru` through
    assert_eq!(
        xkb::parse_rules_names_bytes(b"evdev\0pc105\0ru\0\0\0")
            .unwrap()
            .layouts(),
        vec!["us".to_string()]
    );
    assert_eq!(
        xkb::parse_keyboard_json(r#"{"layouts": ["ru", "pl"]}"#)
            .unwrap()
            .layouts(),
        vec!["pl".to_string()]
    );
    assert_eq!(
        xkb::parse_etc_default_keyboard("XKBLAYOUT=\"ru,es\"")
            .unwrap()
            .layouts(),
        vec!["es".to_string()]
    );

    // Verify Ukrainian (`ua`) legends never include Russian-only characters ('ы', 'э', 'ё', 'ъ')
    let spec = xkb::Spec::new(None, None, Some("us,ua"), None, None);
    let km = xkb::keymap(&spec).unwrap();
    let banned = ['ы', 'э', 'ё', 'ъ', 'Ы', 'Э', 'Ё', 'Ъ'];
    for &(key, _, _) in &[
        ("TLDE", "", ""), ("AE01", "", ""), ("AD01", "", ""), ("AD05", "", ""),
        ("AD07", "", ""), ("AD11", "", ""), ("AD12", "", ""), ("BKSL", "", ""),
        ("AC02", "", ""), ("AC11", "", ""), ("AB01", "", ""), ("AB07", "", ""),
        ("AB10", "", ""),
    ] {
        let live = kb_view::key_legend_for(key, Some(&km), 1, Some("ua"), None);
        let fb = layouts::fallback_key_legend("ua", key).unwrap();
        for txt in [&live.main, &live.shifted, &live.altgr, &fb.main, &fb.shifted, &fb.altgr] {
            assert!(
                !txt.chars().any(|c| banned.contains(&c)),
                "unexpected banned char on ua {key}: {txt:?}"
            );
        }
    }
}

#[test]
fn test_global_layout_badges_and_keycap_legends() {
    // 2-letter uppercase badges for all global languages
    for (code, expected) in [
        ("us", "US"), ("gb", "GB"), ("ua", "UA"), ("de", "DE"), ("fr", "FR"),
        ("es", "ES"), ("it", "IT"), ("pl", "PL"), ("pt", "PT"), ("br", "BR"),
        ("nl", "NL"), ("se", "SE"), ("no", "NO"), ("dk", "DK"), ("fi", "FI"),
        ("cz", "CZ"), ("hu", "HU"), ("ro", "RO"), ("tr", "TR"), ("gr", "GR"),
        ("el", "GR"), ("il", "HE"), ("he", "HE"), ("ara", "AR"), ("ar", "AR"),
        ("jp", "JP"), ("ja", "JP"), ("kr", "KR"), ("ko", "KR"), ("bg", "BG"),
        ("sk", "SK"), ("hr", "HR"), ("lt", "LT"), ("lv", "LV"), ("ee", "EE"),
    ] {
        assert_eq!(layouts::layout_badge(code), expected, "badge mismatch for {code}");
    }

    // Live XKB keymap check for multi-layout group switching: de, fr, pl
    let spec_dfp = xkb::Spec::new(None, None, Some("de,fr,pl"), None, None);
    let km_dfp = xkb::keymap(&spec_dfp).expect("compile de,fr,pl");
    assert_eq!(km_dfp.layout_codes, vec!["de", "fr", "pl"]);

    // Group 0: German QWERTZ (Y/Z swapped + Ü Ö Ä + ß + dead keys resolved!)
    assert_eq!(kb_view::key_label("AD06", Some(&km_dfp), 0, None), ("Z".into(), String::new()));
    assert_eq!(kb_view::key_label("AB01", Some(&km_dfp), 0, None), ("Y".into(), String::new()));
    assert_eq!(kb_view::key_label("AD11", Some(&km_dfp), 0, None), ("Ü".into(), String::new()));
    assert_eq!(kb_view::key_label("AC10", Some(&km_dfp), 0, None), ("Ö".into(), String::new()));
    assert_eq!(kb_view::key_label("AC11", Some(&km_dfp), 0, None), ("Ä".into(), String::new()));
    assert_eq!(kb_view::key_label("AE11", Some(&km_dfp), 0, None), ("ß".into(), "?".into()));
    assert_eq!(kb_view::key_label("TLDE", Some(&km_dfp), 0, None), ("^".into(), "°".into()));
    assert_eq!(kb_view::key_label("AE12", Some(&km_dfp), 0, None), ("´".into(), "`".into()));

    // Group 1: French AZERTY (Q/A, W/Z, M, é/2, dead ^/¨!)
    assert_eq!(kb_view::key_label("AD01", Some(&km_dfp), 1, None), ("A".into(), String::new()));
    assert_eq!(kb_view::key_label("AD02", Some(&km_dfp), 1, None), ("Z".into(), String::new()));
    assert_eq!(kb_view::key_label("AC01", Some(&km_dfp), 1, None), ("Q".into(), String::new()));
    assert_eq!(kb_view::key_label("AC10", Some(&km_dfp), 1, None), ("M".into(), String::new()));
    assert_eq!(kb_view::key_label("AB01", Some(&km_dfp), 1, None), ("W".into(), String::new()));
    assert_eq!(kb_view::key_label("AE02", Some(&km_dfp), 1, None), ("é".into(), "2".into()));
    assert_eq!(kb_view::key_label("AD11", Some(&km_dfp), 1, None), ("^".into(), "¨".into()));

    // Group 2: Polish QWERTY + AltGr diacritics
    assert_eq!(kb_view::key_label("AD01", Some(&km_dfp), 2, None), ("Q".into(), String::new()));
    assert_eq!(kb_view::key_label("AD06", Some(&km_dfp), 2, None), ("Y".into(), String::new()));
    assert_eq!(kb_view::key_label("AB01", Some(&km_dfp), 2, None), ("Z".into(), String::new()));
    assert_eq!(kb_view::key_legend_for("AC01", Some(&km_dfp), 2, None, None).altgr, "ą");
    assert_eq!(kb_view::key_legend_for("AC02", Some(&km_dfp), 2, None, None).altgr, "ś");
    assert_eq!(kb_view::key_legend_for("AB01", Some(&km_dfp), 2, None, None).altgr, "ż");

    // Live XKB keymap check for us, ua (ЙЦУКЕН + Ї Є Ґ І)
    let spec_ua = xkb::Spec::new(None, None, Some("us,ua"), None, None);
    let km_ua = xkb::keymap(&spec_ua).expect("compile us,ua");
    assert_eq!(kb_view::key_label("AD01", Some(&km_ua), 1, None).0, "Й");
    assert_eq!(kb_view::key_label("AD02", Some(&km_ua), 1, None).0, "Ц");
    assert_eq!(kb_view::key_label("AD03", Some(&km_ua), 1, None).0, "У");
    assert_eq!(kb_view::key_label("AD04", Some(&km_ua), 1, None).0, "К");
    assert_eq!(kb_view::key_label("AD05", Some(&km_ua), 1, None).0, "Е");
    assert_eq!(kb_view::key_label("AD06", Some(&km_ua), 1, None).0, "Н");
    assert_eq!(kb_view::key_label("AD12", Some(&km_ua), 1, None).0, "Ї");
    assert_eq!(kb_view::key_label("AC11", Some(&km_ua), 1, None).0, "Є");
    assert_eq!(kb_view::key_label("BKSL", Some(&km_ua), 1, None).0, "Ґ");
    assert_eq!(kb_view::key_label("AC02", Some(&km_ua), 1, None).0, "І");
    assert_eq!(kb_view::key_legend_for("AD07", Some(&km_ua), 1, None, None).altgr, "ґ");

    // Live XKB keymap check for us, jp and us, ar / he aliases
    let spec_jp = xkb::Spec::new(None, None, Some("us,jp"), None, None);
    let km_jp = xkb::keymap(&spec_jp).expect("compile us,jp");
    assert_eq!(kb_view::key_label("AD01", Some(&km_jp), 0, None).0, "Q");
    assert_eq!(kb_view::key_legend_for("AD01", Some(&km_jp), 1, None, None).altgr, "た");

    let spec_ar_he = xkb::Spec::new(None, None, Some("es,il,ara,kr"), None, None);
    let km_ar_he = xkb::keymap(&spec_ar_he).expect("compile es,il,ara,kr");
    assert_eq!(kb_view::key_label("AC10", Some(&km_ar_he), 0, None).0, "Ñ");
    assert_eq!(kb_view::key_label("AE12", Some(&km_ar_he), 0, None), ("¡".into(), "¿".into()));
    assert_eq!(kb_view::key_label("AD03", Some(&km_ar_he), 1, None).0, "ק");
    assert_eq!(kb_view::key_label("AD01", Some(&km_ar_he), 2, None).0, "ض");
    assert_eq!(kb_view::key_legend_for("AD01", Some(&km_ar_he), 3, None, None).altgr, "ㅂ");

    // Built-in offline fallback legends (when `keymap = None`) across all 29 global layouts
    for code in [
        "us", "gb", "ua", "de", "fr", "es", "it", "pl", "pt", "br", "nl",
        "se", "no", "dk", "fi", "cz", "hu", "ro", "tr", "gr", "il", "ara",
        "jp", "kr", "bg", "sk", "hr", "lt", "lv", "ee",
    ] {
        let q = kb_view::key_legend_for("AD01", None, 0, Some(code), None);
        assert!(!q.main.is_empty(), "missing fallback AD01 legend for {code}");
    }
    assert_eq!(kb_view::key_legend_for("AC11", None, 0, Some("tr"), None).main, "İ");
    assert_eq!(kb_view::key_legend_for("AD08", None, 0, Some("tr"), None).main, "I");
    assert_eq!(kb_view::key_legend_for("AD11", None, 0, Some("se"), None).main, "Å");
    assert_eq!(kb_view::key_legend_for("AC10", None, 0, Some("no"), None).main, "Ø");
    assert_eq!(kb_view::key_legend_for("AE02", None, 0, Some("cz"), None), kb_view::KeyLegend::new("ě", "2", ""));
    assert_eq!(kb_view::key_legend_for("AE03", None, 0, Some("gb"), None), kb_view::KeyLegend::new("3", "£", ""));
}

#[test]
fn test_cozy_warm_modern_colors_and_i18n() {
    let _g = env_lock();

    // 1. Warm Cream (Cozy Warm Light)
    let warm_cream: serde_json::Map<String, Value> = serde_json::from_value(json!({
        "apps": "light",
        "shell": "light",
        "ui_style": "modern",
        "accent": "#c85a32",
        "modern_palette": "titanium_neon",
        "modern_colors": {
            "canvas": "#faf5eb",
            "sidebar": "#efe8dc",
            "card": "#fffdf8",
            "card2": "#fcf9f2",
            "hover": "#e8dfd2",
            "border": "#dcd3c6",
            "border_strong": "#c1b5a5",
            "text": "#2c241e",
            "muted": "#645549"
        }
    }))
    .unwrap();
    let pal_wc = look::effective_palette_from(&warm_cream, None, Some("follow"), None);
    assert!(pal_wc.is_light);
    assert_eq!(pal_wc.bg, (0xfa, 0xf5, 0xeb));
    assert_eq!(pal_wc.board, (0xff, 0xfd, 0xf8));

    // 2. Latte Linen (Cozy Warm Light)
    let latte: serde_json::Map<String, Value> = serde_json::from_value(json!({
        "apps": "light",
        "ui_style": "modern",
        "accent": "#5e7a52",
        "modern_colors": {
            "canvas": "#f3ece1",
            "card": "#fcf8f2",
            "text": "#261e18",
            "muted": "#5d5045"
        }
    }))
    .unwrap();
    let pal_ll = look::effective_palette_from(&latte, None, Some("follow"), None);
    assert!(pal_ll.is_light);
    assert_eq!(pal_ll.bg, (0xf3, 0xec, 0xe1));

    // 3. Amber Dusk (Cozy Warm Dark)
    let amber_dusk: serde_json::Map<String, Value> = serde_json::from_value(json!({
        "apps": "dark",
        "ui_style": "modern",
        "accent": "#f59e0b",
        "modern_colors": {
            "canvas": "#1c1714",
            "card": "#26201b",
            "card2": "#322923",
            "text": "#fdf6ed",
            "muted": "#b4a393"
        }
    }))
    .unwrap();
    let pal_ad = look::effective_palette_from(&amber_dusk, None, Some("follow"), None);
    assert!(!pal_ad.is_light);
    assert_eq!(pal_ad.bg, (0x1c, 0x17, 0x14));
    assert_eq!(pal_ad.board, (0x26, 0x20, 0x1b));

    // WCAG contrast validation across all Cozy Warm palettes (board & key_bottom)
    for (pname, pal) in [("Warm Cream", pal_wc), ("Latte Linen", pal_ll), ("Amber Dusk", pal_ad)] {
        for (slot, col) in [
            ("text", pal.text),
            ("text_dim", pal.text_dim),
            ("text_count", pal.text_count),
            ("search", pal.search),
            ("conflict", pal.conflict),
            ("program", pal.program),
            ("shell", pal.shell),
            ("window", pal.window),
            ("remap", pal.remap),
        ] {
            let r_board = look::wcag_contrast_rgb(col, pal.board);
            let r_key = look::wcag_contrast_rgb(col, pal.key_bottom);
            assert!(r_board >= 4.5, "{pname}.{slot} on board = {r_board:.2} < 4.5");
            assert!(r_key >= 4.5, "{pname}.{slot} on key_bottom = {r_key:.2} < 4.5");
        }
    }

    // Explicit --theme dark / light overrides stay crisp DARK / LIGHT
    assert_eq!(look::effective_palette_from(&warm_cream, None, Some("follow"), Some("dark")), DARK);
    assert_eq!(look::effective_palette_from(&amber_dusk, None, Some("follow"), Some("light")), LIGHT);

    // i18n chrome labels: EN default compatible + UK / DE native
    let prev = i18n::active_locale();
    i18n::set_active_locale("en").unwrap();
    assert_eq!(
        ui::chrome_common_labels(),
        ["Search", "Apply", "Cancel", "Close", "Save", "Settings", "Reset", "Delete", "OK"]
    );
    assert_eq!(look::setting_text("light"), "Light");
    assert_eq!(look::setting_text("dark"), "Dark");

    i18n::set_active_locale("uk").unwrap();
    assert_eq!(
        ui::chrome_common_labels(),
        ["Пошук", "Застосувати", "Скасувати", "Закрити", "Зберегти", "Параметри", "Скинути", "Видалити", "Гаразд"]
    );
    assert_eq!(look::setting_text("light"), "Світла");
    assert_eq!(look::setting_text("dark"), "Темна");

    i18n::set_active_locale("de").unwrap();
    let de_labels = ui::chrome_common_labels();
    assert_eq!(de_labels[0], "Suchen");
    assert_eq!(de_labels[1], "Übernehmen");
    assert_eq!(de_labels[2], "Abbrechen");

    let _ = i18n::set_active_locale(&prev);
}

#[test]
fn test_laser43_cad_lock_remap_targets_import_dryrun_and_export_perms() {
    use std::os::unix::fs::PermissionsExt;

    let _g = env_lock();
    let tmp = TempDir::new("laser43");
    setup_isolated_fixture(&tmp.path);
    let prev_xkb = env::var("NFUA_KEYBINDER_XKB").ok();
    let prev_xf = env::var("NFUA_KEYBINDER_XFCONF").ok();
    let prev_cfg = env::var("XDG_CONFIG_HOME").ok();
    let prev_sys = env::var("XDG_CONFIG_DIRS").ok();
    let prev_data = env::var("XDG_DATA_HOME").ok();
    let prev_toml = env::var("NFUA_KEYBINDER_APPS_TOML").ok();
    let prev_auto = env::var("NFUA_AUTOMATION").ok();

    env::set_var("XDG_CONFIG_HOME", tmp.path.join("config"));
    env::set_var("XDG_CONFIG_DIRS", tmp.path.join("sys"));
    env::set_var("XDG_DATA_HOME", tmp.path.join("share"));
    env::set_var("NFUA_KEYBINDER_XFCONF", "session");
    env::set_var("NFUA_KEYBINDER_APPS_TOML", tmp.path.join("apps.toml"));
    env::set_var("NFUA_KEYBINDER_XKB", "rules=evdev;model=pc105;layout=us,ua;variant=;options=");

    // 1. Refuse XF86_* and Terminate_Server remap targets while keeping XF86Audio* working
    for bad in ["XF86_Switch_VT_1", "XF86_ClearGrab", "XF86_Ungrab", "Terminate_Server", "XF86PowerOff"] {
        assert!(!store::valid_remap("CAPS", bad), "{bad} must be rejected");
    }
    assert!(store::valid_remap("AC01", "XF86AudioMute"));

    // 2. Ctrl+Alt+Del lock enforced in profile validation & profile removal
    if !nfua_common_rs::session::cad_rebind_allowed() {
        let evil_prof = tmp.path.join("hijack_cad.json");
        fs::write(
            &evil_prof,
            serde_json::to_string(&json!({
                "format": 1,
                "xfconf": {"/commands/custom/<Primary><Alt>Delete": {"type": "string", "value": "xterm"}}
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(apply::read_profile(&evil_prof).is_err());

        // Attempting to drop existing CAD binding via profile omitting it MUST fail!
        let drop_cad_prof = json!({
            "format": 1,
            "xfconf": {}
        });
        assert!(apply::ops_for_profile(&drop_cad_prof).is_err());
        assert!(apply::check_cad_xfconf_change("/commands/custom/<Primary><Alt>Delete", None).is_err());
        assert!(apply::check_cad_xfconf_change("/commands/custom/<Primary><Alt>Delete", Some("")).is_err());
        assert!(apply::check_cad_xfconf_change("/commands/custom/<Primary><Alt>Delete", Some("nfua-cad --show")).is_ok());

        // Preserving CAD binding in profile succeeds
        let keep_cad_prof = json!({
            "format": 1,
            "xfconf": {"/commands/custom/<Primary><Alt>Delete": {"type": "string", "value": "nfua-cad --show"}}
        });
        assert!(apply::ops_for_profile(&keep_cad_prof).is_ok());
    }

    // 3. --export uses create_new + 0600 and refuses overwrite
    let exp_path = tmp.path.join("exported.json");
    assert_eq!(crate::dispatch(&["--export".into(), exp_path.to_string_lossy().into_owned()]), 0);
    let mode = fs::metadata(&exp_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(crate::dispatch(&["--export".into(), exp_path.to_string_lossy().into_owned()]), 1);

    // 4. --import defaults to dry-run without --yes (even when automation gate active)
    env::set_var("NFUA_AUTOMATION", "1");
    let benign_prof = tmp.path.join("benign.json");
    fs::write(
        &benign_prof,
        serde_json::to_string(&json!({
            "format": 1,
            "xfconf": {
                "/commands/custom/<Primary><Alt>Delete": {"type": "string", "value": "nfua-cad --show"},
                "/commands/custom/<Alt>z": {"type": "string", "value": "echo hi"}
            }
        }))
        .unwrap(),
    )
    .unwrap();
    // Dry-run returns 0 without applying (no Permission error from automation gate)
    assert_eq!(crate::dispatch(&["--import".into(), benign_prof.to_string_lossy().into_owned()]), 0);
    assert_eq!(crate::dispatch(&["--import".into(), benign_prof.to_string_lossy().into_owned(), "--yes".into()]), 1);

    match prev_auto { Some(v) => env::set_var("NFUA_AUTOMATION", v), None => env::remove_var("NFUA_AUTOMATION") }
    match prev_xkb { Some(v) => env::set_var("NFUA_KEYBINDER_XKB", v), None => env::remove_var("NFUA_KEYBINDER_XKB") }
    match prev_xf { Some(v) => env::set_var("NFUA_KEYBINDER_XFCONF", v), None => env::remove_var("NFUA_KEYBINDER_XFCONF") }
    match prev_cfg { Some(v) => env::set_var("XDG_CONFIG_HOME", v), None => env::remove_var("XDG_CONFIG_HOME") }
    match prev_sys { Some(v) => env::set_var("XDG_CONFIG_DIRS", v), None => env::remove_var("XDG_CONFIG_DIRS") }
    match prev_data { Some(v) => env::set_var("XDG_DATA_HOME", v), None => env::remove_var("XDG_DATA_HOME") }
    match prev_toml { Some(v) => env::set_var("NFUA_KEYBINDER_APPS_TOML", v), None => env::remove_var("NFUA_KEYBINDER_APPS_TOML") }
}

/// Restores the named variables when dropped (also on a failed assert).
struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl EnvRestore {
    fn save(keys: &[&'static str]) -> Self {
        Self(keys.iter().map(|k| (*k, env::var_os(k))).collect())
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (k, v) in &self.0 {
            match v {
                Some(v) => env::set_var(k, v),
                None => env::remove_var(k),
            }
        }
    }
}

#[test]
fn test_gate_display_parser_judges_the_real_target() {
    for (d, want) in [
        (":100", Some(100)),
        (":100.0", Some(100)),
        (":526", Some(526)),
        ("unix:161", Some(161)),
        ("unix:161.1", Some(161)),
        (":0", Some(0)),
        (":99", Some(99)),
        ("", None),
        (":", None),
        (":abc", None),
        (":100.", None),
        (":+100", None),
        (": 100", None),
        (":100x", None),
        ("/tmp/.X11-unix/X0:100", None),
        ("/tmp/.X11-unix/X0", None),
        ("unix:/tmp/.X11-unix/X0", None),
        ("host:100", None),
        ("localhost:100", None),
        ("tcp/localhost:100", None),
        ("unix/:100", None),
        ("[::1]:100", None),
        ("::100", None),
        (":99999999999999999999", None),
    ] {
        assert_eq!(gate::hidden_display_number(d), want, "{d:?}");
    }

    let _g = env_lock();
    let tmp = TempDir::new("gate-disp");
    let _env = EnvRestore::save(&["NFUA_AUTOMATION", "DBUS_SESSION_BUS_ADDRESS", "XDG_CONFIG_HOME", "DISPLAY"]);
    env::set_var("NFUA_AUTOMATION", "1");
    env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/private-test-bus");
    env::set_var("XDG_CONFIG_HOME", tmp.path.join("cfg"));
    for d in ["/tmp/.X11-unix/X0:100", "localhost:161", "unix:/tmp/.X11-unix/X0", ":0", ""] {
        env::set_var("DISPLAY", d);
        let (ok, why) = gate::writes_allowed(true);
        assert!(!ok, "{d:?} must not pass as a hidden screen");
        assert!(why.contains("not a hidden test screen"), "{why}");
    }
    env::set_var("DISPLAY", ":161");
    assert!(gate::writes_allowed(true).0);
}

#[test]
fn test_gate_real_bus_spellings_and_generic_refusal() {
    let _g = env_lock();
    let tmp = TempDir::new("gate-bus");
    let _env = EnvRestore::save(&["NFUA_AUTOMATION", "DBUS_SESSION_BUS_ADDRESS", "XDG_CONFIG_HOME", "DISPLAY"]);
    env::set_var("NFUA_AUTOMATION", "1");
    env::set_var("XDG_CONFIG_HOME", tmp.path.join("cfg"));
    let uid = unsafe { libc::getuid() };
    for bus in [
        format!("unix:path=/run/user/{uid}/bus"),
        format!("unix:path=/run/user/{uid}//bus"),
        format!("unix:path=/run/user/{uid}/./bus"),
        format!("unix:path=/run//user/{uid}/bus,guid=0123"),
        format!("unix:path=/tmp/private-test-bus;unix:path=/run/user/{uid}/./bus"),
        "unix:runtime=yes".to_string(),
        String::new(),
    ] {
        env::set_var("DBUS_SESSION_BUS_ADDRESS", &bus);
        let (ok, why) = gate::writes_allowed(false);
        assert!(!ok, "{bus:?} is the real bus");
        // The refusal names no environment variable, only the generic reason.
        assert!(why.starts_with("started from an automation session:"), "{why}");
        assert!(!why.contains("NFUA_AUTOMATION"), "{why}");
        for (k, _) in env::vars() {
            if k.len() > 3 && nfua_common_rs::agent_gate::is_agent_env_key(k.as_bytes()) {
                assert!(!why.contains(&k), "refusal leaks a variable name");
            }
        }
    }
    env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/private-test-bus,guid=1");
    assert!(gate::writes_allowed(false).0);
}

#[test]
fn test_reset_remaps_without_x_still_clears_files_and_autostart() {
    let _g = env_lock();
    let tmp = TempDir::new("reset-nox");
    let _env = EnvRestore::save(&[
        "NFUA_AUTOMATION",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_CONFIG_HOME",
        "XDG_CONFIG_DIRS",
        "XDG_DATA_HOME",
        "DISPLAY",
        "NFUA_KEYBINDER_XFCONF",
        "NFUA_KEYBINDER_XKB",
    ]);
    env::set_var("NFUA_AUTOMATION", "1");
    env::set_var("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/private-test-bus-nfua-kb");
    env::set_var("XDG_CONFIG_HOME", tmp.path.join("config"));
    env::set_var("XDG_CONFIG_DIRS", tmp.path.join("sys"));
    env::set_var("XDG_DATA_HOME", tmp.path.join("share"));
    env::set_var("NFUA_KEYBINDER_XFCONF", "session");
    env::set_var("NFUA_KEYBINDER_XKB", "rules=evdev;model=pc105;layout=us,ua;variant=;options=");
    // A hidden display number where no server runs: X is unreachable, as from a text console
    // after the X server died.
    let dead = ":16999";
    assert!(!Path::new("/tmp/.X11-unix/X16999").exists());
    env::set_var("DISPLAY", dead);

    let mut rem = BTreeMap::new();
    rem.insert("CAPS".to_string(), "Menu".to_string());
    store::write_remaps(&rem).unwrap();
    store::write_file(&store::autostart_path(), Some(&store::autostart_text())).unwrap();

    // Adding a remap needs the live keyboard map: without X it is rolled back whole.
    let mut more = rem.clone();
    more.insert("SCLK".to_string(), "Delete".to_string());
    assert!(apply::run(&apply::remap_ops(&more), "add a remap", "red", false).is_err());
    assert_eq!(store::read_remaps(), rem, "failed add rolled back");
    assert!(store::autostart_path().exists());

    // Clearing them is the recovery path: files and the sign-in entry go even without X.
    let e = apply::reset_remaps().expect("reset works without X");
    assert!(store::read_remaps().is_empty());
    assert!(!store::autostart_path().exists(), "sign-in entry removed");
    let why = apply::x_reload_error(&e).expect("the step says the live map was not reloaded");
    assert!(!why.is_empty());
    let sym = fs::read_to_string(store::symbols_dir().join("symbols/nfua-keybinder")).unwrap();
    assert!(!sym.contains("key <CAPS>"), "symbols cleared too");
    // No temp files are left next to the durable writes.
    for dir in [store::folder(), store::symbols_dir().join("symbols")] {
        for ent in fs::read_dir(&dir).unwrap().flatten() {
            assert!(!ent.file_name().to_string_lossy().contains(".tmp"), "{:?}", ent.path());
        }
    }

    // The same through the command. In an automation session a reset with no display at all is
    // still refused (only a hidden screen is a stand-in); with the dead hidden display it runs.
    store::write_remaps(&rem).unwrap();
    store::write_file(&store::autostart_path(), Some(&store::autostart_text())).unwrap();
    env::remove_var("DISPLAY");
    assert_eq!(crate::write_command("--reset-remaps", &["--reset-remaps".into()]), 1);
    assert_eq!(store::read_remaps(), rem, "refused: nothing touched");
    env::set_var("DISPLAY", dead);
    assert_eq!(crate::write_command("--reset-remaps", &["--reset-remaps".into()]), 0);
    assert!(store::read_remaps().is_empty());
    assert!(!store::autostart_path().exists());
    env::remove_var("DISPLAY");

    // Loading remaps with no display fails at once instead of waiting.
    store::write_remaps(&rem).unwrap();
    let t0 = std::time::Instant::now();
    assert_eq!(crate::cmd_apply_remaps(false), 1);
    env::set_var("DISPLAY", dead);
    assert_eq!(crate::cmd_apply_remaps(false), 1, "unreachable X is an error");
    assert!(t0.elapsed() < std::time::Duration::from_secs(5), "{:?}", t0.elapsed());
}

#[test]
fn test_journal_ids_stay_unique_under_parallel_writers() {
    let _g = env_lock();
    let tmp = TempDir::new("journal-par");
    let _env = EnvRestore::save(&["XDG_CONFIG_HOME"]);
    env::set_var("XDG_CONFIG_HOME", tmp.path.join("config"));
    let threads: Vec<_> = (0..8)
        .map(|t| {
            std::thread::spawn(move || {
                for i in 0..10 {
                    let mut e = serde_json::Map::new();
                    e.insert("what".into(), json!(format!("t{t} #{i}")));
                    e.insert("ops".into(), json!([]));
                    journal::add(e).unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let es = journal::entries();
    assert_eq!(es.len(), 80, "every line whole");
    let mut ids: Vec<u64> = es.iter().map(|e| e["id"].as_u64().unwrap()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids, (1..=80).collect::<Vec<_>>());
}

#[test]
fn test_tool_runs_are_time_limited() {
    let t0 = std::time::Instant::now();
    let r = xkbapply::run_cmd_within("sleep", &["30".into()], None, std::time::Duration::from_millis(300));
    assert!(r.unwrap_err().contains("did not finish"));
    assert!(t0.elapsed() < std::time::Duration::from_secs(4), "{:?}", t0.elapsed());
    let ok = xkbapply::run_cmd_within("cat", &[], Some("hello"), std::time::Duration::from_secs(5)).unwrap();
    assert_eq!(ok.stdout, b"hello");
}

#[test]
fn test_json_only_shapes_other_commands() {
    let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(crate::lists_bindings(&a(&["--json"])));
    assert!(crate::lists_bindings(&a(&["--list"])));
    assert!(crate::lists_bindings(&a(&["--json", "--layer", "alt"])));
    for cmd in [
        &["--import", "f.json", "--json"][..],
        &["--status", "--json"],
        &["--changes", "--json"],
        &["--plan", "Alt+K=none", "--json"],
        &["--export", "x.json", "--json"],
    ] {
        assert!(!crate::lists_bindings(&a(cmd)), "{cmd:?}");
    }
}

#[test]
fn test_rectf_snap_edges_eliminates_fractional_hidpi_seams() {
    for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
        let header = crate::draw::RectF::new(10.0 * scale, 100.0 * scale, 501.0 * scale, 25.0 * scale);
        let body = crate::draw::RectF::new(
            header.x,
            header.bottom(),
            header.w,
            151.0 * scale,
        );
        let full = crate::draw::RectF::new(header.x, header.y, header.w, header.h + body.h);
        let (hx, hy, hw, hh) = header.snap_edges();
        let (bx, by, bw, bh) = body.snap_edges();
        let (fx, fy, fw, fh) = full.snap_edges();
        assert_eq!(hx, bx, "scale={scale}");
        assert_eq!(hw, bw, "scale={scale}");
        assert_eq!(hy + hh, by, "zero vertical seam between header and body at scale={scale}");
        assert_eq!((fx, fy, fw, fh), (hx, hy, hw, hh + bh), "scale={scale}");
        let caret_w = scale.round().max(1.0) as i32;
        assert!(caret_w >= 1 && (scale < 1.5 || caret_w >= 2), "scale={scale} caret_w={caret_w}");
    }
}

#[test]
fn scale_change_updates_window_scale_and_wiring() {
    use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
    let mut ws = WindowScale::detached(1, 2.0);
    for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
        let ch = ws
            .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
            .expect("scale change");
        assert!((ch.new - want).abs() < 1e-4);
        let min_w = (960.0 * ch.new).round() as u32;
        let min_h = (560.0 * ch.new).round() as u32;
        assert_eq!(min_w, (960.0 * want).round() as u32);
        assert_eq!(min_h, (560.0 * want).round() as u32);
    }
    let src = include_str!("ui.rs");
    assert!(src.contains("WindowScale::attach(&conn, win.root, win.window, scale)"));
    assert!(src.contains("win_scale.on_event(&conn, &ev)"));
}
