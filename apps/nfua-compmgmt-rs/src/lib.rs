//! Computer Management (`nfua-compmgmt-rs`) — native 1:1 X11 MMC console for NFUA OS.

mod dialogs_local;
mod draw_modern;
mod embed;
mod icons;
mod perf;
mod shares;
mod snapins;
mod theme_mmc;
mod ui;
mod users;
mod wake;

use std::env;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::paths;
use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::{json, Map, Value};

use crate::ui::RunOptions;

const HELP_TEXT: &str = "\
Computer Management (compmgmt.msc) for NFUA OS.

    nfua-compmgmt [SNAP-IN]          open Computer Management (or bring it to the front) on a
                                     snap-in: taskschd, eventvwr, fsmgmt, lusrmgr, users, groups,
                                     perfmon, devmgmt, msinfo, diskmgmt, services, compmgmt
                                     (with or without .msc)
    nfua-compmgmt --list [--json]    the console tree: every node, where it comes from and its
                                     state (embed / window / not_installed / missing / builtin);
                                     read-only, no window
    nfua-compmgmt --status           JSON: running, pid, the node shown, the hosted apps and their
                                     processes, theme fields (also when not running)
    nfua-compmgmt --get KEY | --set KEY=VALUE | --do refresh
    nfua-compmgmt --keys [--json]    list configurable settings and actions
    nfua-compmgmt --standalone       run an isolated instance without single-instance handover
    nfua-compmgmt --quit             close the window (and the apps shown in it)

Exit codes: 0 done, 1 refused / not running / nothing matches, 2 usage.
Nothing here changes the system. The snap-ins are the shell's own apps, each in its own process,
each with its own change gate (an automation session stays read-only in every one of them).";

pub fn build_keys() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            "View > Theme: follow the shell (apps key), or pin Dark / Light",
        ),
    );
    keys.insert(
        "actions_pane",
        KeySpec::bool(true, "View > Customize > Action pane"),
    );
    keys.insert(
        "console_tree",
        KeySpec::bool(true, "View > Customize > Console tree"),
    );
    keys.insert(
        "toolbar",
        KeySpec::bool(true, "View > Customize > Standard toolbar"),
    );
    keys.insert(
        "statusbar",
        KeySpec::bool(true, "View > Customize > Status bar"),
    );
    keys.insert(
        "refresh",
        KeySpec::Action {
            help: "read the shown page again (Refresh)".to_string(),
        },
    );
    keys
}

fn settings_path() -> PathBuf {
    paths::config_dir(snapins::FILES_APP)
        .unwrap_or_else(|_| paths::safe_tmp_dir("compmgmt"))
        .join("settings.json")
}

fn state_path() -> PathBuf {
    paths::config_dir(snapins::FILES_APP)
        .unwrap_or_else(|_| paths::safe_tmp_dir("compmgmt"))
        .join("state.json")
}

fn stopped_state(cfg_path: &std::path::Path) -> Map<String, Value> {
    let mut st = Map::new();
    st.insert("visible".into(), json!(false));
    let setting = config::read(cfg_path)
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("follow")
        .to_string();
    let snap = theme::current_theme();
    let eff = match setting.as_str() {
        "dark" => "dark",
        "light" => "light",
        _ => snap.mode(ThemeTarget::Apps).as_str(),
    };
    st.insert("theme".into(), json!(eff));
    st.insert("theme_which".into(), json!("apps"));
    st.insert("theme_setting".into(), json!(setting));
    st.insert("ui_style".into(), json!(theme_mmc::resolve_ui_style().as_str()));
    st.insert("has_light".into(), json!(true));
    st
}

fn run_cli(args: &[String]) -> i32 {
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{HELP_TEXT}");
        return cli::OK;
    }

    let keys = build_keys();
    let cfg = settings_path();
    let sock = ipc::socket_path(snapins::APP_NAME, false);

    if let Some(first) = args.first() {
        if cli::HOOKS.contains(&first.as_str()) {
            let mut out = io::stdout();
            let mut err = io::stderr();
            if let Some(code) = cli::run_hooks(
                args,
                snapins::APP_NAME,
                &keys,
                Some(&sock),
                &cfg,
                true,
                || stopped_state(&cfg),
                || ipc::lock_pid(snapins::APP_NAME),
                &mut out,
                &mut err,
            ) {
                return code;
            }
        }
    }

    if args.first().map(String::as_str) == Some("--list") {
        let mut as_json = false;
        for a in &args[1..] {
            if a == "--json" {
                as_json = true;
            } else {
                eprintln!("{}: unknown option {a} for --list", snapins::APP_NAME);
                return cli::USAGE;
            }
        }
        if as_json {
            let rows = snapins::listing();
            let payload = json!({ "nodes": rows });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into())
            );
        } else {
            println!("{}", snapins::format_listing_text());
        }
        return cli::OK;
    }

    if args.first().map(String::as_str) == Some("--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return cli::OK;
    }

    // Parse remaining GUI launch flags: [--standalone] [--shot PATH] [SNAP-IN]
    let mut standalone = false;
    let mut shot_path: Option<PathBuf> = None;
    let mut select_word: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--standalone" {
            standalone = true;
        } else if a == "--shot" {
            i += 1;
            let Some(p) = args.get(i) else {
                eprintln!("{}: --shot requires a file path", snapins::APP_NAME);
                return cli::USAGE;
            };
            shot_path = Some(PathBuf::from(p));
            standalone = true;
        } else if a.starts_with('-') || select_word.is_some() {
            eprintln!(
                "{}: unknown argument {a} (see --help)",
                snapins::APP_NAME
            );
            return cli::USAGE;
        } else {
            if snapins::resolve(a).is_none() {
                eprintln!(
                    "{}: no snap-in called {a} (see --list)",
                    snapins::APP_NAME
                );
                return cli::USAGE;
            }
            select_word = Some(a.clone());
        }
        i += 1;
    }

    if !standalone {
        let msg = match select_word.as_deref() {
            Some(s) => format!("SELECT\t{s}"),
            None => "SHOW".to_string(),
        };
        match ipc::ask(&sock, &msg, Duration::from_secs(5)) {
            AskResult::Reply(reply) => {
                if let Some(err) = reply.strip_prefix("ERR ") {
                    eprintln!("{}: {err}", snapins::APP_NAME);
                    return cli::REFUSED;
                }
                return cli::OK;
            }
            AskResult::NoReply => {
                eprintln!(
                    "{}: the open Computer Management does not answer",
                    snapins::APP_NAME
                );
                return cli::REFUSED;
            }
            AskResult::NoServer => {}
        }

        let _lock = match InstanceLock::acquire_app(snapins::APP_NAME) {
            Ok(Some(lock)) => lock,
            Ok(None) => {
                let handed = ipc::hand_over(
                    &sock,
                    &msg,
                    Duration::from_secs(8),
                    Duration::from_secs(2),
                );
                return if handed.is_some() {
                    cli::OK
                } else {
                    cli::REFUSED
                };
            }
            Err(_) => return cli::REFUSED,
        };

        let server = LineServer::bind(&sock).ok().flatten();
        let code = ui::run_window(
            cfg,
            state_path(),
            keys,
            server,
            RunOptions {
                initial_node: select_word,
                standalone: false,
                shot_path,
            },
        );
        drop(_lock);
        code
    } else {
        ui::run_window(
            cfg,
            state_path(),
            keys,
            None,
            RunOptions {
                initial_node: select_word,
                standalone: true,
                shot_path,
            },
        )
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode  {
    let _ = nfua_common_rs::i18n::reload_active_locale();
    let args: Vec<String> = env::args().skip(1).collect();
    let code = run_cli(&args);
    ExitCode::from((code & 0xff) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_tree_structure_and_resolve() {
        assert_eq!(snapins::NODES.len(), 18);
        let top_ids: Vec<&str> = snapins::NODES.iter().take(3).map(|n| n.id).collect();
        assert_eq!(top_ids, vec!["compmgmt", "systemtools", "taskschd"]);

        let sys_names: Vec<&str> = snapins::children_of("systemtools")
            .into_iter()
            .map(|n| n.name)
            .collect();
        assert_eq!(
            sys_names,
            vec![
                "Task Scheduler",
                "Event Viewer",
                "Shared Folders",
                "Local Users and Groups",
                "Performance",
                "Device Manager",
                "System Information",
            ]
        );
        assert_eq!(
            snapins::children_of("storage")
                .into_iter()
                .map(|n| n.name)
                .collect::<Vec<_>>(),
            vec!["Disk Management"]
        );
        assert_eq!(
            snapins::children_of("servicesapps")
                .into_iter()
                .map(|n| n.name)
                .collect::<Vec<_>>(),
            vec!["Services"]
        );

        let cases = [
            ("devmgmt", Some("devmgmt")),
            ("devmgmt.msc", Some("devmgmt")),
            ("DISKMGMT.MSC", Some("diskmgmt")),
            ("services.msc", Some("services")),
            ("eventvwr", Some("eventvwr")),
            ("taskschd.msc", Some("taskschd")),
            ("fsmgmt", Some("fsmgmt")),
            ("lusrmgr.msc", Some("lusrmgr")),
            ("users", Some("lusrmgr/users")),
            ("groups", Some("lusrmgr/groups")),
            ("perfmon", Some("perfmon")),
            ("Device Manager", Some("devmgmt")),
            ("compmgmt.msc", Some("compmgmt")),
            ("msinfo", Some("msinfo")),
            ("msinfo32", Some("msinfo")),
            ("System Information", Some("msinfo")),
            ("wmimgmt.msc", Some("msinfo")),
            ("nonsense", None),
            ("", None),
        ];
        for (w, want) in cases {
            assert_eq!(snapins::resolve(w), want, "resolve({w:?})");
        }
    }

    #[test]
    fn test_hook_probe_and_app_states() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = env::temp_dir().join(format!("nfua-compmgmt-test-hooks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let apps = tmp.join("apps");
        let bin = tmp.join("bin");
        fs::create_dir_all(apps.join("nfua-services")).unwrap();
        fs::create_dir_all(apps.join("nfua-devmgr")).unwrap();
        fs::create_dir_all(&bin).unwrap();

        fs::write(
            apps.join("nfua-services/run.py"),
            "spec = embed.parse(sys.argv)\n",
        )
        .unwrap();
        assert!(!snapins::has_hook(&apps.join("nfua-services")));

        fs::write(
            apps.join("nfua-services/app.py"),
            "qembed.attach(win, spec)\n",
        )
        .unwrap();
        assert!(snapins::has_hook(&apps.join("nfua-services")));

        fs::write(apps.join("nfua-devmgr/run.py"), "print('hi')\n").unwrap();
        assert!(!snapins::has_hook(&apps.join("nfua-devmgr")));

        env::set_var("NFUA_COMPMGMT_APPS", &apps);
        env::set_var("NFUA_COMPMGMT_BIN", &bin);

        assert_eq!(snapins::node_state("services"), "embed");
        assert_eq!(snapins::node_state("devmgmt"), "window");
        assert_eq!(snapins::node_state("taskschd"), "missing");
        assert_eq!(snapins::node_state("fsmgmt"), "not_installed");
        assert_eq!(snapins::node_state("wmimgmt"), "missing");
        assert_eq!(snapins::node_state("msinfo"), "missing");

        // System Information never claims `--embed-into`: even with a hooked run.py it opens
        // in its own window.
        fs::create_dir_all(apps.join("nfua-msinfo")).unwrap();
        fs::write(
            apps.join("nfua-msinfo/run.py"),
            "embed.parse(sys.argv)\nembed.attach(win, spec)\n",
        )
        .unwrap();
        assert_eq!(snapins::node_state("msinfo"), "window");
        assert!(!snapins::is_node_greyed("msinfo"));
        assert_eq!(snapins::node_state("lusrmgr"), "builtin");

        let sh_bin = bin.join("nfua-sharing");
        fs::write(&sh_bin, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&sh_bin, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(snapins::node_state("fsmgmt"), "builtin");
        assert_eq!(snapins::node_state("fsmgmt/sessions"), "builtin");

        // nfua-accounts with hook hides lusrmgr/users & lusrmgr/groups in listing
        fs::create_dir_all(apps.join("nfua-accounts")).unwrap();
        fs::write(
            apps.join("nfua-accounts/run.py"),
            "embed.parse(sys.argv)\nembed.attach(win, spec)\n",
        )
        .unwrap();
        assert!(snapins::accounts_hosted());
        assert_eq!(snapins::node_state("lusrmgr"), "embed");
        let list = snapins::listing();
        assert!(!list.iter().any(|r| r.id == "lusrmgr/users"));
        assert_eq!(list.len(), 16);

        env::remove_var("NFUA_COMPMGMT_APPS");
        env::remove_var("NFUA_COMPMGMT_BIN");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_native_rust_snapins_embed_state() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = env::temp_dir().join(format!(
            "nfua-compmgmt-test-native-embed-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let bin = tmp.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for name in [
            "nfua-tasksched",
            "nfua-eventviewer",
            "nfua-accounts",
            "nfua-devmgr",
            "nfua-diskmgmt",
            "nfua-services",
        ] {
            let p = bin.join(name);
            fs::write(&p, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        env::remove_var("NFUA_COMPMGMT_APPS");
        env::set_var("NFUA_COMPMGMT_BIN", &bin);

        for node_id in [
            "taskschd",
            "eventvwr",
            "lusrmgr",
            "devmgmt",
            "diskmgmt",
            "services",
        ] {
            let info = snapins::app_info(node_id).expect("app_info");
            assert_eq!(info.state, "embed", "native snap-in {node_id} should embed");
            assert_eq!(snapins::node_state(node_id), "embed");
        }
        assert!(snapins::accounts_hosted());

        env::remove_var("NFUA_COMPMGMT_BIN");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_users_fixture_and_shares_fixture() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = env::temp_dir().join(format!("nfua-compmgmt-test-fx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let users_fx = tmp.join("users.json");
        fs::write(
            &users_fx,
            serde_json::to_string(&json!({
                "login_defs": {"UID_MIN": 1000, "UID_MAX": 60000},
                "passwd": [
                    "root:x:0:0:root:/root:/bin/bash",
                    "daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin",
                    "alice:x:1000:1000:Alice Example,,,:/home/alice:/bin/bash",
                    "bob:x:1001:1001:Bob Example,,,:/home/bob:/bin/bash",
                    "kiosk:x:1002:1002:Kiosk,,,:/home/kiosk:/usr/sbin/nologin"
                ],
                "group": [
                    "root:x:0:",
                    "sudo:x:27:alice",
                    "sambashare:x:120:alice,bob",
                    "alice:x:1000:",
                    "bob:x:1001:",
                    "kiosk:x:1002:"
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        env::set_var("NFUA_COMPMGMT_USERS_FIXTURE", &users_fx);
        let snap = users::UsersSnapshot::load();
        let names: Vec<&str> = snap.accounts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(&names[..3], &["alice", "bob", "kiosk"]);
        let alice = snap.account("alice").unwrap();
        assert!(alice.admin);
        assert_eq!(alice.description(), "Administrator");
        assert_eq!(alice.full, "Alice Example");
        assert!(!snap.account("kiosk").unwrap().can_sign_in());
        assert_eq!(snap.account("bob").unwrap().description(), "Standard user");
        assert_eq!(snap.group("sambashare").unwrap().all_members(), vec!["alice", "bob"]);
        env::remove_var("NFUA_COMPMGMT_USERS_FIXTURE");

        // Stand-in samba tools
        let samba_dir = tmp.join("samba");
        fs::create_dir_all(&samba_dir).unwrap();
        let tp = samba_dir.join("testparm");
        fs::write(
            &tp,
            "#!/bin/sh\ncat <<'EOF'\n[global]\nworkgroup = WORKGROUP\n[printers]\npath = /var/tmp\nprintable = yes\ncomment = All Printers\nEOF\n",
        )
        .unwrap();
        fs::set_permissions(&tp, fs::Permissions::from_mode(0o755)).unwrap();
        let net = samba_dir.join("net");
        fs::write(
            &net,
            "#!/bin/sh\ncat <<'EOF'\n[Documents]\npath=/tmp/docs\ncomment=Shared docs\nEOF\n",
        )
        .unwrap();
        fs::set_permissions(&net, fs::Permissions::from_mode(0o755)).unwrap();

        let sess_fx = tmp.join("smbstatus.json");
        fs::write(
            &sess_fx,
            serde_json::to_string(&json!({
                "sessions": {
                    "1": {
                        "session_id": "1",
                        "username": "alice",
                        "remote_machine": "192.0.2.10",
                        "session_dialect": "SMB3_11",
                        "auth_session_info": {"guest": false}
                    }
                },
                "tcons": {
                    "t1": {"service": "Documents"},
                    "t2": {"service": "Documents"}
                },
                "open_files": {
                    "f1": {
                        "service_path": "/tmp/docs",
                        "filename": "report.odt",
                        "locks": [],
                        "opens": {
                            "o1": {"uid": "alice", "access_mask": {"READ_DATA": true, "WRITE_DATA": true}}
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        env::set_var("NFUA_COMPMGMT_SAMBA_BIN", &samba_dir);
        env::set_var("NFUA_COMPMGMT_SMBD_RUNNING", "1");
        env::set_var("NFUA_COMPMGMT_SESSIONS_FIXTURE", &sess_fx);
        let sh = shares::SharesSnapshot::load();
        assert!(sh.installed && sh.running);
        assert_eq!(sh.why, "");
        assert_eq!(sh.shares.len(), 2);
        let doc = sh.share("Documents").unwrap();
        assert!(doc.user_share);
        assert_eq!(doc.connections, Some(2));
        assert_eq!(sh.sessions.len(), 1);
        assert_eq!(sh.sessions[0].open_files, 1);
        assert_eq!(sh.open_files[0].mode, "Write + Read");

        env::remove_var("NFUA_COMPMGMT_SAMBA_BIN");
        env::remove_var("NFUA_COMPMGMT_SMBD_RUNNING");
        env::remove_var("NFUA_COMPMGMT_SESSIONS_FIXTURE");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_hosted_lusrmgr_uses_hosted_page_not_empty_tables() {
        use crate::snapins::NodeKind;
        use crate::ui::{content_view_for, ContentView};
        // Regression: with User Accounts installed, "lusrmgr" is a hosted node and the
        // built-in user tables are never filled; it must show the hosted-tool page
        // (Starting / Stopped, Start again, Open in its own window), not an empty table.
        assert_eq!(
            content_view_for("lusrmgr", Some(NodeKind::Hosted)),
            ContentView::HostedTool
        );
        assert_eq!(
            content_view_for("lusrmgr", Some(NodeKind::Users)),
            ContentView::Users
        );
        assert_eq!(
            content_view_for("lusrmgr/groups", Some(NodeKind::Users)),
            ContentView::Users
        );
        assert_eq!(content_view_for("compmgmt", Some(NodeKind::Folder)), ContentView::Overview);
        assert_eq!(content_view_for("fsmgmt/shares", Some(NodeKind::Shares)), ContentView::Shares);
        assert_eq!(content_view_for("perfmon", Some(NodeKind::Perf)), ContentView::Perf);
        assert_eq!(content_view_for("services", Some(NodeKind::Hosted)), ContentView::HostedTool);
    }

    #[test]
    fn test_overview_count_labels_singular_plural() {
        use crate::ui::count_label;
        assert_eq!(count_label(1, "User", "Users"), "1 User");
        assert_eq!(count_label(0, "User", "Users"), "0 Users");
        assert_eq!(count_label(24, "Service", "Services"), "24 Services");
        assert_eq!(count_label(1, "Share", "Shares"), "1 Share");
    }

    #[test]
    fn test_nav_arrows_enabled_vs_disabled_contrast() {
        // Regression: enabled Back / Forward were drawn in the dim glyph colour, so in Light
        // mode an enabled arrow (154,162,176) was nearly the same as a disabled one (176,177,179).
        fn darkest(p: &nfua_common_rs::icon_loader::IconPixmap) -> u32 {
            p.rgba
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[3] > 200)
                .map(|px| px[0] as u32 + px[1] as u32 + px[2] as u32)
                .min()
                .unwrap_or(765)
        }
        fn brightest(p: &nfua_common_rs::icon_loader::IconPixmap) -> u32 {
            p.rgba
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[3] > 200)
                .map(|px| px[0] as u32 + px[1] as u32 + px[2] as u32)
                .max()
                .unwrap_or(0)
        }
        let light = theme_mmc::MmcPalette::for_mode(theme::ThemeMode::Light, "#0078d7");
        let dark = theme_mmc::MmcPalette::for_mode(theme::ThemeMode::Dark, "#0078d7");
        for name in ["back", "forward"] {
            let mut ic = icons::MmcIcons::new();
            let on = darkest(ic.get(name, 28, &light, false));
            assert!(on < 3 * 0x60, "light {name} enabled too pale: {on}");
            let on_dark = brightest(ic.get(name, 28, &dark, false));
            assert!(on_dark > 3 * 0xc0, "dark {name} enabled too dim: {on_dark}");
        }
    }

    #[test]
    fn test_plain_xembed_child_adoption_rules() {
        use crate::embed::{should_adopt_plain_child, HostState};
        // Regression: Event Viewer / Device Manager / User Accounts only reparent into the
        // slot (no stdout EMBED line); they were hidden, then killed after 15 s.
        let slot = 0x20_0009;
        assert!(should_adopt_plain_child(HostState::Starting, 0, slot, slot, 0x40_0000));
        // not in our slot
        assert!(!should_adopt_plain_child(HostState::Starting, 0, slot, 0x20_0000, 0x40_0000));
        // already has a child / not starting any more
        assert!(!should_adopt_plain_child(HostState::Starting, 0x40_0000, slot, slot, 0x40_0001));
        assert!(!should_adopt_plain_child(HostState::Ready, 0, slot, slot, 0x40_0000));
        assert!(!should_adopt_plain_child(HostState::Failed, 0, slot, slot, 0x40_0000));
        assert!(!should_adopt_plain_child(HostState::Ended, 0, slot, slot, 0x40_0000));
        // the slot itself is never its own child
        assert!(!should_adopt_plain_child(HostState::Starting, 0, slot, slot, slot));
    }

    #[test]
    fn test_slot_is_sized_before_snapin_start() {
        use crate::ui::{expected_embed_rect, Rect};
        // Regression: the slot was 100x100 when the snap-in started; Device Manager laid out at
        // that size and panicked (`min > max` in a clamp) before its first frame.
        let r = expected_embed_rect(Rect::new(900, 0, 2900, 2000), 92, 1800, 1280);
        assert_eq!(r, Rect::new(900, 92, 2900, 1908));
        let first = expected_embed_rect(Rect::default(), 92, 1800, 1280);
        assert_eq!((first.w, first.h), (1800, 1280));
        assert!(first.w > 100 && first.h > 100);

        // Regression: after a page without an embedded snap-in, embed_rect is empty; syncing
        // then resized every slot + child to 1x1 (Device Manager panicked at 1 px height).
        use crate::ui::slot_rect_for_sync;
        let expected = Rect::new(900, 92, 2900, 1908);
        assert_eq!(slot_rect_for_sync(Rect::default(), expected), expected);
        assert_eq!(slot_rect_for_sync(Rect::new(0, 0, 1, 1), expected), expected);
        let live = Rect::new(900, 92, 2000, 1500);
        assert_eq!(slot_rect_for_sync(live, expected), live);
    }

    #[test]
    fn test_overview_scroll_height_counts_stacked_snapshot_cards() {
        use crate::ui::snapshot_strip_h;
        // Regression: on a narrow pane the 3 snapshot cards stack, but the scroll height still
        // counted one row, so the Services card could never be scrolled into view.
        let (snap_h, row_pad, stack_pad) = (164, 40, 64);
        assert_eq!(snapshot_strip_h(3, snap_h, row_pad, stack_pad), 204);
        let stacked = snapshot_strip_h(1, snap_h, row_pad, stack_pad);
        assert_eq!(stacked, 3 * 164 + 64);
        assert!(stacked - snapshot_strip_h(3, snap_h, row_pad, stack_pad) >= 2 * snap_h);
    }

    #[test]
    fn test_perf_formatting_and_sample() {
        assert_eq!(perf::fmt_uptime(0.0), "0:00:00:00");
        assert_eq!(perf::fmt_uptime(90061.0), "1:01:01:01");
        assert_eq!(perf::fmt_thousands(42054), "42,054");
        assert_eq!(perf::fmt_thousands(594), "594");
        let mut p = perf::PerfSampler::default();
        p.sample();
        assert!(p.total_mb.unwrap_or(0) > 0);
        assert!(p.procs.unwrap_or(0) > 0);
        assert_eq!(p.rows().len(), 7);
    }

    #[test]
    fn test_hosted_env_preserves_automation_gates() {
        let _g = ENV_LOCK.lock().unwrap();
        env::set_var("CLAUDE_CODE_TEST_GATE", "1");
        env::set_var("DESKTOP_STARTUP_ID", "strip-me");
        let map = snapins::hosted_env();
        assert_eq!(map.get("CLAUDE_CODE_TEST_GATE").map(String::as_str), Some("1"));
        assert!(!map.contains_key("DESKTOP_STARTUP_ID"));
        assert_eq!(map.get("NFUA_COMPMGMT_HOSTED").map(String::as_str), Some("1"));
        env::remove_var("CLAUDE_CODE_TEST_GATE");
        env::remove_var("DESKTOP_STARTUP_ID");
    }

    #[test]
    fn test_icons_and_base64() {
        let pal_d = theme_mmc::MmcPalette::for_mode(theme::ThemeMode::Dark, "#0078d7");
        let pal_l = theme_mmc::MmcPalette::for_mode(theme::ThemeMode::Light, "#0078d7");
        let mut ic = icons::MmcIcons::new();
        for name in [
            "computer",
            "tools",
            "taskschd",
            "eventvwr",
            "fsmgmt",
            "lusrmgr",
            "users",
            "groups",
            "perfmon",
            "devmgmt",
            "storage",
            "diskmgmt",
            "servicesapps",
            "services",
            "msinfo",
            "back",
            "forward",
            "up",
            "tree",
            "properties",
            "refresh",
            "help",
            "pane",
        ] {
            let p1 = ic.get(name, 32, &pal_d, false);
            assert_eq!((p1.w, p1.h), (32, 32));
            assert!(p1.rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 0), "icon {name} empty");
            let p2 = ic.get(name, 32, &pal_l, true);
            assert_eq!((p2.w, p2.h), (32, 32));
        }
        assert_eq!(icons::decode_base64("SGVsbG8=").as_deref(), Some(b"Hello".as_slice()));
    }

    #[test]
    fn test_compmgmt_renders_modern_classic_and_warm_themes_offscreen() {
        use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;
        use nfua_common_rs::theme::UiStyle;
        use nfua_common_rs::themes_gallery;

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("nfua-compmgmt-render-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mut app = ui::CompMgmtApp::new_isolated(dir.join("settings.json"), build_keys(), 2.0);
        let mut ic = icons::MmcIcons::new();

        let warm = themes_gallery::find_theme("warm-cream").unwrap();
        let warm_tok = theme_mmc::resolve_tokens_with(
            warm.modern_palette_id(),
            !warm.dark_mode,
            warm.accent_hex,
            &warm.modern_colors_map(),
            UiStyle::Modern,
        );
        let palettes = [
            theme_mmc::MmcPalette::for_mode_style(theme::ThemeMode::Dark, "#0078d7", UiStyle::Modern),
            theme_mmc::MmcPalette::for_mode_style(theme::ThemeMode::Light, "#0078d7", UiStyle::Modern),
            theme_mmc::MmcPalette::for_tokens(warm_tok, UiStyle::Modern),
            theme_mmc::MmcPalette::for_mode_style(theme::ThemeMode::Dark, "#e53935", UiStyle::Classic),
        ];

        for pal in palettes {
            app.pal = pal;
            ic.clear();
            for node in ["compmgmt", "lusrmgr/users", "perfmon", "msinfo", "services"] {
                app.select(node, None, 0, 0);
                let mut surf = ShmSurface::new_offscreen(1920, 1200);
                app.render(&mut surf, &mut text, &mut ic);
                // Ensure surface was painted with non-uniform content
                let px = surf.pixels();
                assert!(px.as_chunks::<4>().0.iter().any(|c| [c[2], c[1], c[0]] != [pal.canvas.0, pal.canvas.1, pal.canvas.2]));
            }
        }
        // Dark tokens resolve Titanium Neon cleanly
        let dark_tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#0078d7");
        let _ = dark_tok;
        let _ = fs::remove_dir_all(&dir);
    }
}
