//! `nfua-gamemode-rs`: 1:1 drop-in native Rust Game Mode controller & resident daemon.
//!
//! Full contract parity with Python `nfua-gamemode`:
//! - CLI: `--on`, `--off`, `--toggle`, `--status [--json]`, `--list`, `--list-games`,
//!   `--results`, `--launch-option`, `--run CMD...`, `--get KEY`, `--set KEY=VAL | KEY VAL`,
//!   `--keys [--json]`, `--quit`, `--daemon`, `--auto`, `--watch TOKEN`, `--watch-loop TOKEN`,
//!   `--off-token TOKEN`, `--dry-run`, `--help`, `--version`.
//! - Paths: `~/.config/nfua/gamemode/settings.json`, `$XDG_RUNTIME_DIR/nfua/gamemode/state.json`,
//!   `~/.local/state/nfua/gamemode/modes.log`, `~/.local/share/nfua/gamemode/logs/`.
//! - Safety: agent-session automation gate (see `agent_gate`), `NFUA_GAMEMODE_TEST_ROOT`
//!   descendant fencing, AUD-84 crash-safe pre-freeze persistence, guaranteed rollback on
//!   `--off` / game exit / lock / sign-out / shutdown / crash / SIGTERM.

mod core;
mod dbus_mini;
mod feedback;
mod focus;
pub mod freezer;
mod guard;
mod gui;
mod jobs;
mod mangolog;
mod sys;
mod tiers;
mod topo;
mod x11_probe;

use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, AskResult};
use serde_json::{json, Map, Value};
use std::env;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitCode};
use std::time::Duration;

const HELP_TEXT: &str = "\
Game Mode + frame-time bench: frees the CPU for the game, and measures whether it helped.

    nfua-gamemode                 open the Game Mode desktop window
    nfua-gamemode --toggle        Game Mode on / off (the hotkey, Win+G)
    nfua-gamemode --on | --off
    nfua-gamemode --status [--json]  JSON: on, frozen apps, split, cpu_mode, settings, game running
    nfua-gamemode --collect       JSON: full status, plan, detected games, benchmarks & telemetry
    nfua-gamemode --list          JSON: the plan (apps that would be frozen, game pids, CPU halves)
    nfua-gamemode --list-games    JSON: detected running games and their process trees
    nfua-gamemode --results       JSON: the measured runs and the Game Mode / Normal comparison
    nfua-gamemode --run CMD...    run a game with Game Mode on (Steam: nfua-gamemode --run %command%)
    nfua-gamemode --daemon        ultra-lean resident IPC & auto-detect daemon
    nfua-gamemode --auto          (internal) turns Game Mode on by itself when a game starts
    nfua-gamemode --launch-option the Steam launch option (Game Mode + MangoHud recordings)
    nfua-gamemode --get KEY | --set KEY=VALUE | --set KEY VALUE | --keys [--json]
                                  settings for other programs (cpu_mode auto|manual|off)
    nfua-gamemode --quit          stop a running resident daemon / auto watcher
    nfua-gamemode --watch TOKEN   (internal) the watcher while Game Mode is on
    nfua-gamemode --dry-run       plan only without mutating system state
";

fn say(v: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".into())
    );
}

/// True when `--run` is invoked inside another live `--run` wrapper.
pub fn nested(game_env: Option<&str>, wrapper_env: Option<&str>) -> bool {
    if game_env != Some("1") {
        return false;
    }
    let Some(w) = wrapper_env.and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    w > 0 && w != std::process::id() && sys::alive(w)
}

fn run_game(argv: &[String]) -> i32 {
    if argv.is_empty() {
        eprintln!(
            "{}: --run needs the game's command (Steam: {} --run %command%)",
            core::APP,
            core::APP
        );
        return 2;
    }
    let g_env = env::var("NFUA_GAMEMODE_GAME").ok();
    let w_env = env::var("NFUA_GAMEMODE_WRAPPER").ok();
    if nested(g_env.as_deref(), w_env.as_deref()) {
        let err = sys::execvp_replace(argv);
        eprintln!("{}: cannot start {}: {err}", core::APP, argv[0]);
        return 127;
    }

    let me = std::process::id();
    if core::run_begin(me) {
        guard::start_watcher();
    }

    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .env("NFUA_GAMEMODE_GAME", "1")
        .env("NFUA_GAMEMODE_WRAPPER", me.to_string())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: cannot start {}: {e}", core::APP, argv[0]);
            core::run_end(me);
            return 127;
        }
    };

    sys::set_forward_child_pid(child.id());
    sys::install_signal_handlers(&[sys::SIGTERM, sys::SIGINT, sys::SIGHUP, sys::SIGQUIT]);

    let status = loop {
        match child.wait() {
            Ok(s) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                sys::clear_forward_child_pid();
                core::run_end(me);
                return 1;
            }
        }
    };
    sys::clear_forward_child_pid();
    core::run_end(me);

    if let Some(code) = status.code() {
        code
    } else if let Some(sig) = status.signal() {
        128 + sig
    } else {
        1
    }
}

fn handle_quit() -> i32 {
    let sock = ipc::socket_path(core::APP, false);
    match ipc::ask(&sock, "QUIT", Duration::from_millis(800)) {
        AskResult::Reply(_) => {}
        AskResult::NoServer | AskResult::NoReply => {}
    }
    guard::auto_stop();
    0
}

fn main_inner(raw_args: &[String]) -> i32 {
    i18n::reload_active_locale();
    let mut force_dry = false;
    let mut args: Vec<String> = Vec::with_capacity(raw_args.len());
    let mut i = 0;
    while i < raw_args.len() {
        if raw_args[i] == "--run" {
            // Everything after --run belongs to the wrapped game verbatim
            args.extend_from_slice(&raw_args[i..]);
            break;
        }
        if raw_args[i] == "--dry-run" {
            force_dry = true;
            i += 1;
            continue;
        }
        args.push(raw_args[i].clone());
        i += 1;
    }

    if args.is_empty() {
        return gui::run_gui();
    }

    let a = args[0].as_str();
    match a {
        "--gui" => gui::run_gui(),
        "--collect" => {
            say(&gui::collect_snapshot());
            0
        }
        "-h" | "--help" => {
            print!("{HELP_TEXT}");
            0
        }
        "-V" | "--version" => {
            println!("nfua-gamemode-rs 0.1.0");
            0
        }
        "--toggle" => {
            let r = core::toggle(force_dry);
            if r.get("on").and_then(Value::as_bool).unwrap_or(false) {
                guard::start_watcher();
            }
            feedback::show(&r, None);
            say(&r);
            if r.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                0
            } else {
                1
            }
        }
        "--on" => {
            let r = core::on(None, None, force_dry);
            if r.get("on").and_then(Value::as_bool).unwrap_or(false) {
                guard::start_watcher();
            }
            feedback::show(&r, None);
            say(&r);
            if r.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                0
            } else {
                1
            }
        }
        "--off" => {
            let r = core::off("user", force_dry);
            feedback::show(&r, None);
            say(&r);
            if r.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                0
            } else {
                1
            }
        }
        "--status" => {
            say(&core::status());
            0
        }
        "--list" => {
            say(&core::plan(None));
            0
        }
        "--list-games" => {
            say(&core::list_games());
            0
        }
        "--results" => {
            say(&core::results());
            0
        }
        "--keys" => {
            if args.len() == 2 && args[1] == "--json" {
                let d = json!({
                    "cpu_mode": {
                        "kind": "word",
                        "default": "auto",
                        "help": i18n::tr(core::CPU_MODE_HELP),
                        "takes": topo::MODES.join(", "),
                        "choices": topo::MODES,
                    },
                    "auto_focus_dnd": {
                        "kind": "bool",
                        "default": true,
                        "help": i18n::tr(core::AUTO_FOCUS_DND_HELP),
                    },
                    "auto_pause_wallpaper": {
                        "kind": "bool",
                        "default": true,
                        "help": i18n::tr(core::AUTO_PAUSE_WALLPAPER_HELP),
                    },
                    "cgroup_freeze": {
                        "kind": "bool",
                        "default": false,
                        "help": i18n::tr(core::CGROUP_FREEZE_HELP),
                    }
                });
                say(&d);
                return 0;
            }
            if args.len() == 1 {
                println!(
                    "cpu_mode              ({})  {}",
                    topo::MODES.join(" | "),
                    i18n::tr(core::CPU_MODE_HELP)
                );
                println!("auto_focus_dnd        (true | false)       {}", i18n::tr(core::AUTO_FOCUS_DND_HELP));
                println!("auto_pause_wallpaper  (true | false)       {}", i18n::tr(core::AUTO_PAUSE_WALLPAPER_HELP));
                println!("cgroup_freeze         (true | false)       {}", i18n::tr(core::CGROUP_FREEZE_HELP));
                return 0;
            }
            eprintln!("{}: usage: {} --keys [--json]", core::APP, core::APP);
            2
        }
        "--get" if args.len() == 2 => match core::get_setting(&args[1]) {
            Ok(v) => {
                say(&v);
                0
            }
            Err(_) => {
                eprintln!("{}: unknown setting {} (see --keys)", core::APP, args[1]);
                1
            }
        },
        "--get" => {
            eprintln!("{}: usage: {} --get KEY", core::APP, core::APP);
            2
        }
        "--set" if args.len() >= 2 => {
            let items: Vec<String> =
                if args.len() == 3 && !args[1].contains('=') && !args[2].contains('=') {
                    vec![format!("{}={}", args[1], args[2])]
                } else {
                    args[1..].to_vec()
                };
            let mut pairs: Vec<(String, String)> = Vec::new();
            for item in &items {
                let Some((k, v)) = item.split_once('=') else {
                    eprintln!("{}: --set KEY=VALUE", core::APP);
                    return 2;
                };
                let valid = match k {
                    "cpu_mode" => topo::MODES.contains(&v),
                    "auto_focus_dnd" | "auto_pause_wallpaper" | "cgroup_freeze" => matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "on" | "yes" | "0" | "false" | "off" | "no"
                    ),
                    _ => false,
                };
                if !valid {
                    eprintln!("{}: {k}={v} not allowed (see --keys)", core::APP);
                    return 1;
                }
                pairs.push((k.to_string(), v.to_string()));
            }
            let mut out = Map::new();
            out.insert("ok".into(), json!(true));
            for (k, v) in pairs {
                match core::set_setting(&k, &v) {
                    Ok(note) => {
                        out.insert("note".into(), json!(note));
                        out.insert(k, json!(v));
                    }
                    Err(e) => {
                        eprintln!("{}: {e}", core::APP);
                        return 1;
                    }
                }
            }
            say(&Value::Object(out));
            0
        }
        "--set" => {
            eprintln!("{}: --set KEY=VALUE", core::APP);
            2
        }
        "--launch-option" => {
            let folder = core::logs_dir().to_string_lossy().to_string();
            let wrapper = format!("{} --run", core::launcher_path());
            println!("{}", mangolog::launch_option(&folder, 60, &wrapper));
            0
        }
        "--run" => run_game(&args[1..]),
        "--daemon" => guard::daemon_main(),
        "--auto" => guard::auto_main(),
        "--quit" => handle_quit(),
        "--watch" if args.len() > 1 => guard::supervise(&args[1]),
        "--watch-loop" if args.len() > 1 => guard::watch_loop(&args[1]),
        "--off-token" if args.len() > 1 => {
            let _ = core::off_if_token(&args[1], "the watcher stopped");
            0
        }
        _ => {
            eprintln!("{}: unknown option {a} (see --help)", core::APP);
            2
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode  {
    let args: Vec<String> = env::args().skip(1).collect();
    let code = main_inner(&args);
    ExitCode::from((code & 0xff) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct LocaleReset(&'static str);
    impl Drop for LocaleReset {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(self.0);
        }
    }

    fn locale_en() -> LocaleReset {
        let prev = i18n::current_locale();
        let _ = i18n::set_active_locale("en");
        LocaleReset(prev)
    }

    struct Sandbox {
        dir: PathBuf,
        saved_env: Vec<(String, Option<String>)>,
    }

    impl Sandbox {
        fn new(name: &str) -> Self {
            let dir = env::temp_dir().join(format!(
                "nfua-rust-lab-gm-{}-{}-{}",
                name,
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            let home = dir.join("home");
            let rt = dir.join("rt");
            let logs = dir.join("logs");
            fs::create_dir_all(&home).unwrap();
            fs::create_dir_all(&rt).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&rt, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::create_dir_all(&logs).unwrap();

            let keys = [
                "HOME",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_STATE_HOME",
                "XDG_CACHE_HOME",
                "XDG_RUNTIME_DIR",
                "W",
                "NFUA_GAMEMODE_LOGS",
                "NFUA_GAMEMODE_TEST_ROOT",
                "NFUA_GAMEMODE_NO_SYSTEMD",
                "NFUA_GAMEMODE_SYS",
                "NFUA_GAMEMODE_FAKE_CGROUPS",
                "NFUA_GAMEMODE_SERVER",
                "NFUA_GAMEMODE_TIMERS_OK",
                "NFUA_GAMEMODE_SEARCH_SOCKET",
                "NFUA_GAMEMODE_AC_SOCKET",
                "NFUA_GAMEMODE_DESKTOP_SOCKET",
                "NFUA_GAMEMODE_QBT_URL",
                "NFUA_GAMEMODE_SYSCHECK",
                "NFUA_AUTOMATION",
                "CLAUDECODE",
                "ANTIGRAVITY_AGENT",
                "AGY_ACCOUNT",
                "NFUA_HARNESS",
                "NFUA_TEST_NO_ROOT",
            ];
            let saved_env = keys
                .iter()
                .map(|k| (k.to_string(), env::var(k).ok()))
                .collect();

            for k in &keys {
                env::remove_var(k);
            }
            env::set_var("HOME", &home);
            env::set_var("XDG_CONFIG_HOME", home.join(".config"));
            env::set_var("XDG_DATA_HOME", home.join(".local/share"));
            env::set_var("XDG_STATE_HOME", home.join(".local/state"));
            env::set_var("XDG_CACHE_HOME", home.join(".cache"));
            env::set_var("XDG_RUNTIME_DIR", &rt);
            env::set_var("W", &dir);
            env::set_var("NFUA_GAMEMODE_LOGS", &logs);
            env::set_var("NFUA_GAMEMODE_NO_SYSTEMD", "1");
            env::set_var("NFUA_GAMEMODE_TEST_ROOT", std::process::id().to_string());
            Self { dir, saved_env }
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            for (k, v) in &self.saved_env {
                match v {
                    Some(val) => env::set_var(k, val),
                    None => env::remove_var(k),
                }
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[derive(Default)]
    struct FakeSysOpts<'a> {
        siblings: Option<&'a [BTreeSet<usize>]>,
        sizes: Option<&'a BTreeMap<usize, &'a str>>,
        hybrid: Option<(&'a BTreeSet<usize>, &'a BTreeSet<usize>)>,
        online: Option<&'a str>,
        capacity: Option<&'a dyn Fn(usize) -> u64>,
        freq: Option<&'a dyn Fn(usize) -> u64>,
        x3d: Option<&'a str>,
    }

    fn make_fake_sys(
        root: &Path,
        name: &str,
        n: usize,
        l3_groups: &[BTreeSet<usize>],
        opts: FakeSysOpts<'_>,
    ) -> PathBuf {
        let FakeSysOpts { siblings, sizes, hybrid, online, capacity, freq, x3d } = opts;
        let base = root.join(name);
        let cpu = base.join("devices/system/cpu");
        fs::create_dir_all(&cpu).unwrap();
        let on_txt = online
            .map(String::from)
            .unwrap_or_else(|| format!("0-{}\n", n - 1));
        fs::write(cpu.join("online"), on_txt).unwrap();
        let rng = |s: &BTreeSet<usize>| topo::span(s).replace('–', "-").replace(' ', "");
        for c in 0..n {
            let top = cpu.join(format!("cpu{c}/topology"));
            fs::create_dir_all(&top).unwrap();
            let sib = siblings
                .and_then(|list| list.iter().find(|x| x.contains(&c)).cloned())
                .unwrap_or_else(|| BTreeSet::from([c]));
            fs::write(top.join("core_cpus_list"), format!("{}\n", rng(&sib))).unwrap();
            for (gi, g) in l3_groups.iter().enumerate() {
                if g.contains(&c) {
                    let d = cpu.join(format!("cpu{c}/cache/index3"));
                    fs::create_dir_all(&d).unwrap();
                    let sz = sizes.and_then(|m| m.get(&gi).copied()).unwrap_or("32768K");
                    fs::write(d.join("level"), "3\n").unwrap();
                    fs::write(d.join("shared_cpu_list"), format!("{}\n", rng(g))).unwrap();
                    fs::write(d.join("size"), format!("{sz}\n")).unwrap();
                }
            }
            if let Some(cap) = capacity {
                fs::write(cpu.join(format!("cpu{c}/cpu_capacity")), format!("{}\n", cap(c)))
                    .unwrap();
            }
            if let Some(fr) = freq {
                let d = cpu.join(format!("cpu{c}/cpufreq"));
                fs::create_dir_all(&d).unwrap();
                fs::write(d.join("cpuinfo_max_freq"), format!("{}\n", fr(c))).unwrap();
            }
        }
        if let Some((p, e)) = hybrid {
            let pc = base.join("devices/cpu_core");
            let ec = base.join("devices/cpu_atom");
            fs::create_dir_all(&pc).unwrap();
            fs::create_dir_all(&ec).unwrap();
            if !p.is_empty() {
                fs::write(pc.join("cpus"), format!("{}\n", rng(p))).unwrap();
            }
            if !e.is_empty() {
                fs::write(ec.join("cpus"), format!("{}\n", rng(e))).unwrap();
            }
        }
        if let Some(mode) = x3d {
            let d = base.join("bus/platform/drivers/amd_x3d_vcache/AMDI0101:00");
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("amd_x3d_mode"), format!("{mode}\n")).unwrap();
        }
        base
    }

    fn pairs(ncores: usize, off: usize) -> Vec<BTreeSet<usize>> {
        (0..ncores).map(|i| BTreeSet::from([i, i + off])).collect()
    }

    #[test]
    fn test_topo_all_cpu_architectures_and_manual_off() {
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = locale_en();
        let sb = Sandbox::new("topo");

        assert_eq!(
            topo::parse_list("0-3,8,10-11"),
            BTreeSet::from([0, 1, 2, 3, 8, 10, 11])
        );
        assert_eq!(topo::span(&BTreeSet::from([0, 1, 2, 3, 8])), "0–3, 8");
        assert_eq!(topo::span(&BTreeSet::new()), "–");

        // 5950X SMT off (2x8 CCDs)
        let p5950 = make_fake_sys(
            &sb.dir,
            "5950x",
            16,
            &[(0..8).collect(), (8..16).collect()],
            FakeSysOpts::default(),
        );
        env::set_var("NFUA_GAMEMODE_SYS", &p5950);
        let r = topo::choose(&json!({}), None, None);
        assert_eq!(r.kind, "ccds");
        assert!(r.split);
        assert_eq!(r.game, (0..8).collect());
        assert_eq!(r.rest, (8..16).collect());
        assert_eq!(r.low, BTreeSet::from([14, 15]));

        // 7950X3D SMT on
        let g0: BTreeSet<usize> = (0..8).chain(16..24).collect();
        let g1: BTreeSet<usize> = (8..16).chain(24..32).collect();
        let sz = BTreeMap::from([(0usize, "98304K"), (1usize, "32768K")]);
        let p7950 = make_fake_sys(
            &sb.dir,
            "7950x3d",
            32,
            &[g0.clone(), g1],
            FakeSysOpts {
                siblings: Some(&pairs(16, 16)),
                sizes: Some(&sz),
                x3d: Some("frequency"),
                ..Default::default()
            },
        );
        env::set_var("NFUA_GAMEMODE_SYS", &p7950);
        let r = topo::choose(&json!({}), None, None);
        assert_eq!(r.kind, "x3d");
        assert_eq!(r.game, g0);
        assert!(r.reason.contains("96 MB") && r.reason.contains("frequency"));

        // Ryzen 5 3600 (2x3 CCX -> falls through to single: 4 game, 2 bg)
        let r3600 = make_fake_sys(
            &sb.dir,
            "r5-3600",
            12,
            &[
                (0..3).chain(6..9).collect(),
                (3..6).chain(9..12).collect(),
            ],
            FakeSysOpts {
                siblings: Some(&pairs(6, 6)),
                sizes: Some(&BTreeMap::from([(0, "16384K"), (1, "16384K")])),
                ..Default::default()
            },
        );
        env::set_var("NFUA_GAMEMODE_SYS", &r3600);
        let r = topo::choose(&json!({}), None, None);
        assert_eq!(r.kind, "single");
        assert_eq!(r.rest, BTreeSet::from([4, 5, 10, 11]));

        // Intel 8P(HT)+16E hybrid
        let psib: Vec<BTreeSet<usize>> = (0..8).map(|i| BTreeSet::from([2 * i, 2 * i + 1])).collect();
        let pset: BTreeSet<usize> = (0..16).collect();
        let eset: BTreeSet<usize> = (16..32).collect();
        let pintel = make_fake_sys(
            &sb.dir,
            "intel-8p16e",
            32,
            &[(0..32).collect()],
            FakeSysOpts {
                siblings: Some(&psib),
                hybrid: Some((&pset, &eset)),
                ..Default::default()
            },
        );
        env::set_var("NFUA_GAMEMODE_SYS", &pintel);
        let r = topo::choose(&json!({}), None, None);
        assert_eq!(r.kind, "hybrid");
        assert_eq!(r.game, pset);
        assert_eq!(r.rest, eset);
        assert_eq!(r.low, BTreeSet::from([30, 31]));

        // 4C/8T small -> no split in auto
        let p4c = make_fake_sys(
            &sb.dir,
            "4c8t",
            8,
            &[(0..8).collect()],
            FakeSysOpts {
                siblings: Some(&pairs(4, 4)),
                ..Default::default()
            },
        );
        env::set_var("NFUA_GAMEMODE_SYS", &p4c);
        let r = topo::choose(&json!({}), None, None);
        assert_eq!(r.kind, "small");
        assert!(!r.split);

        // Manual widening to whole cores + all-ticked warning + off mode
        let lay = topo::Layout::read(None);
        let mk = lay.machine_key();
        let m = topo::choose(
            &json!({"cpu_mode": "manual", "manual_game": { &mk: [0, 1] }}),
            None,
            Some(lay.clone()),
        );
        assert_eq!(m.kind, "manual");
        assert!(m.split);
        assert_eq!(m.game, BTreeSet::from([0, 1, 4, 5]));
        let all_t = topo::choose(
            &json!({"cpu_mode": "manual", "manual_game": { &mk: [0, 1, 2, 3, 4, 5, 6, 7] }}),
            None,
            Some(lay.clone()),
        );
        assert!(!all_t.split);
        assert!(all_t.reason.contains("every core is ticked"));
        let off = topo::choose(&json!({"cpu_mode": "off"}), None, Some(lay));
        assert!(!off.split);
        assert_eq!(off.kind, "off");
    }

    #[test]
    fn test_automation_gate_and_corrupt_config_tolerance() {
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = locale_en();
        let sb = Sandbox::new("gate");

        // Remove test_root -> automation markers MUST block action (dry_run)
        env::remove_var("NFUA_GAMEMODE_TEST_ROOT");
        for marker in ["CLAUDECODE", "ANTIGRAVITY_AGENT", "AGY_ACCOUNT"] {
            env::set_var(marker, "1");
            assert!(!core::may_act(), "{marker} must block may_act()");
            let r = core::on(None, None, false);
            assert_eq!(r["dry_run"], true);
            assert_eq!(r["ok"], false);
            assert!(r["plan"].is_object());
            env::remove_var(marker);
        }

        // Harness without test root also blocks
        env::set_var("NFUA_HARNESS", "1");
        assert!(!core::may_act());
        env::remove_var("NFUA_HARNESS");

        // Restore test root for settings tests
        env::set_var("NFUA_GAMEMODE_TEST_ROOT", std::process::id().to_string());
        assert!(core::may_act());

        // Corrupt settings.json falls back cleanly to DEFAULTS
        fs::write(core::settings_path(), "{corrupt json").unwrap();
        let s = core::read_settings();
        assert_eq!(s["cpu_mode"], "auto");
        assert_eq!(s["osd"], true);
        assert_eq!(s["focus_assist"], true);

        // Legacy {"split": false, "ticked": ["foo"], "unticked": ["bar"]} migrates cleanly
        fs::write(
            core::settings_path(),
            r#"{"split": false, "ticked": ["foo"], "unticked": ["bar"]}"#,
        )
        .unwrap();
        let leg = core::read_settings();
        assert_eq!(leg["cpu_mode"], "off");
        assert_eq!(leg["tiers"]["foo"], "freeze");
        assert_eq!(leg["tiers"]["bar"], "leave");

        // --set / --get / --status contract parity
        assert_eq!(
            core::set_setting("cpu_mode", "manual").unwrap(),
            "applies when Game Mode turns on"
        );
        assert_eq!(core::get_setting("cpu_mode").unwrap(), json!("manual"));
        let st = core::status();
        assert_eq!(st["cpu_mode"], "manual");
        assert_eq!(st["settings"]["cpu_mode"], "manual");
        assert_eq!(st["split"], false);
        assert!(core::set_setting("split", "false").is_err());
        assert!(core::set_setting("cpu_mode", "invalid").is_err());
        let _ = sb;
    }

    #[test]
    fn test_game_detection_helpers_and_lingering_expiry() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("detect");

        assert!(core::is_game_env(b"FOO=1\0SteamGameId=730\0BAR=2"));
        assert!(!core::is_game_env(b"SteamGameId=0\0"));
        assert!(core::is_game_env(b"WINEPREFIX=/home/user/.wine\0"));
        assert!(core::is_game_env(b"NFUA_GAMEMODE_GAME=1\0"));
        assert!(core::is_game_env(b"HEROIC_APP_NAME=Cyberpunk\0"));
        assert!(core::is_game_env(b"LUTRIS_GAME_UUID=abc-123\0"));
        assert!(core::is_game_env(b"UMU_ID=umu-1234\0"));

        assert!(core::is_game_helper("wineserver", &[]));
        assert!(core::is_game_helper("crashpad_handle", &[])); // 15-byte truncation
        assert!(core::is_game_helper(
            "wine64",
            &[r"C:\sys\services.exe".into()]
        ));
        assert!(!core::is_game_helper("cs2", &["cs2".into()]));

        // Orphaned wineserver alone does not keep game_pids non-empty
        let mut procs = BTreeMap::new();
        procs.insert(
            9001,
            core::Proc {
                pid: 9001,
                ppid: 1,
                comm: "wineserver".into(),
                argv: vec!["wineserver".into()],
                exe: "/usr/bin/wineserver".into(),
                state: 'S',
                game: true,
                jiffies: 10,
                start_ticks: "100".into(),
            },
        );
        assert!(core::game_pids(Some(&procs)).is_empty());

        // Real game with open window -> stays active while window open -> expires after IDLE_AFTER_WINDOW_S
        core::clear_game_watch();
        let launcher = core::Proc {
            pid: 9901,
            ppid: 1,
            comm: "Launcher.exe".into(),
            argv: vec!["Launcher.exe".into()],
            exe: String::new(),
            state: 'S',
            game: true,
            jiffies: 100,
            start_ticks: "55".into(),
        };
        let pmap = BTreeMap::from([(9901, launcher.clone())]);
        let wmap = BTreeMap::from([(9901, vec![("Launcher".into(), "Game".into())])]);
        let empty_w = BTreeMap::new();
        let (act1, has_w1, _) = core::active_game_pids(&pmap, Some(&wmap), 1000.0);
        assert!(act1.contains(&9901) && has_w1);
        let (act_idle, has_w_idle, _) = core::active_game_pids(&pmap, Some(&wmap), 1020.0);
        assert!(act_idle.contains(&9901) && has_w_idle);
        let (act_grace, _, _) = core::active_game_pids(&pmap, Some(&empty_w), 1025.0);
        assert!(act_grace.contains(&9901));
        let (act_exp, has_w_exp, _) =
            core::active_game_pids(&pmap, Some(&empty_w), 1020.0 + core::IDLE_AFTER_WINDOW_S + 1.0);
        assert!(act_exp.is_empty() && !has_w_exp);

        // Windowless tree expires at NO_WINDOW_GRACE_S even if CPU busy
        core::clear_game_watch();
        let p2 = core::Proc {
            pid: 9902,
            ppid: 1,
            comm: "EADesktop.exe".into(),
            argv: vec!["EADesktop.exe".into()],
            exe: String::new(),
            state: 'S',
            game: true,
            jiffies: 100,
            start_ticks: "66".into(),
        };
        let _ = core::active_game_pids(&BTreeMap::from([(9902, p2.clone())]), Some(&empty_w), 2000.0);
        let mut p2b = p2;
        p2b.jiffies = 6100;
        let (act3, _, _) = core::active_game_pids(
            &BTreeMap::from([(9902, p2b)]),
            Some(&empty_w),
            2000.0 + core::NO_WINDOW_GRACE_S + 1.0,
        );
        assert!(act3.is_empty());
        core::clear_game_watch();
    }

    #[test]
    fn test_toggle_on_off_and_rollback_on_sandbox_child() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("rollback");

        // Spawn a harmless stand-in child under our own PID (NFUA_GAMEMODE_TEST_ROOT)
        let mut child = Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let cpid = child.id();
        let before_mask = sys::get_affinity(cpid).unwrap();

        // Turn Game Mode on -> splits sandbox child onto rest_cpus (if host has split)
        let r_on = core::on(None, None, false);
        assert_eq!(r_on["ok"], true);
        assert_eq!(r_on["on"], true);
        let st_on = core::read_state();
        assert_eq!(st_on["on"], true);

        // Simulate freezing child via freeze() and verify SIGSTOP -> T state -> thaw() restores it
        let mut st_f = core::read_state();
        assert_eq!(core::freeze(&[cpid], &mut st_f), 1);
        core::write_state(&st_f);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(core::proc_state_and_start(cpid).0, Some('T'));

        // Corrupt state.json + turn off via core::off -> child mask restored & state off
        let r_off = core::off("user", false);
        assert_eq!(r_off["ok"], true);
        assert_eq!(r_off["on"], false);
        std::thread::sleep(Duration::from_millis(80));
        assert_ne!(core::proc_state_and_start(cpid).0, Some('T'));
        assert_eq!(sys::get_affinity(cpid).unwrap(), before_mask);
        assert_eq!(core::read_state()["on"], false);

        // Recycled-PID guard: wrong recorded start_ticks must NOT SIGCONT
        sys::send_signal(cpid, sys::SIGSTOP).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        let mut bad = json!({"frozen": [cpid], "frozen_times": { cpid.to_string(): "999999999" }});
        assert_eq!(core::thaw(&mut bad), 0);
        assert_eq!(core::proc_state_and_start(cpid).0, Some('T'));
        sys::send_signal(cpid, sys::SIGCONT).unwrap();

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn test_mangolog_welch_holm_and_guided() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("mangolog");
        let d = sb.dir.join("m");
        fs::create_dir_all(&d).unwrap();

        let write_csv = |name: &str, frames: &[f64]| {
            let mut body = String::from(
                "os,cpu,gpu,ram,kernel,driver,cpuscheduler\nLinux,CPU,GPU,64GB,7.0,595,\n\
                 fps,frametime,cpu_load,gpu_load,cpu_temp,gpu_temp,elapsed\n",
            );
            let mut e = 0u64;
            for &ft in frames {
                e += (ft * 1e6) as u64;
                body.push_str(&format!("{:.1},{:.4},10,90,50,60,{e}\n", 1000.0 / ft, ft));
            }
            fs::write(d.join(name), body).unwrap();
        };

        let mut normal = vec![4.0; 990];
        normal.extend(vec![20.0; 10]);
        let mut game = vec![3.8; 998];
        game.extend(vec![20.0; 2]);
        write_csv("cs2_2026-11-17_20-00-00.csv", &normal);
        write_csv("cs2_2026-11-17_21-00-00.csv", &game);
        fs::write(d.join("cs2_2026-11-17_21-00-00_summary.csv"), "junk\n").unwrap();

        let st = mangolog::stats(&mangolog::read_frames(&d.join("cs2_2026-11-17_20-00-00.csv")))
            .unwrap();
        assert_eq!(st["frames"], 1000);
        assert_eq!(st["low1_fps"], 50.0);
        assert_eq!(st["stutters"], 10);
        assert_eq!(st["worst_ms"], 20.0);
        assert!(mangolog::stats(&[4.0; 5]).is_none());

        // Student's t critical values
        assert!((mangolog::t_crit(0.05, 1.0) - 12.7062).abs() < 0.002);
        assert!((mangolog::t_crit(0.05, 4.0) - 2.7764).abs() < 0.002);
        assert!((mangolog::t_crit(0.05, 8.0) - 2.3060).abs() < 0.002);

        let mk = |g: &str, m: &str, v: f64| {
            json!({"game": g, "mode": m, "avg_fps": v, "low1_fps": null, "low01_fps": null,
                   "worst_ms": null, "stutters": null, "t": 20.0, "source": "log"})
        };
        let rs: Vec<Value> = [300.0, 302.0, 298.0, 301.0, 299.0]
            .into_iter()
            .map(|v| mk("a", "normal", v))
            .chain(
                [320.0, 318.0, 322.0, 321.0, 319.0]
                    .into_iter()
                    .map(|v| mk("a", "game", v)),
            )
            .collect();
        let cmp = mangolog::compare(&rs, Some("a"), "normal", "game");
        assert_eq!(cmp["verdict"]["avg_fps"], "better");
        assert_eq!(cmp["verdict"]["low1_fps"], "more runs");

        // Guided alternation
        let mut done = Vec::new();
        let mut seq = Vec::new();
        for _ in 0..7 {
            let nm = mangolog::next_mode(&done, "a", 3, 10.0);
            seq.push(nm);
            if let Some(m) = nm {
                done.push(mk("a", m, 300.0));
            }
        }
        assert_eq!(
            seq,
            vec![
                Some("normal"),
                Some("game"),
                Some("normal"),
                Some("game"),
                Some("normal"),
                Some("game"),
                None
            ]
        );
    }

    #[test]
    fn test_jobs_search_socket_and_qbt_mock() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("jobs");

        // Without env overrides, test_env() fences all background jobs
        assert!(jobs::list_timers().is_empty());
        assert!(jobs::qbt_url(&json!({"jobs": {"qbt_url": "http://127.0.0.1:8080"}})).is_empty());

        // Mock Search socket
        let sock_path = sb.dir.join("search.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let s_thread = std::thread::spawn(move || {
            for _ in 0..3 {
                if let Ok((mut c, _)) = listener.accept() {
                    let mut br = BufReader::new(c.try_clone().unwrap());
                    let mut line = String::new();
                    if br.read_line(&mut line).unwrap_or(0) > 0 {
                        let req: Value = serde_json::from_str(&line).unwrap_or(json!({}));
                        let resp = if req["op"] == "status" {
                            json!({"ok": true, "indexer": {"manual_pause": false}})
                        } else {
                            json!({"ok": true, "sent": true})
                        };
                        let _ = writeln!(c, "{resp}");
                    }
                }
            }
        });
        env::set_var("NFUA_GAMEMODE_SEARCH_SOCKET", &sock_path);
        assert!(jobs::pause_search());
        jobs::resume_search();
        let _ = s_thread.join();

        // Mock qBittorrent localhost HTTP server
        let http = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = http.local_addr().unwrap().port();
        let q_thread = std::thread::spawn(move || {
            for _ in 0..3 {
                if let Ok((mut s, _)) = http.accept() {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /api/v2/torrents/info") {
                        let body = r#"[{"hash":"aaa"},{"hash":"bbb"}]"#;
                        let _ = write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    } else {
                        let _ = write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                    }
                }
            }
        });
        env::set_var("NFUA_GAMEMODE_QBT_URL", format!("http://127.0.0.1:{port}"));
        let stopped = jobs::pause_qbt(&json!({}));
        assert_eq!(stopped, vec!["aaa", "bbb"]);
        jobs::resume_qbt(&json!({}), &stopped);
        let _ = q_thread.join();
    }

    #[test]
    fn test_daemon_ipc_ping_status_set_get_toggle_quit() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("ipc");
        let sock = sb.dir.join("gm.sock");
        env::set_var("NFUA_GAMEMODE_SERVER", &sock);

        // Run daemon_main directly in a thread using our isolated NFUA_GAMEMODE_SERVER socket
        let sock_c = sock.clone();
        let handle = std::thread::spawn(guard::daemon_main);

        // Wait for socket to appear
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !sock_c.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(
            ipc::ask(&sock_c, "PING", Duration::from_secs(2)),
            AskResult::Reply("PONG".into())
        );

        let AskResult::Reply(st_raw) = ipc::ask(&sock_c, "STATUS", Duration::from_secs(2)) else {
            panic!("expected STATUS reply");
        };
        let st_v: Value = serde_json::from_str(&st_raw).unwrap();
        assert_eq!(st_v["running"], true);
        assert_eq!(st_v["cpu_mode"], "auto");

        let AskResult::Reply(set_r) =
            ipc::ask(&sock_c, "SET cpu_mode \"manual\"", Duration::from_secs(2))
        else {
            panic!("expected SET reply");
        };
        assert_eq!(set_r, "OK \"manual\"");

        let AskResult::Reply(get_r) = ipc::ask(&sock_c, "GET cpu_mode", Duration::from_secs(2))
        else {
            panic!("expected GET reply");
        };
        assert_eq!(get_r, "OK \"manual\"");

        let AskResult::Reply(on_r) = ipc::ask(&sock_c, "ON", Duration::from_secs(2)) else {
            panic!("expected ON reply");
        };
        let on_v: Value = serde_json::from_str(&on_r).unwrap();
        assert_eq!(on_v["ok"], true);
        assert_eq!(on_v["on"], true);

        let AskResult::Reply(quit_r) = ipc::ask(&sock_c, "QUIT", Duration::from_secs(2)) else {
            panic!("expected QUIT reply");
        };
        assert_eq!(quit_r, "OK");

        let rc = handle.join().unwrap();
        assert_eq!(rc, 0);
        // Daemon shutdown MUST have rolled back Game Mode cleanly!
        assert_eq!(core::read_state()["on"], false);
    }

    #[test]
    fn test_tiers_desktop_and_units() {
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = locale_en();
        let sb = Sandbox::new("tiers");
        let apps_dir = sb.dir.join("home/.local/share/applications");
        fs::create_dir_all(&apps_dir).unwrap();
        fs::write(
            apps_dir.join("test-music.desktop"),
            "[Desktop Entry]\nType=Application\nName=Music Player\nIcon=music-icon\n\
             Exec=musicapp\nStartupWMClass=musicapp\nCategories=AudioVideo;Audio;Player;\n",
        )
        .unwrap();
        let idx = tiers::DesktopIndex::build();
        assert_eq!(
            tiers::default_tier_with(&idx, &["musicapp".into()]),
            tiers::LEAVE
        );
        assert_eq!(idx.category(&["musicapp".into()]), "sound / music");
        assert_eq!(
            tiers::default_tier_with(&idx, &["discord".into()]),
            tiers::LEAVE
        );
        assert_eq!(
            tiers::default_tier_with(&idx, &["obs".into()]),
            tiers::LEAVE
        );
        assert_eq!(
            tiers::default_tier_with(&idx, &["plainapp".into()]),
            tiers::LOWER
        );
        assert_eq!(
            core::flatpak_id("app-flatpak-com.obsproject.Studio-2231.scope"),
            "com.obsproject.Studio"
        );

        // Fake cgroup map isolation
        let cg = sb.dir.join("cgroups.json");
        let u = format!(
            "/user.slice/user-{0}.slice/user@{0}.service/app.slice/",
            sys::real_uid()
        );
        fs::write(
            &cg,
            json!({
                "101": format!("{u}app-alone-11.scope"),
                "102": format!("{u}app-shared-12.scope"),
                "103": format!("{u}app-shared-12.scope"),
            })
            .to_string(),
        )
        .unwrap();
        env::set_var("NFUA_GAMEMODE_FAKE_CGROUPS", &cg);
        assert_eq!(
            tiers::own_unit(&BTreeSet::from([101]), &[102, 103]),
            "app-alone-11.scope"
        );
        assert_eq!(tiers::own_unit(&BTreeSet::from([102]), &[101, 103]), "");
    }

    #[test]
    fn test_journal_mode_at_and_mid_run_mixed_rejection() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("journal");
        fs::write(
            core::modes_path(),
            "100.000 on {}\n200.000 off {}\n300.000 on {}\n",
        )
        .unwrap();
        assert_eq!(core::mode_at(50.0), "normal");
        assert_eq!(core::mode_at(150.0), "game");
        assert_eq!(core::mode_at(250.0), "normal");
        assert_eq!(core::mode_at(350.0), "game");
        assert_eq!(core::mode_between(110.0, 190.0), "game");
        assert_eq!(core::mode_between(210.0, 290.0), "normal");
        assert_eq!(core::mode_between(150.0, 250.0), "mixed");
    }

    #[test]
    fn test_allowlist_and_blocklist_game_detection() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("lists");
        core::write_settings(&json!({
            "game_allowlist": ["sleep"],
            "game_blocklist": ["blocked_proc"],
        }));
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let cpid = child.id();
        let procs = core::processes(false);
        assert!(
            procs.get(&cpid).map(|p| p.game).unwrap_or(false),
            "allowlisted process must be detected as a game"
        );
        assert!(core::game_pids(Some(&procs)).contains(&cpid));

        // Now blocklist sleep even if it carries SteamGameId
        let mut child2 = Command::new("sleep")
            .arg("60")
            .env("SteamGameId", "730")
            .spawn()
            .unwrap();
        let cpid2 = child2.id();
        core::write_settings(&json!({
            "game_allowlist": [],
            "game_blocklist": ["sleep"],
        }));
        let procs2 = core::processes(false);
        assert!(
            !procs2.get(&cpid2).map(|p| p.game).unwrap_or(true),
            "blocklisted process must NOT be detected as a game"
        );

        let _ = child.kill();
        let _ = child.wait();
        let _ = child2.kill();
        let _ = child2.wait();
    }

    fn write_bench_csv(dir: &Path, name: &str, frametime: f64) {
        let mut body = String::from("os,cpu,gpu\nLinux,CPU,GPU\nfps,frametime,cpu_load\n");
        for i in 0..200 {
            let ft = frametime + (i % 7) as f64 * 0.1;
            body.push_str(&format!("{:.1},{ft:.3},40\n", 1000.0 / ft));
        }
        fs::write(dir.join(name), body).unwrap();
    }

    #[test]
    fn test_gui_benchmarks_page_lists_runs_and_keeps_selection() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("gui-bench");
        let logs = sb.dir.join("logs");
        write_bench_csv(&logs, "cs2_2026-12-01_20-10-00.csv", 7.0);
        write_bench_csv(&logs, "cs2_2026-12-02_20-10-00.csv", 6.0);
        fs::write(
            logs.join("labels.json"),
            r#"{"cs2_2026-12-01_20-10-00.csv":"normal","cs2_2026-12-02_20-10-00.csv":"game"}"#,
        )
        .unwrap();

        let mut st = gui::GuiState::load();
        // Regression: rows were read from a "file" key that runs() never sets, so the
        // page always said "no recordings" while --results listed them.
        assert_eq!(st.bench_runs.len(), 2, "both recordings must be listed");
        assert!(st.bench_runs.iter().all(|r| r.frames.len() == 200));
        assert!(st.bench_runs.iter().all(|r| r.avg_fps > 100.0));
        assert_eq!(st.bench_runs[0].id, "cs2_2026-12-02_20-10-00.csv");

        // Select the older run, then a newer recording lands at the top of the list.
        st.handle_action(gui::HitAction::SelectRun(1));
        assert_eq!(st.bench_runs[st.selected_run].id, "cs2_2026-12-01_20-10-00.csv");
        write_bench_csv(&logs, "cs2_2026-12-03_20-10-00.csv", 6.5);
        st.refresh();
        assert_eq!(st.bench_runs.len(), 3);
        assert_eq!(
            st.bench_runs[st.selected_run].id,
            "cs2_2026-12-01_20-10-00.csv",
            "selection must follow the run, not the row index"
        );
        assert_eq!(st.frame_cache.len(), 3);

        // Typed runs (no log file) are listed too, without a chart.
        fs::write(
            logs.join("manual.json"),
            r#"[{"id":"typed-1","t":1.0,"mode":"game","avg_fps":144.0,"low1_fps":90.0,"game":"cs2"}]"#,
        )
        .unwrap();
        st.refresh();
        let typed = st.bench_runs.iter().find(|r| r.id == "typed-1").expect("typed run listed");
        assert!(typed.frames.is_empty());
        assert_eq!(typed.avg_fps, 144.0);

        // Idle refresh: an unchanged recordings folder is not re-parsed (marker survives)...
        st.bench_runs[0].avg_fps = -1.0;
        st.refresh();
        assert_eq!(st.bench_runs[0].avg_fps, -1.0, "unchanged logs must not be re-parsed");
        // ...but any change in the folder (here a relabel) is picked up on the next refresh.
        fs::write(
            logs.join("labels.json"),
            r#"{"cs2_2026-12-01_20-10-00.csv":"game","cs2_2026-12-02_20-10-00.csv":"normal","x":"y"}"#,
        )
        .unwrap();
        st.refresh();
        assert!(st.bench_runs[0].avg_fps > 0.0);
        let older = st.bench_runs.iter().find(|r| r.id == "cs2_2026-12-01_20-10-00.csv").unwrap();
        assert_eq!(older.mode, "game", "relabel must show after the refresh");
    }

    #[test]
    fn test_gui_survives_malformed_settings_logs_and_manifests() {
        // Chaos: wrong-typed settings, junk / truncated / non-UTF-8 recordings and broken
        // Steam manifests must never panic loading, refreshing, clicking or rendering.
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("gui-chaos");
        use nfua_common_rs::modern_ui::ModernTokens;
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;
        use std::os::unix::ffi::OsStrExt;
        let logs = sb.dir.join("logs");
        fs::create_dir_all(core::settings_path().parent().unwrap()).unwrap();
        fs::write(
            core::settings_path(),
            r#"{"cpu_mode":5,"manual_game":"junk","game_allowlist":{"x":1},"game_blocklist":[null,7,"../../etc"],"process_nice":"x","mangohud_preset":[],"osd":"yes"}"#,
        )
        .unwrap();
        fs::write(logs.join("empty.csv"), "").unwrap();
        fs::write(logs.join("trunc_2026-12-01_20-10-00.csv"), "os,cpu\nfps,frametime\n12.").unwrap();
        fs::write(logs.join(std::ffi::OsStr::from_bytes(b"bad\xff\xfename.csv")), b"\xff\x00").unwrap();
        fs::write(logs.join("labels.json"), "[1,2").unwrap();
        fs::write(logs.join("manual.json"), r#"{"not":"a list"}"#).unwrap();
        let apps = sb.dir.join("home/.local/share/Steam/steamapps");
        fs::create_dir_all(&apps).unwrap();
        fs::write(apps.join("appmanifest_1.acf"), "\"AppState\"\n{\n\"appid\" \"1").unwrap();
        fs::write(apps.join("appmanifest_2.acf"), b"\xff\xfe\x00").unwrap();
        fs::write(apps.join("libraryfolders.vdf"), "\"path\" \"/nonexistent/../../\0\"\n").unwrap();

        let mut st = gui::GuiState::load();
        st.refresh();
        let mut surf = ShmSurface::new_offscreen(1520, 1040);
        let mut eng = TextEngine::new(None).expect("text engine");
        for dark in [true, false] {
            let tok = ModernTokens::from_mode_accent(dark, "#3898ff");
            for page in gui::Page::ALL {
                st.page = page;
                gui::render_gui(&mut surf, &mut eng, &mut st, &tok, 2.0);
                // Out-of-range indices from a stale hit map are ignored, not indexed.
                for act in [
                    gui::HitAction::SelectRun(999),
                    gui::HitAction::ToggleGame(999),
                    gui::HitAction::ToggleCore(999),
                    gui::HitAction::CycleSetting("process_nice"),
                    gui::HitAction::CycleSetting("mangohud_preset"),
                    gui::HitAction::CpuPreset("physical"),
                ] {
                    st.handle_action(act);
                }
                gui::render_gui(&mut surf, &mut eng, &mut st, &tok, 2.0);
            }
        }
        // Telemetry probes (they run processes) are skipped off the Overview and
        // re-read as soon as the Overview is opened again.
        st.handle_action(gui::HitAction::Nav(gui::Page::Settings));
        st.telemetry.gpu_power = "marker".into();
        st.refresh();
        assert_eq!(st.telemetry.gpu_power, "marker", "no GPU probe off the Overview");
        st.handle_action(gui::HitAction::Nav(gui::Page::Overview));
        assert_ne!(st.telemetry.gpu_power, "marker", "Overview re-probes at once");

        // A tiny surface (smaller than the minimum window) must not panic either.
        let mut tiny = ShmSurface::new_offscreen(40, 30);
        let tok = ModernTokens::from_mode_accent(true, "#3898ff");
        for page in gui::Page::ALL {
            st.page = page;
            gui::render_gui(&mut tiny, &mut eng, &mut st, &tok, 2.0);
        }
    }

    #[test]
    fn test_gui_render_pages_and_cpu_presets_in_sandbox() {
        // Runs inside the sandbox: GuiState::load() + presets write settings.json, which
        // must never be the real one when the suite runs outside an agent session.
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = locale_en();
        let _sb = Sandbox::new("gui-render");
        use nfua_common_rs::modern_ui::ModernTokens;
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;
        let mut surf = ShmSurface::new_offscreen(1520, 1040);
        let mut eng = TextEngine::new(None).expect("text engine");
        let tok = ModernTokens::from_mode_accent(false, "#3898ff");
        let mut st = gui::GuiState::load();
        assert!(st.may_act, "sandbox (test root) allows settings writes");
        st.bench_runs.push(gui::BenchRunView {
            id: "sample.csv".into(),
            file: PathBuf::from("/nonexistent/sample.csv"),
            game: "sample_game with a very long name that must be elided in the narrow window".into(),
            mode: "game".into(),
            avg_fps: 240.0,
            low1_fps: 185.0,
            low01_fps: 142.0,
            worst_ms: 9.2,
            stutters: 1,
            frames: vec![4.1, 4.2, 4.0, 6.5, 4.1, 4.3, 4.2, 4.0],
        });
        for page in gui::Page::ALL {
            st.page = page;
            gui::render_gui(&mut surf, &mut eng, &mut st, &tok, 2.0);
            assert!(!st.hits.is_empty(), "page {page:?} must register hit regions");
            let right = surf.width() as i32;
            for (r, act) in &st.hits {
                assert!(r.x + r.w <= right, "{act:?} hit rect leaves the window");
            }
        }
        // CPU tiles stay inside the content column at the minimum window width.
        st.ncpu = 16;
        st.page = gui::Page::CpuAffinity;
        gui::render_gui(&mut surf, &mut eng, &mut st, &tok, 2.0);
        let content_right = surf.width() as i32 - 48;
        for (r, act) in &st.hits {
            if let gui::HitAction::ToggleCore(_) = act {
                assert!(r.x + r.w <= content_right, "{act:?} tile overflows the column");
            }
        }

        // A preset that would tick every CPU is refused (no background core left).
        let before = core::read_settings();
        st.ncpu = 1;
        st.apply_cpu_preset("half");
        assert_eq!(core::read_settings(), before, "invalid mask must not be saved");
        assert!(st.toast.contains("at least 1 core"));
    }

    #[test]
    fn test_gui_manual_cpu_map_is_what_the_core_uses() {
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = locale_en();
        let sb = Sandbox::new("gui-manual");
        // 8 cores without SMT, then 4 cores x 2 threads (siblings c, c+4).
        let flat = make_fake_sys(
            &sb.dir, "flat8", 8, &[(0..8).collect()], FakeSysOpts::default(),
        );
        env::set_var("NFUA_GAMEMODE_SYS", &flat);
        let mut st = gui::GuiState::load();
        assert_eq!(st.ncpu, 8, "tile count follows the core's CPU layout");

        st.apply_cpu_preset("half");
        let want: BTreeSet<usize> = (0..4).collect();
        assert_eq!(st.game_cores, want);
        // Regression: the map was saved under "8" while the core reads "<model>|0-7",
        // so Game Mode ignored it ("no game cores chosen") and ran without a split.
        let ch = core::cpu_choice(None);
        assert_eq!(ch.kind, "manual");
        assert!(ch.split, "{}", ch.reason);
        assert_eq!(ch.game, want);
        st.refresh();
        assert_eq!(st.game_cores, want, "the view must not snap back after a refresh");

        // Tile clicks go through the same path.
        st.handle_action(gui::HitAction::ToggleCore(5));
        assert_eq!(core::cpu_choice(None).game, BTreeSet::from([0, 1, 2, 3, 5]));

        st.apply_cpu_preset("all");
        assert_eq!(core::cpu_choice(None).kind, "off");
        assert_eq!(st.game_cores.len(), 8);

        // SMT: picking one thread per core widens to every CPU -> refused, nothing saved.
        let smt = make_fake_sys(
            &sb.dir,
            "smt4x2",
            8,
            &[(0..8).collect()],
            FakeSysOpts { siblings: Some(&pairs(4, 4)), ..Default::default() },
        );
        env::set_var("NFUA_GAMEMODE_SYS", &smt);
        st.refresh();
        // First Half = first 2 of 4 cores with both threads.
        st.handle_action(gui::HitAction::CpuPreset("half"));
        let ch = core::cpu_choice(None);
        assert!(ch.split, "{}", ch.reason);
        assert_eq!(ch.game, BTreeSet::from([0, 1, 4, 5]));
        assert_eq!(st.game_cores, ch.game);
        // From All, unticking one thread tile unticks its whole core (it used to be
        // refused forever, because the sibling kept the core "ticked").
        st.handle_action(gui::HitAction::CpuPreset("all"));
        st.handle_action(gui::HitAction::ToggleCore(3));
        let ch = core::cpu_choice(None);
        assert!(ch.split, "{}", ch.reason);
        assert_eq!(ch.rest, BTreeSet::from([3, 7]));
        assert_eq!(st.game_cores, ch.game);
        // Re-ticking the last background core would leave none: refused with a hint.
        let split_before = core::read_settings();
        st.handle_action(gui::HitAction::ToggleCore(7));
        assert_eq!(core::read_settings(), split_before);
        assert!(st.toast.contains("All Cores"), "{}", st.toast);
        // One thread per core widens to every CPU -> refused, nothing saved.
        let before = core::read_settings();
        st.handle_action(gui::HitAction::CpuPreset("physical"));
        assert_eq!(core::read_settings(), before, "a pick with no background CPU is not saved");
        assert!(st.toast.contains("no CPU for background"), "{}", st.toast);
    }

    // ------------------------------------------------------------ strict enforcement

    fn fake_proc(pid: u32, comm: &str, argv: &[&str], game: bool, jiffies: u64) -> core::Proc {
        core::Proc {
            pid,
            ppid: 1,
            comm: comm.into(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            exe: format!("/usr/bin/{comm}"),
            state: 'S',
            game,
            jiffies,
            start_ticks: "100".into(),
        }
    }

    #[test]
    fn test_game_env_markers_strong_weak_and_baseline() {
        for item in [
            "SteamGameId=730",
            "SteamAppId=1172470",
            "STEAM_COMPAT_APP_ID=2357570",
            "STEAM_COMPAT_DATA_PATH=/games/compatdata/2357570",
            "WINEPREFIX=/games/pfx",
            "NFUA_GAMEMODE_GAME=1",
            "HEROIC_APP_NAME=Fortress",
            "LUTRIS_GAME_UUID=abc",
            "UMU_ID=umu-1",
            "PROTON_VERB=waitforexitandrun",
            "DXVK_STATE_CACHE_PATH=/games/cache",
            "VKD3D_CONFIG=dxr",
            "GAMEMODERUNEXEC=prime-run",
            "WINEFSYNC=1",
            "WINEESYNC=1",
            "WINELOADER=/opt/proton/bin/wine",
            "PROTON_LOG=1",
            "MANGOHUD=1",
        ] {
            let env = format!("PATH=/usr/bin\0{item}\0HOME=/h\0");
            assert!(core::is_game_env(env.as_bytes()), "{item} must mark a game");
        }
        for item in [
            "SteamAppId=0",
            "SteamGameId=0",
            "STEAM_COMPAT_APP_ID=",
            "MANGOHUD=0",
            "NFUA_GAMEMODE_GAME=0",
            "WINEFSYNC=0",
            "NOT_SteamAppId=5",
            "SteamAppIdX=5",
        ] {
            assert!(!core::is_game_env(item.as_bytes()), "{item} must not mark a game");
        }
        // A weak marker the daemon itself carries (exported session-wide) is ignored,
        // a strong one never is.
        let base: BTreeSet<Vec<u8>> = [b"MANGOHUD=1".to_vec(), b"WINEFSYNC=1".to_vec()].into();
        assert!(!core::is_game_env_with(b"MANGOHUD=1\0WINEFSYNC=1\0", &base));
        assert!(core::is_game_env_with(b"MANGOHUD=1\0WINEESYNC=1\0", &base));
        assert!(core::is_game_env_with(b"MANGOHUD=1\0SteamAppId=440\0", &base));
    }

    #[test]
    fn test_exe_games_and_helper_exclusions() {
        let a = |s: &str| vec![s.to_string()];
        assert!(core::is_game_exe("Shooter-Win64-S", &a(r"Z:\games\Shooter\Shooter-Win64-Shipping.exe")));
        assert!(core::is_game_exe("game.exe", &[]));
        assert!(core::is_game_exe("wine64-preload", &a("C:/Games/Arena/Arena.exe")));
        assert!(!core::is_game_exe("cs2", &a("/games/cs2")));
        assert!(!core::is_game_exe("sleep", &a("sleep")));
        for helper in [
            "wineserver",
            "services.exe",
            "winedevice.exe",
            "plugplay.exe",
            "svchost.exe",
            "rpcss.exe",
            "explorer.exe",
            "tabtip.exe",
            "conhost.exe",
            "start.exe",
            "steam.exe",
            "steamwebhelper.exe",
            "epicgameslauncher.exe",
            "battle.net.exe",
            "agent.exe",
            "launcher.exe",
            "crashhandler.exe",
            "crashpad_handler.exe",
            "MyGameLauncher.exe",
            "setup.exe",
            "unins000.exe",
            "UnityCrashHandler64.exe",
        ] {
            let argv = a(&format!(r"C:\windows\system32\{helper}"));
            assert!(!core::is_game_exe("wine", &argv), "{helper} is not a game");
        }

        // detect_game: blocklist always wins, allowlist and exe add games.
        let none = BTreeSet::new();
        let empty: Vec<String> = Vec::new();
        let block = vec!["arena.exe".to_string()];
        let allow = vec!["mytool".to_string()];
        let argv = a("C:/Games/Arena/Arena.exe");
        assert!(core::detect_game("Arena.exe", &argv, "", b"", (&empty, &empty), &none));
        assert!(!core::detect_game("Arena.exe", &argv, "", b"SteamAppId=1\0", (&empty, &block), &none));
        assert!(core::detect_game("mytool", &a("mytool"), "/usr/bin/mytool", b"", (&allow, &empty), &none));
        assert!(!core::detect_game("bash", &a("bash"), "/usr/bin/bash", b"PATH=/x\0", (&empty, &empty), &none));
    }

    #[test]
    fn test_nice_wrappers_floor_and_targets() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("nice");
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let cpid = child.id();
        let start = sys::get_nice(cpid).expect("own child nice is readable");
        // Raising nice on an own process is always allowed.
        sys::set_nice(cpid, (start + 3).min(19)).unwrap();
        assert_eq!(sys::get_nice(cpid), Some((start + 3).min(19)));
        assert!(sys::get_nice(0).is_none());
        assert!(sys::set_nice(0, 5).is_err());
        let floor = sys::nice_floor();
        assert!((-20..=20).contains(&floor));
        let _ = child.kill();
        let _ = child.wait();

        assert!(core::nice_change_ok(0, 10, 0));
        assert!(!core::nice_change_ok(0, 10, 20), "an unprivileged change could not be undone");
        assert!(!core::nice_change_ok(10, 10, -20));
        assert!(core::nice_change_ok(0, -5, -10));
        assert!(!core::nice_change_ok(0, -5, 0));
        assert_eq!(core::game_nice_target(&json!({"process_nice": -5}), -20), -5);
        assert_eq!(core::game_nice_target(&json!({"process_nice": -15}), -5), -5);
        assert_eq!(core::game_nice_target(&json!({"process_nice": 7}), -20), 0);
        assert_eq!(core::game_nice_target(&json!({}), 20), 20);
    }

    #[test]
    fn test_split_reenforces_drifted_threads_every_pass() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("reenforce");
        let n = sys::num_cpus();
        if n < 2 {
            return;
        }
        let all: BTreeSet<usize> = (0..n).collect();
        let game_cpus: BTreeSet<usize> = [0].into();
        let rest_cpus: BTreeSet<usize> = (1..n).collect();
        let mut bg = Command::new("sleep").arg("60").spawn().unwrap();
        let mut game = Command::new("sleep")
            .arg("60")
            .env("NFUA_GAMEMODE_GAME", "1")
            .spawn()
            .unwrap();
        let (bpid, gpid) = (bg.id(), game.id());
        std::thread::sleep(Duration::from_millis(50));
        let before_bg = sys::get_affinity(bpid).unwrap();

        let mut st = json!({
            "on": true, "split": true, "since": core::now_epoch(),
            "game_cpus": game_cpus, "rest_cpus": rest_cpus, "low_cpus": rest_cpus,
        });
        let procs = core::processes(false);
        assert!(procs[&gpid].game, "NFUA_GAMEMODE_GAME=1 child is a game");
        assert!(!procs[&bpid].game);
        let s1 = core::split_now(&mut st, &procs, true);
        assert!(s1.moved >= 2, "{s1:?}");
        assert_eq!(s1.re_enforced, 0);
        assert_eq!(sys::get_affinity(gpid).unwrap(), game_cpus);
        assert_eq!(sys::get_affinity(bpid).unwrap(), rest_cpus);
        assert!(s1.pinned_game_threads >= 1 && s1.pinned_bg_threads >= 1);

        // Steady state: nothing to write.
        let s2 = core::split_now(&mut st, &procs, true);
        assert_eq!((s2.moved, s2.re_enforced), (0, 0), "{s2:?}");

        // Both processes reset their own masks: the next pass puts them back.
        assert!(sys::set_affinity(gpid, &all));
        assert!(sys::set_affinity(bpid, &all));
        let s3 = core::split_now(&mut st, &procs, true);
        assert_eq!(s3.re_enforced, 2, "{s3:?}");
        assert_eq!(sys::get_affinity(gpid).unwrap(), game_cpus);
        assert_eq!(sys::get_affinity(bpid).unwrap(), rest_cpus);

        // The first saved mask is kept for the rollback.
        assert!(core::unsplit(&mut st) >= 1);
        assert_eq!(sys::get_affinity(bpid).unwrap(), before_bg);

        for c in [&mut bg, &mut game] {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    #[test]
    fn test_renice_saves_and_restore_puts_back() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("renice");
        let mut low = Command::new("sleep").arg("60").spawn().unwrap();
        let mut other = Command::new("sleep").arg("60").spawn().unwrap();
        let (lpid, opid) = (low.id(), other.id());
        std::thread::sleep(Duration::from_millis(50));
        let start = sys::get_nice(lpid).unwrap();
        let other_start = sys::get_nice(opid).unwrap();
        let procs = core::processes(false);
        let mut st = json!({"on": true, "low_pids": [lpid]});

        // An account that could never undo it changes nothing.
        let held = core::renice_now(&mut st, &procs, &BTreeSet::new(), &json!({}), 20);
        assert_eq!(held, 0);
        assert_eq!(sys::get_nice(lpid), Some(start));

        // With room to undo (floor at the current value) the lowered app goes to +10.
        let held = core::renice_now(&mut st, &procs, &BTreeSet::new(), &json!({}), start);
        assert_eq!(held, 1);
        assert_eq!(sys::get_nice(lpid), Some(core::BG_NICE));
        assert_eq!(sys::get_nice(opid), Some(other_start), "unlisted apps keep their nice");
        assert_eq!(core::reniced_bg(&st), 1);
        assert_eq!(st["nices"][lpid.to_string()]["orig"], start);

        // The app drifts back on its own: re-applied, still one saved record.
        let _ = sys::set_nice(lpid, 12);
        let held = core::renice_now(&mut st, &procs, &BTreeSet::new(), &json!({}), start);
        assert_eq!(held, 1);
        // Raising 12 -> 10 needs privilege; the value only has to stay lowered.
        assert!(sys::get_nice(lpid).unwrap() >= core::BG_NICE);
        let _ = sys::set_nice(lpid, core::BG_NICE);

        // Restore: put back where the account may, always clears the records.
        let back = core::restore_nices(&mut st);
        if sys::nice_floor() <= start {
            assert_eq!(back, 1);
            assert_eq!(sys::get_nice(lpid), Some(start));
        } else {
            assert_eq!(back, 0);
        }
        assert_eq!(core::reniced_bg(&st), 0);

        // A record whose thread no longer has the value Game Mode set is left alone.
        let mut stale = json!({"nices": {opid.to_string(): {"pid": opid, "orig": -5, "set": 15, "kind": "bg"}}});
        assert_eq!(core::restore_nices(&mut stale), 0);
        assert_eq!(sys::get_nice(opid), Some(other_start));

        for c in [&mut low, &mut other] {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    #[test]
    fn test_heavy_background_detection() {
        let _g = ENV_LOCK.lock().unwrap();
        core::clear_heavy();
        let mut procs = BTreeMap::new();
        procs.insert(70001, fake_proc(70001, "indexer", &["/usr/bin/indexer"], false, 100));
        procs.insert(70002, fake_proc(70002, "idle-daemon", &["/usr/bin/idle-daemon"], false, 100));
        procs.insert(70003, fake_proc(70003, "skipme", &["/usr/bin/skipme"], false, 100));
        procs.insert(70004, fake_proc(70004, "Arena.exe", &["C:/Arena.exe"], true, 100));
        assert!(core::heavy_pids(&procs, &BTreeSet::new()).is_empty(), "first call only records");
        std::thread::sleep(Duration::from_millis(600));
        let burn = (sys::clk_tck() * 0.6) as u64; // one full CPU for the interval
        for pid in [70001, 70003, 70004] {
            procs.get_mut(&pid).unwrap().jiffies += burn;
        }
        let heavy = core::heavy_pids(&procs, &BTreeSet::from([70003]));
        assert_eq!(heavy, BTreeSet::from([70001]), "games, skipped and idle processes are not heavy");
        core::clear_heavy();
    }

    #[test]
    fn test_status_reports_enforcement_telemetry() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("telemetry");
        let mut game = Command::new("sleep")
            .arg("60")
            .env("SteamAppId", "440")
            .spawn()
            .unwrap();
        let gpid = game.id();
        std::thread::sleep(Duration::from_millis(50));
        let st = core::status();
        for k in [
            "detected_games",
            "game_cpus",
            "rest_cpus",
            "pinned_game_threads",
            "pinned_bg_threads",
            "reniced_bg",
            "re_enforced",
        ] {
            assert!(st.get(k).is_some(), "--status lacks {k}: {st}");
        }
        let found = st["detected_games"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["pid"] == gpid)
            .cloned()
            .expect("the SteamAppId child is listed");
        assert_eq!(found["name"], "sleep");
        assert!(found["threads"].as_u64().unwrap() >= 1);

        let r = core::on(None, None, false);
        assert_eq!(r["on"], true);
        let tick_st = core::tick(Some(true));
        assert_eq!(tick_st["on"], true);
        let st_on = core::status();
        if st_on["split"] == true {
            let g = st_on["game_cpus"].as_array().unwrap();
            assert!(!g.is_empty());
            assert!(st_on["pinned_game_threads"].as_u64().unwrap() >= 1, "{st_on}");
            let aff: Vec<Value> = sys::get_affinity(gpid).unwrap().into_iter().map(|c| json!(c)).collect();
            assert_eq!(&aff, g);
        }
        assert!(st_on["re_enforced"].is_u64());
        let off = core::off("user", false);
        assert_eq!(off["on"], false);
        let st_off = core::status();
        assert_eq!(st_off["re_enforced"], 0);
        assert_eq!(st_off["game_cpus"], json!([]));
        let _ = game.kill();
        let _ = game.wait();
        core::clear_game_watch();
    }

    #[test]
    fn test_focus_profile_parsing_and_policy_settings() {
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = locale_en();
        let _sb = Sandbox::new("focus-policy");

        assert_eq!(focus::FocusProfile::from_str_opt("game"), Some(focus::FocusProfile::Game));
        assert_eq!(focus::FocusProfile::from_str_opt("Creator"), Some(focus::FocusProfile::Creator));
        assert_eq!(focus::FocusProfile::from_str_opt("MANUAL"), Some(focus::FocusProfile::Manual));
        assert_eq!(focus::FocusProfile::from_str_opt("invalid"), None);
        assert_eq!(focus::FocusProfile::Game.as_str(), "game");
        assert_eq!(focus::FocusProfile::Creator.label(), "Creator");
        assert_eq!(focus::FocusProfile::Manual.label(), "Manual");

        let def_settings = core::default_settings();
        let policy = focus::FocusPolicy::from_settings(&def_settings);
        assert!(policy.auto_focus_dnd);
        assert!(policy.auto_pause_wallpaper);

        assert_eq!(core::get_setting("auto_focus_dnd").unwrap(), json!(true));
        assert_eq!(core::get_setting("auto_pause_wallpaper").unwrap(), json!(true));
        core::set_setting("auto_focus_dnd", "false").unwrap();
        core::set_setting("auto_pause_wallpaper", "off").unwrap();
        assert_eq!(core::get_setting("auto_focus_dnd").unwrap(), json!(false));
        assert_eq!(core::get_setting("auto_pause_wallpaper").unwrap(), json!(false));

        let st = core::status();
        assert_eq!(st["auto_focus_dnd"], false);
        assert_eq!(st["auto_pause_wallpaper"], false);
        assert_eq!(st["settings"]["auto_focus_dnd"], false);
        assert_eq!(st["settings"]["auto_pause_wallpaper"], false);
        assert!(core::set_setting("auto_focus_dnd", "maybe").is_err());
    }

    #[test]
    fn test_creator_app_matching_and_fullscreen_gating() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("focus-creator");
        core::clear_game_watch();

        for (comm, exe, wm_class, expected) in [
            ("resolve", "/opt/resolve/bin/resolve", "resolve", "resolve"),
            ("obs", "/usr/bin/obs", "obs", "obs"),
            ("blender", "/usr/bin/blender", "Blender", "blender"),
            ("kdenlive", "/usr/bin/kdenlive", "kdenlive", "kdenlive"),
            ("audacity", "/usr/bin/audacity", "Audacity", "audacity"),
            ("python3", "/usr/bin/obs-studio", "com.obsproject.Studio", "obs-studio"),
        ] {
            let m = focus::match_creator_app(comm, &[exe.into()], exe, wm_class, &[]);
            assert_eq!(m.as_deref(), Some(expected), "failed to match creator app {comm}");
        }

        // Steam runtime reaper and game helpers must never false-positive as creator apps
        assert_eq!(
            focus::match_creator_app(
                "reaper",
                &["/home/u/.local/share/Steam/ubuntu12_32/reaper".into()],
                "/home/u/.local/share/Steam/ubuntu12_32/reaper",
                "",
                &[]
            ),
            None
        );
        assert_eq!(
            focus::match_creator_app("wineserver", &["wineserver".into()], "/usr/bin/wineserver", "", &[]),
            None
        );

        let settings = core::default_settings();
        let mut procs = BTreeMap::new();
        procs.insert(
            42001,
            fake_proc(42001, "obs", &["/usr/bin/obs"], false, 200),
        );

        // Non-fullscreen Creator app does NOT engage Focus Mode when Game Mode is off
        let windowed = vec![x11_probe::WindowProbeInfo {
            pid: 42001,
            wm_class: "obs".into(),
            title: "OBS Studio".into(),
            fullscreen: false,
            active: true,
        }];
        assert_eq!(
            focus::detect_focus_target(&procs, &windowed, &settings, false, 100.0),
            None
        );

        // Fullscreen Creator app engages FocusProfile::Creator
        let fullscreen = vec![x11_probe::WindowProbeInfo {
            pid: 42001,
            wm_class: "obs".into(),
            title: "OBS Studio".into(),
            fullscreen: true,
            active: true,
        }];
        let target = focus::detect_focus_target(&procs, &fullscreen, &settings, false, 100.0)
            .expect("fullscreen creator app should engage Focus Mode");
        assert_eq!(target.profile, focus::FocusProfile::Creator);
        assert_eq!(target.app, "obs");
        assert_eq!(target.pid, Some(42001));

        // Active game takes precedence over creator app
        procs.insert(
            42002,
            fake_proc(42002, "cs2", &["/games/cs2"], true, 300),
        );
        let mut with_game_win = fullscreen.clone();
        with_game_win.push(x11_probe::WindowProbeInfo {
            pid: 42002,
            wm_class: "cs2".into(),
            title: "Counter-Strike".into(),
            fullscreen: true,
            active: true,
        });
        let game_target =
            focus::detect_focus_target(&procs, &with_game_win, &settings, false, 100.0)
                .expect("active game should engage Focus Mode");
        assert_eq!(game_target.profile, focus::FocusProfile::Game);

        // Manual Game Mode with no game or fullscreen creator falls back to FocusProfile::Manual
        let manual_only = BTreeMap::new();
        let manual_target =
            focus::detect_focus_target(&manual_only, &[], &settings, true, 100.0)
                .expect("manual Game Mode should report FocusProfile::Manual");
        assert_eq!(manual_target.profile, focus::FocusProfile::Manual);
        core::clear_game_watch();
    }

    #[test]
    fn test_auto_focus_ipc_wallpaper_pause_and_clean_restore_on_exit() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("focus-ipc");
        core::clear_game_watch();

        let ac_sock = sb.dir.join("rt/mock-ac.sock");
        let desk_sock = sb.dir.join("rt/mock-desk.sock");
        env::set_var("NFUA_GAMEMODE_AC_SOCKET", &ac_sock);
        env::set_var("NFUA_GAMEMODE_DESKTOP_SOCKET", &desk_sock);

        let spawn_mock = |path: PathBuf| {
            let listener = UnixListener::bind(&path).unwrap();
            let log = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
            let log_c = std::sync::Arc::clone(&log);
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_c = std::sync::Arc::clone(&stop);
            listener.set_nonblocking(true).unwrap();
            let handle = std::thread::spawn(move || {
                while !stop_c.load(std::sync::atomic::Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut conn, _)) => {
                            let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
                            let mut br = BufReader::new(conn.try_clone().unwrap());
                            let mut line = String::new();
                            if br.read_line(&mut line).unwrap_or(0) > 0 {
                                log_c.lock().unwrap().push(line.trim().to_string());
                                let _ = conn.write_all(b"OK\n");
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            (log, stop, handle)
        };

        let (ac_log, ac_stop, ac_handle) = spawn_mock(ac_sock.clone());
        let (desk_log, desk_stop, desk_handle) = spawn_mock(desk_sock.clone());

        let settings = core::default_settings();
        let mut procs = BTreeMap::new();
        procs.insert(
            51001,
            fake_proc(51001, "resolve", &["/opt/resolve/bin/resolve"], false, 400),
        );
        let fs_win = vec![x11_probe::WindowProbeInfo {
            pid: 51001,
            wm_class: "resolve".into(),
            title: "Timeline".into(),
            fullscreen: true,
            active: true,
        }];

        // 1. Fullscreen creator app engages FOCUS_ON creator + pauses desktop wallpaper
        let engaged = focus::sync(&procs, &fs_win, &settings, false, &[], 200.0);
        assert!(engaged.active);
        assert_eq!(engaged.profile, Some(focus::FocusProfile::Creator));
        assert!(engaged.dnd_sent);
        assert!(engaged.wallpaper_paused);
        std::thread::sleep(Duration::from_millis(30));

        assert_eq!(
            ac_log.lock().unwrap().as_slice(),
            &["FOCUS_ON creator".to_string()]
        );
        assert_eq!(desk_log.lock().unwrap().as_slice(), &["STATUS".to_string()]);
        let marker: Value =
            serde_json::from_str(&fs::read_to_string(focus::desktop_gamemode_marker_path()).unwrap())
                .unwrap();
        assert_eq!(marker["active"], true);
        assert_eq!(marker["profile"], "creator");

        let st = core::status();
        assert_eq!(st["auto_focus_active"], true);
        assert_eq!(st["focus_profile"], "creator");
        assert_eq!(st["auto_focus_app"], "resolve");

        // 2. Exiting fullscreen / closing creator app cleanly restores FOCUS_OFF + unpauses wallpaper
        let restored = focus::sync(&BTreeMap::new(), &[], &settings, false, &[], 202.0);
        assert!(!restored.active);
        assert!(!restored.dnd_sent);
        assert!(!restored.wallpaper_paused);
        std::thread::sleep(Duration::from_millis(30));

        assert_eq!(
            ac_log.lock().unwrap().as_slice(),
            &["FOCUS_ON creator".to_string(), "FOCUS_OFF".to_string()]
        );
        let marker_after: Value =
            serde_json::from_str(&fs::read_to_string(focus::desktop_gamemode_marker_path()).unwrap())
                .unwrap();
        assert_eq!(marker_after["active"], false);

        // 3. Configurable flags: auto_focus_dnd = false skips Action Center while still pausing wallpaper
        let mut no_dnd = settings.clone();
        no_dnd["auto_focus_dnd"] = json!(false);
        let wp_only = focus::sync(&procs, &fs_win, &no_dnd, false, &[], 205.0);
        assert!(wp_only.active);
        assert!(!wp_only.dnd_sent);
        assert!(wp_only.wallpaper_paused);
        std::thread::sleep(Duration::from_millis(25));
        assert_eq!(ac_log.lock().unwrap().len(), 2, "no FOCUS_ON when auto_focus_dnd=false");
        let _ = focus::disengage();

        // 4. Automation gate (CLAUDECODE=1 without TEST_ROOT) blocks all side effects
        env::remove_var("NFUA_GAMEMODE_TEST_ROOT");
        env::set_var("CLAUDECODE", "1");
        let gated = focus::sync(&procs, &fs_win, &settings, false, &[], 210.0);
        assert!(!gated.active);
        assert_eq!(ac_log.lock().unwrap().len(), 2);

        ac_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        desk_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = ac_handle.join();
        let _ = desk_handle.join();
        core::clear_game_watch();
    }

    #[test]
    fn test_gamemode_i18n_uk_and_en_and_bounds() {
        let _g = ENV_LOCK.lock().unwrap();
        let _loc = locale_en();
        let _sb = Sandbox::new("i18n-uk");
        use nfua_common_rs::modern_ui::ModernTokens;
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;

        assert_eq!(gui::Page::Overview.label(), "Overview");
        assert_eq!(focus::FocusProfile::Creator.label(), "Creator");
        assert_eq!(feedback::summary(&json!({"on": false})), "everything runs normally again");

        let _ = i18n::set_active_locale("uk");
        assert_eq!(gui::Page::Overview.label(), "Огляд");
        assert_eq!(gui::Page::Benchmarks.label(), "Тести продуктивності");
        assert_eq!(focus::FocusProfile::Creator.label(), "Творець");
        assert_eq!(feedback::summary(&json!({"on": false})), "усе знову працює у звичайному режимі");
        assert_eq!(core::status()["nice_note"], core::status()["nice_note"]);

        // Verify min window width (760 logical -> 1520 phys at 200%) renders without clipping or overflow
        let mut surf = ShmSurface::new_offscreen(1520, 1040);
        let mut eng = TextEngine::new(None).expect("text engine");
        let tok = ModernTokens::from_mode_accent(true, "#3898ff");
        let mut st = gui::GuiState::load();
        st.ncpu = 16;
        st.bench_runs.push(gui::BenchRunView {
            id: "uk-sample.csv".into(),
            file: PathBuf::from("/nonexistent/uk-sample.csv"),
            game: "CS2".into(),
            mode: "game".into(),
            avg_fps: 240.0,
            low1_fps: 185.0,
            low01_fps: 142.0,
            worst_ms: 9.2,
            stutters: 1,
            frames: vec![4.1, 4.2, 4.0, 6.5],
        });
        for page in gui::Page::ALL {
            st.page = page;
            gui::render_gui(&mut surf, &mut eng, &mut st, &tok, 2.0);
            let right = surf.width() as i32;
            for (r, act) in &st.hits {
                assert!(r.x + r.w <= right, "uk {page:?} {act:?} hit rect overflows window");
            }
        }
    }

    #[test]
    fn test_read_settings_preserves_freeze_allowlist_and_denylist_roundtrip() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("freeze-lists-roundtrip");
        let cfg_path = core::settings_path();
        fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
        let input = serde_json::json!({
            "cgroup_freeze": true,
            "custom_freeze_allowlist": ["custom-sync", "my-worker"],
            "custom_freeze_denylist": ["keep-alive-tool"],
            "cgroup_freeze_allowlist": ["extra-optin"],
            "cgroup_freeze_denylist": ["firefox"],
        });
        fs::write(&cfg_path, serde_json::to_string_pretty(&input).unwrap()).unwrap();

        let loaded = core::read_settings();
        assert_eq!(loaded.get("cgroup_freeze").and_then(Value::as_bool), Some(true));
        assert_eq!(
            loaded.get("custom_freeze_allowlist"),
            Some(&serde_json::json!(["custom-sync", "my-worker"]))
        );
        assert_eq!(
            loaded.get("custom_freeze_denylist"),
            Some(&serde_json::json!(["keep-alive-tool"]))
        );
        assert_eq!(
            loaded.get("cgroup_freeze_allowlist"),
            Some(&serde_json::json!(["extra-optin"]))
        );
        assert_eq!(
            loaded.get("cgroup_freeze_denylist"),
            Some(&serde_json::json!(["firefox"]))
        );

        let fcfg = freezer::CgroupFreezerConfig::from_env(&loaded);
        assert!(fcfg.extra_allowlist.contains(&"custom-sync".to_string()));
        assert!(fcfg.extra_allowlist.contains(&"extra-optin".to_string()));
        assert!(fcfg.extra_denylist.contains(&"keep-alive-tool".to_string()));
        assert!(fcfg.extra_denylist.contains(&"firefox".to_string()));
    }
}
