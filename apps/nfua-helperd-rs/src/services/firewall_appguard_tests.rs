//! App Guard through the firewall service: fake root, kernel stand-in, the real request pipeline.

use super::*;
use crate::polkit::Verdict;
use crate::runner::{Io, Output, Runner};
use crate::services::appguard::abi;
use crate::services::appguard::fake::FakeGuard;
use crate::testing::{ok, snapshot, temp_root, Bench, ClosedGate, MockBus, OpenGate, TempRoot};
use std::sync::Mutex;

type Fields = HashMap<&'static str, ZValue<'static>>;

/// `nft`, `ip`, `systemd-run` and `systemctl` stand-ins.
#[derive(Default)]
struct Tools {
    calls: Mutex<Vec<String>>,
    scripts: Mutex<Vec<String>>,
    nft_fails: Mutex<bool>,
    run_fails: Mutex<bool>,
}

impl Runner for Tools {
    fn run_io(&self, tool: Tool, args: &[&str], io: Io<'_>) -> std::result::Result<Output, String> {
        self.calls.lock().unwrap().push(format!("{tool:?} {}", args.join(" ")));
        let fail = |m: &str| Ok(Output { ok: false, code: Some(1), stdout: String::new(), stderr: m.into() });
        match tool {
            Tool::Ip => ok("[]"),
            Tool::Nft => match args {
                ["list", ..] => ok("table inet nfua_firewall {\n    chain input {\n    }\n}\n"),
                _ => {
                    self.scripts.lock().unwrap().push(io.stdin.unwrap_or("").to_string());
                    if *self.nft_fails.lock().unwrap() {
                        fail("Error: synthetic nft failure")
                    } else {
                        ok("")
                    }
                }
            },
            Tool::SystemdRun => {
                if *self.run_fails.lock().unwrap() {
                    fail("Failed to start transient timer unit")
                } else {
                    ok("Running timer as unit: nfua-fw-revert.timer")
                }
            }
            Tool::Systemctl => ok(""),
            other => panic!("unexpected tool {other:?}"),
        }
    }
}

impl Tools {
    fn lines(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn last_script(&self) -> String {
        self.scripts.lock().unwrap().last().cloned().unwrap_or_default()
    }
}

struct Rig {
    r: TempRoot,
    b: Bench,
    tools: Arc<Tools>,
    guard: Arc<FakeGuard>,
    fw: Arc<Firewall>,
}

const CURL: &str = "/usr/bin/curl";
const GAME: &str = "/opt/game/game";

fn rig_with(tag: &str, gate: Arc<dyn crate::polkit::Gate>) -> Rig {
    let r = temp_root(tag);
    r.write(
        NFUA_FW_CONF,
        r#"{"enabled":true,"loglevel":"low","default_input":"drop","default_output":"accept","default_forward":"drop","ipv6":true}"#,
    );
    r.write("/sys/class/net/lan0/operstate", "up");
    r.write(CURL, "curl build 1");
    r.write(GAME, "game build 1");
    r.write("/usr/lib/systemd/systemd-resolved", "resolver");
    r.write("/etc/passwd", "root:x:0:0::/root:/bin/sh\nsystemd-resolve:x:991:991::/:/usr/sbin/nologin\n_apt:x:42:65534::/:/usr/sbin/nologin\n");
    let tools = Arc::new(Tools::default());
    let guard = Arc::new(FakeGuard::new());
    let fw = Arc::new(Firewall::with_guard(r.config(), tools.clone(), guard.clone()));
    let b = Bench::with(&r.config(), fw.clone(), Ok(Verdict::Authorized), gate);
    Rig { r, b, tools, guard, fw }
}

fn rig(tag: &str) -> Rig {
    rig_with(tag, Arc::new(OpenGate))
}

fn opts(pairs: &[(&'static str, ZValue<'static>)]) -> Fields {
    pairs.iter().map(|(k, v)| (*k, v.try_clone().unwrap())).collect()
}

fn asked(g: &Rig) -> Vec<String> {
    g.b.auth.asked.lock().unwrap().iter().map(|a| a.0.clone()).collect()
}

fn verdict(g: &Rig, path: &str, v: &str) -> String {
    g.b.text("SetAppVerdict", &(path, v, opts(&[])))
}

impl Rig {
    fn active(&self) -> Compiled {
        self.guard.active().map(|a| a.0).unwrap_or_default()
    }
    fn ident(&self, p: &str) -> abi::FwIdent {
        appguard::ident::ident_stat(&self.r.path(p)).unwrap()
    }
    fn app_flags(&self, p: &str) -> u32 {
        self.active().apps.get(&self.ident(p)).map_or(0, |a| a.flags)
    }
    fn state(&self) -> Value {
        self.b.json("GetState", &())
    }
}

#[test]
fn program_rules_go_to_the_kernel_not_to_nft() {
    let g = rig("ag-route");
    let mut f: Fields = HashMap::new();
    f.insert("name", "Block curl".into());
    f.insert("direction", "out".into());
    f.insert("action", "deny".into());
    f.insert("program", CURL.into());
    let id = g.b.text("AddRule", &(f,));
    // The old behaviour (a program-less drop of all outgoing traffic) is gone from nft.
    assert!(!g.tools.last_script().contains("Block curl"), "{}", g.tools.last_script());
    assert_ne!(g.app_flags(CURL) & abi::FWA_BLOCK_ALL, 0);
    let st = g.state();
    let row = st["rules"].as_array().unwrap().iter().find(|r| r["id"] == id.as_str()).unwrap().clone();
    assert_eq!((&row["layer"], &row["status"]), (&json!("appguard"), &json!("active")));
    assert_eq!(st["appguard"]["loaded"], true);
    // Turning the rule off empties the kernel side again.
    g.b.call("SetRulesEnabled", &(vec![id.clone()], false)).unwrap();
    assert!(g.guard.active().is_none());
    // Inbound rules with a program stay with nft as before.
    let mut inbound: Fields = HashMap::new();
    inbound.insert("name", "Game server".into());
    inbound.insert("direction", "in".into());
    inbound.insert("action", "allow".into());
    inbound.insert("protocol", "udp".into());
    inbound.insert("local_ports", "27015".into());
    inbound.insert("program", GAME.into());
    g.b.text("AddRule", &(inbound,));
    assert!(g.tools.last_script().contains("Game server"));
}

#[test]
fn one_click_verdicts_live_in_the_managed_group() {
    let g = rig("ag-click");
    let id = verdict(&g, CURL, "block");
    let rules = g.b.json("ListAppRules", &());
    assert_eq!(rules.as_array().unwrap().len(), 1);
    assert_eq!(rules[0]["id"], id.as_str());
    assert_eq!(rules[0]["display"], "Curl");
    assert_eq!(rules[0]["health"], "ok");
    assert_eq!(rules[0]["enforced"], true);
    let st = g.state();
    let row = &st["rules"][0];
    assert_eq!((&row["group"], &row["name"]), (&json!(super::guard_glue::APP_GROUP), &json!("App: Curl")));
    // The same app again updates the one rule.
    assert_eq!(verdict(&g, CURL, "allow"), id);
    assert_ne!(g.app_flags(CURL) & abi::FWA_ALLOW_ALL, 0);
    assert_eq!(g.state()["rules"].as_array().unwrap().len(), 1);
    // Default removes it.
    verdict(&g, CURL, "default");
    assert!(g.state()["rules"].as_array().unwrap().is_empty());
    assert!(g.guard.active().is_none());
    // Nothing else is accepted.
    assert_eq!(g.b.error("SetAppVerdict", &(CURL, "maybe", opts(&[]))), "Invalid");
    assert_eq!(g.b.error("SetAppVerdict", &("relative/x", "block", opts(&[]))), "Invalid");
    assert_eq!(g.b.error("SetAppVerdict", &(CURL, "block", opts(&[("bogus", true.into())]))), "Invalid");
    assert_eq!(g.b.error("SetAppVerdict", &("/usr/lib/systemd/systemd", "block", opts(&[]))), "Invalid");
}

#[test]
fn critical_apps_and_loopback_need_the_switch_password_and_a_confirmation() {
    let g = rig("ag-crit");
    let resolver = "/usr/lib/systemd/systemd-resolved";
    g.b.text("SetAppVerdict", &(resolver, "block", opts(&[])));
    assert!(asked(&g).iter().any(|a| a == SWITCH), "{:?}", asked(&g));
    let pending = g.b.json("GetAppGuard", &())["pending"].clone();
    let generation = pending["generation"].as_u64().unwrap();
    assert!(g
        .tools
        .lines()
        .iter()
        .any(|l| l.contains("SystemdRun --on-active=30s") && l.ends_with(&format!("--firewall-revert-unconfirmed {generation}"))));
    g.b.call("ConfirmGeneration", &(generation,)).unwrap();
    assert!(g.tools.lines().iter().any(|l| l == &format!("Systemctl stop nfua-fw-revert-{generation}.timer")));
    assert!(g.b.json("GetAppGuard", &())["pending"].is_null());
    // Loopback enforcement asks for the switch password too.
    let before = asked(&g).len();
    g.b.text("SetAppVerdict", &(CURL, "block", opts(&[("loopback", true.into())])));
    assert!(asked(&g)[before..].iter().any(|a| a == SWITCH));
    assert_ne!(g.app_flags(CURL) & abi::FWA_LOOPBACK, 0);
}

#[test]
fn unconfirmed_deny_by_default_reverts() {
    let g = rig("ag-revert");
    verdict(&g, CURL, "allow");
    let before = g.b.json("GetAppGuard", &())["generation"].as_u64().unwrap();
    let Ok(crate::services::registry::Done { reply: Reply::U64(generation), .. }) =
        g.b.call("SetAppGuardOptions", &(opts(&[("mode", "deny".into())]),))
    else {
        panic!("no generation")
    };
    assert!(generation > before);
    assert_eq!(g.active().mode, abi::FWM_DENY);
    // The 30 s passed: the job puts allow-by-default back.
    assert!(g.fw.revert_unconfirmed(generation).unwrap());
    assert_eq!(g.active().mode, abi::FWM_ALLOW);
    assert_eq!(g.b.json("GetAppGuard", &())["mode"], "allow");
    // A second run (or a stale generation) does nothing.
    assert!(!g.fw.revert_unconfirmed(generation).unwrap());
}

#[test]
fn a_risky_change_whose_timer_fails_is_undone_at_once() {
    let g = rig("ag-timer");
    verdict(&g, CURL, "allow");
    let before = g.guard.active().unwrap();
    *g.tools.run_fails.lock().unwrap() = true;
    let e = g.b.call("SetAppGuardOptions", &(opts(&[("mode", "deny".into())]),)).unwrap_err();
    assert!(e.message().contains("safety timer"), "{}", e.message());
    // Never left running without its 30 s revert: deny-by-default is gone again.
    assert_eq!(g.active().mode, abi::FWM_ALLOW);
    assert_eq!(g.b.json("GetAppGuard", &())["mode"], "allow");
    assert!(g.b.json("GetAppGuard", &())["pending"].is_null());
    assert_eq!(g.active(), before.0);
}

#[test]
fn a_second_risky_change_keeps_the_confirmed_baseline() {
    let g = rig("ag-baseline");
    verdict(&g, CURL, "allow");
    let confirmed = g.b.json("GetAppGuard", &())["generation"].as_u64().unwrap();
    g.b.call("SetAppGuardOptions", &(opts(&[("mode", "deny".into())]),)).unwrap();
    let first = g.b.json("GetAppGuard", &())["pending"].clone();
    assert_eq!(first["previous"].as_u64(), Some(confirmed));
    // Within the 30 s, another risky change: still back to the confirmed rules, not the first.
    g.b.text("SetAppVerdict", &("/usr/lib/systemd/systemd-resolved", "block", opts(&[])));
    let second = g.b.json("GetAppGuard", &())["pending"].clone();
    assert_eq!(second["previous"].as_u64(), Some(confirmed), "{second}");
    assert_ne!(second["generation"], first["generation"]);
    let old_timer = format!("Systemctl stop nfua-fw-revert-{}.timer", first["generation"].as_u64().unwrap());
    assert!(g.tools.lines().contains(&old_timer), "the first timer was left running");
    // The old timer firing does nothing; the new one goes all the way back.
    assert!(!g.fw.revert_unconfirmed(first["generation"].as_u64().unwrap()).unwrap());
    assert!(g.fw.revert_unconfirmed(second["generation"].as_u64().unwrap()).unwrap());
    assert_eq!(g.active().mode, abi::FWM_ALLOW);
    assert_eq!(g.app_flags("/usr/lib/systemd/systemd-resolved"), 0);
    assert_ne!(g.app_flags(CURL) & abi::FWA_ALLOW_ALL, 0);
}

#[test]
fn boot_reverts_a_change_that_was_never_confirmed() {
    let g = rig("ag-boot-pending");
    verdict(&g, CURL, "allow");
    g.b.call("SetAppGuardOptions", &(opts(&[("mode", "deny".into())]),)).unwrap();
    assert_eq!(g.active().mode, abi::FWM_DENY);
    // Reboot within the 30 s: the transient timer is gone.
    let fw = Firewall::with_guard(g.r.config(), g.tools.clone(), g.guard.clone());
    let lines = Mutex::new(Vec::new());
    let rc = super::boot_apply_with(fw, &|t: &str| lines.lock().unwrap().push(t.to_string()));
    assert_eq!(rc, 0);
    assert_eq!(g.active().mode, abi::FWM_ALLOW);
    assert!(lines.lock().unwrap().iter().any(|l| l.contains("never confirmed")), "{:?}", lines.lock().unwrap());
    let fresh = Firewall::with_guard(g.r.config(), g.tools.clone(), g.guard.clone());
    let st = fresh.get_app_guard().unwrap();
    assert!(st["pending"].is_null());
    assert_eq!(st["mode"], "allow");
}

#[test]
fn keep_existing_connections_is_honoured() {
    let g = rig("ag-keep");
    g.b.text("SetAppVerdict", &(CURL, "block", opts(&[("close_existing", false.into())])));
    assert_ne!(g.app_flags(CURL) & abi::FWA_BLOCK_ALL, 0);
    assert!(g.b.json("GetAppGuard", &())["last_close"].is_null(), "connections were closed anyway");
    g.b.text("SetAppVerdict", &(GAME, "block", opts(&[])));
    let lc = g.b.json("GetAppGuard", &())["last_close"].clone();
    assert!(lc["generation"].as_u64().is_some(), "{lc}");
}

#[test]
fn new_host_rules_close_the_connections_they_refuse() {
    use crate::services::appguard::monitor::Owned;
    use nfua_common_rs::net::sockdiag::DiagRow;
    let g = rig("ag-hostclose");
    verdict(&g, CURL, "allow");
    let before = g.guard.active().unwrap().0;
    let mut f = Fields::new();
    f.insert("action", "deny".into());
    f.insert("protocol", "tcp".into());
    f.insert("remote_addresses", vec!["203.0.113.9"].into());
    g.b.text("AddAppNetRule", &(CURL, f));
    let after = g.guard.active().unwrap().0;
    let k = g.ident(CURL);
    let changed = super::guard_glue::rules_changed(Some(&before), &after);
    assert_eq!(changed.into_iter().collect::<Vec<_>>(), vec![k]);
    assert!(super::guard_glue::rules_changed(Some(&after), &after).is_empty(), "nothing new");
    let conn = |ip: [u8; 4], ident| Owned {
        row: DiagRow {
            cookie: 1,
            dport: 443,
            state: 1,
            protocol: 6,
            family: 2,
            dst: std::array::from_fn(|i| if i < 4 { ip[i] } else { 0 }),
            ..DiagRow::default()
        },
        tgid: 10,
        start: 5,
        ident: Some(ident),
        exact: true,
    };
    let set = [k].into();
    assert!(super::guard_glue::refused_now(&after, &set, &conn([203, 0, 113, 9], k)));
    assert!(!super::guard_glue::refused_now(&after, &set, &conn([198, 51, 100, 1], k)));
    assert!(!super::guard_glue::refused_now(&after, &set, &conn([203, 0, 113, 9], g.ident(GAME))));
}

#[test]
fn critical_targets_are_found_under_any_name() {
    let g = rig("ag-crit-alias");
    g.r.write("/usr/bin/ssh", "ssh client");
    // A merged-/usr alias, a symlink and a hard link of a critical program.
    std::os::unix::fs::symlink("usr/bin", g.r.path("/bin")).unwrap();
    std::fs::create_dir_all(g.r.path("/home/u")).unwrap();
    std::os::unix::fs::symlink(g.r.path("/usr/bin/ssh"), g.r.path("/home/u/s")).unwrap();
    std::fs::hard_link(g.r.path("/usr/bin/ssh"), g.r.path("/home/u/hard")).unwrap();
    for p in ["/bin/ssh", "/home/u/s", "/home/u/hard"] {
        assert!(g.fw.critical_target(p, "exe").is_some(), "{p}");
    }
    assert!(g.fw.critical_target("/usr/bin/curl", "exe").is_none());
    assert!(g.fw.critical_target("ssh.service", "service").is_some());
    assert!(g.fw.critical_target("root", "uid").is_some());
    assert!(g.fw.critical_target("0", "uid").is_some());
    assert!(g.fw.critical_target("_apt", "uid").is_some());
    // Each entry point asks for the switch password and arms the revert (ssh.service runs).
    std::fs::create_dir_all(g.r.path("/sys/fs/cgroup/system.slice/ssh.service")).unwrap();
    let n = asked(&g).len();
    g.b.text("SetAppVerdict", &("/home/u/hard", "block", opts(&[])));
    assert!(asked(&g)[n..].iter().any(|a| a == SWITCH));
    let p = g.b.json("GetAppGuard", &())["pending"].clone();
    g.b.call("ConfirmGeneration", &(p["generation"].as_u64().unwrap(),)).unwrap();
    for (name, program, matcher) in [("svc", "ssh.service", "service"), ("usr", "root", "uid"), ("alias", "/bin/ssh", "")] {
        let mut f = Fields::new();
        f.insert("name", name.into());
        f.insert("direction", "out".into());
        f.insert("action", "deny".into());
        f.insert("program", program.into());
        f.insert("program_match", matcher.into());
        let n = asked(&g).len();
        g.b.text("AddRule", &(f,));
        assert!(asked(&g)[n..].iter().any(|a| a == SWITCH), "{name}");
        let p = g.b.json("GetAppGuard", &())["pending"].clone();
        assert!(p["generation"].as_u64().is_some(), "{name}: no confirm-or-revert");
        g.b.call("ConfirmGeneration", &(p["generation"].as_u64().unwrap(),)).unwrap();
    }
    // init under another name is refused outright.
    g.r.write("/usr/lib/systemd/systemd", "init");
    std::os::unix::fs::symlink(g.r.path("/usr/lib/systemd/systemd"), g.r.path("/home/u/i")).unwrap();
    assert_eq!(g.b.error("SetAppVerdict", &("/home/u/i", "block", opts(&[]))), "Invalid");
}

#[test]
fn rollback_and_cache_follow_the_kernel_not_memory() {
    let g = rig("ag-live-gen");
    verdict(&g, CURL, "block");
    let mine = g.guard.active().unwrap();
    // Another process (the revert timer, a refresh) switches the kernel back to nothing.
    {
        let other = Firewall::with_guard(g.r.config(), g.tools.clone(), g.guard.clone());
        other.change(|s, cfg| {
            let ids: Vec<String> = s.rules.keys().cloned().collect();
            for id in &ids {
                s.rules.remove(id);
            }
            s.order.clear();
            other.sync_nft(s, cfg, false)
        })
        .unwrap();
    }
    assert!(g.guard.active().is_none());
    // This process must notice: the same block again really goes to the kernel.
    verdict(&g, CURL, "block");
    let now = g.guard.active().expect("re-applied");
    assert!(now.1 > mine.1);
    assert_ne!(g.app_flags(CURL) & abi::FWA_BLOCK_ALL, 0);
    // A commit that switched before failing: the rollback looks at the kernel and puts the
    // earlier rules back instead of trusting its memory.
    let before = g.guard.active().unwrap();
    *g.guard.fail_after_switch.lock().unwrap() = Some("pin failed after the switch".into());
    let e = g.b.call("SetAppVerdict", &(GAME, "block", opts(&[]))).unwrap_err();
    assert!(e.message().contains("pin failed"), "{}", e.message());
    assert!(e.message().contains("the old rules are back"), "{}", e.message());
    // The kernel really runs the earlier rules again (as a new generation).
    let after = g.guard.active().unwrap();
    assert_eq!(after.0, before.0);
    assert!(after.1 > before.1);
    assert_ne!(g.app_flags(CURL) & abi::FWA_BLOCK_ALL, 0);
    assert_eq!(g.app_flags(GAME), 0);
}

#[test]
fn nft_failure_never_switches_the_kernel() {
    let g = rig("ag-nftfail");
    verdict(&g, CURL, "block");
    let gen_before = g.guard.active().unwrap().1;
    *g.tools.nft_fails.lock().unwrap() = true;
    assert_eq!(g.b.error("SetAppVerdict", &(GAME, "block", opts(&[]))), "Failed");
    let calls = g.guard.calls();
    assert_eq!(calls.last().map(String::as_str), Some("abandon"), "{calls:?}");
    assert_eq!(g.guard.active().unwrap().1, gen_before);
    assert_eq!(g.app_flags(GAME), 0);
    // The record did not keep the half change either.
    *g.tools.nft_fails.lock().unwrap() = false;
    assert_eq!(g.b.json("ListAppRules", &()).as_array().unwrap().len(), 1);
}

#[test]
fn a_failed_switch_rolls_everything_back() {
    let g = rig("ag-commitfail");
    verdict(&g, CURL, "block");
    *g.guard.fail_commit.lock().unwrap() = Some("map update failed".into());
    let e = g.b.call("SetAppVerdict", &(GAME, "block", opts(&[]))).unwrap_err();
    assert!(e.message().contains("map update failed"), "{}", e.message());
    *g.guard.fail_commit.lock().unwrap() = None;
    assert_eq!(g.b.json("ListAppRules", &()).as_array().unwrap().len(), 1);
    assert_ne!(g.app_flags(CURL) & abi::FWA_BLOCK_ALL, 0);
}

#[test]
fn undo_walks_back_through_generations() {
    let g = rig("ag-undo");
    verdict(&g, CURL, "block");
    verdict(&g, GAME, "block");
    assert_ne!(g.app_flags(GAME), 0);
    let Ok(crate::services::registry::Done { reply: Reply::U64(_), .. }) = g.b.call("UndoAppGuard", &()) else {
        panic!("undo failed")
    };
    assert_eq!(g.app_flags(GAME), 0);
    assert_ne!(g.app_flags(CURL), 0);
    g.b.call("UndoAppGuard", &()).unwrap();
    assert!(g.guard.active().is_none());
    assert_eq!(g.b.error("UndoAppGuard", &()), "Invalid");
    let hist = g.b.json("ListAppGuardHistory", &());
    assert!(hist.as_array().unwrap().len() >= 4);
}

#[test]
fn host_rules_and_their_checks() {
    let g = rig("ag-net");
    let id = g.b.text(
        "AddAppNetRule",
        &(GAME, opts(&[
            ("action", "deny".into()),
            ("protocol", "udp".into()),
            ("remote_addresses", vec!["203.0.113.0/24"].into()),
            ("remote_ports", "27015".into()),
        ])),
    );
    let flags = g.app_flags(GAME);
    assert_ne!(flags & abi::FWA_NET_RULES, 0);
    assert_ne!(flags & abi::FWA_UDP_RULES, 0);
    let rules = g.b.json("ListAppRules", &());
    assert_eq!((rules[0]["id"].as_str(), &rules[0]["host_rules"]), (Some(id.as_str()), &json!(true)));
    // Program rules match remote address/port/protocol only, on every network.
    for bad in [
        opts(&[("local_ports", "80".into()), ("protocol", "tcp".into())]),
        opts(&[("interface", "lan0".into())]),
        opts(&[("profiles", vec!["private"].into())]),
        opts(&[("app", "Web".into())]),
        opts(&[("program", "/x".into())]),
    ] {
        assert_eq!(g.b.error("AddAppNetRule", &(GAME, bad.clone())), "Invalid", "{bad:?}");
    }
}

#[test]
fn rule_fields_are_checked() {
    let g = rig("ag-fields");
    let add = |pairs: &[(&'static str, ZValue<'static>)]| {
        let mut f: Fields = HashMap::new();
        f.insert("name", "x".into());
        f.insert("direction", "out".into());
        f.insert("action", "deny".into());
        for (k, v) in pairs {
            f.insert(k, v.try_clone().unwrap());
        }
        g.b.call("AddRule", &(f,))
    };
    assert!(add(&[("program", "apt-daily.service".into()), ("program_match", "service".into())]).is_ok());
    assert!(add(&[("program", "_apt".into()), ("program_match", "uid".into())]).is_ok());
    assert!(add(&[("program", CURL.into()), ("program_match", "exe+children".into())]).is_ok());
    assert!(add(&[("program", "x.socket".into()), ("program_match", "service".into())]).is_err());
    assert!(add(&[("program", CURL.into()), ("program_match", "bogus".into())]).is_err());
    assert!(add(&[("loopback", true.into())]).is_err());
    assert!(add(&[("program", CURL.into()), ("loopback", "yes".into())]).is_err());
    let st = g.state();
    let kinds: Vec<&str> = st["rules"].as_array().unwrap().iter().filter_map(|r| r["program_match"].as_str()).collect();
    assert_eq!(kinds, vec!["service", "uid", "exe+children"]);
    let c = g.active();
    assert_eq!(c.uids.keys().copied().collect::<Vec<_>>(), vec![42]);
    // The unit is not running in the fake root: that rule waits.
    assert_eq!(c.waiting.len(), 1);
}

#[test]
fn export_and_import_keep_program_rules() {
    let g = rig("ag-export");
    g.b.text("SetAppVerdict", &(CURL, "block", opts(&[("match", "exe+children".into())])));
    let policy = g.b.text("ExportPolicy", &());
    let v: Value = serde_json::from_str(&policy).unwrap();
    let r = &v["rules"][0];
    assert_eq!((&r["program"], &r["program_match"]), (&json!(CURL), &json!("exe+children")));
    assert!(r.get("loopback").is_none());
    verdict(&g, CURL, "default");
    g.b.text("ImportPolicy", &(policy,));
    assert_ne!(g.app_flags(CURL) & abi::FWA_INHERIT, 0);
}

#[test]
fn boot_locks_the_network_down_when_rules_cannot_be_enforced() {
    let g = rig("ag-boot");
    verdict(&g, CURL, "block");
    *g.guard.unavailable.lock().unwrap() = Some("lockdown=confidentiality refuses BPF".into());
    *g.guard.state.lock().unwrap() = Default::default();
    let fw = Firewall::with_guard(g.r.config(), g.tools.clone(), g.guard.clone());
    let lines = Mutex::new(Vec::new());
    let rc = {
        let log = |t: &str| lines.lock().unwrap().push(t.to_string());
        super::boot_apply_with(fw, &log)
    };
    assert_eq!(rc, 1);
    let script = g.tools.last_script();
    assert!(script.contains("nfua-appguard-lockdown"), "{script}");
    assert!(script.contains("meta skuid 991 udp dport { 53, 853 } accept"));
    assert!(script.contains("policy drop"));
    // Its own table, outgoing only: the user's input and forward rules (SSH, file sharing,
    // bridged VMs) are never flushed.
    assert!(script.contains("table inet nfua_appguard_lockdown {"), "{script}");
    assert!(!script.contains("nfua_firewall"), "{script}");
    assert!(!script.contains("hook input") && !script.contains("hook forward"), "{script}");
    assert!(script.contains("mld2-listener-report"));
    assert!(lines.lock().unwrap().iter().any(|l| l.contains("locked down")));
    let fresh = Firewall::with_guard(g.r.config(), g.tools.clone(), g.guard.clone());
    let st = fresh.get_app_guard().unwrap();
    assert!(st["error"].as_str().unwrap().contains("confidentiality"), "{st}");
    // Once App Guard loads again, the lockdown table goes by itself.
    *g.guard.unavailable.lock().unwrap() = None;
    let fw = Firewall::with_guard(g.r.config(), g.tools.clone(), g.guard.clone());
    assert_eq!(super::boot_apply_with(fw, &|_| {}), 0);
    assert_eq!(g.tools.last_script(), super::guard_glue::lift_lockdown_nft_script());

    // fail=alert: only a message.
    let g2 = rig("ag-boot-alert");
    verdict(&g2, CURL, "block");
    g2.b.call("SetAppGuardOptions", &(opts(&[("fail", "alert".into())]),)).unwrap();
    *g2.guard.unavailable.lock().unwrap() = Some("no BTF".into());
    let fw2 = Firewall::with_guard(g2.r.config(), g2.tools.clone(), g2.guard.clone());
    let n = g2.tools.scripts.lock().unwrap().len();
    super::boot_apply_with(fw2, &|_| {});
    assert!(g2.tools.scripts.lock().unwrap()[n..].iter().all(|s| !s.contains("nfua-appguard-lockdown")));

    // No block rules and allow-by-default: a failure is only reported.
    let g3 = rig("ag-boot-none");
    verdict(&g3, CURL, "allow");
    *g3.guard.unavailable.lock().unwrap() = Some("no BTF".into());
    let fw3 = Firewall::with_guard(g3.r.config(), g3.tools.clone(), g3.guard.clone());
    assert_eq!(super::boot_apply_with(fw3, &|_| {}), 0);
}

#[test]
fn agent_sessions_can_look_but_not_change() {
    let g = rig_with("ag-gate", Arc::new(ClosedGate));
    for (m, e) in [
        ("SetAppVerdict", g.b.error("SetAppVerdict", &(CURL, "block", opts(&[])))),
        ("SetAppGuardOptions", g.b.error("SetAppGuardOptions", &(opts(&[("mode", "deny".into())]),))),
        ("UndoAppGuard", g.b.error("UndoAppGuard", &())),
        ("ConfirmGeneration", g.b.error("ConfirmGeneration", &(1u64,))),
        ("CloseConnections", g.b.error("CloseConnections", &(vec![(1u64, 2u64, "tcp")],))),
        ("AddAppNetRule", g.b.error("AddAppNetRule", &(CURL, opts(&[])))),
    ] {
        assert_eq!(e, "AutomationSession", "{m}");
    }
    assert_eq!(g.b.json("GetAppGuard", &())["enabled"], true);
    g.b.json("ListAppRules", &());
    g.b.json("IdentifyProgram", &(CURL,));
    let token = g.b.text("MonitorOpen", &(opts(&[]),));
    g.b.json("MonitorPoll", &(token.as_str(), 0u64));
    g.b.call("MonitorClose", &(token.as_str(),)).unwrap();
}

#[test]
fn live_view_sessions_open_poll_and_end() {
    let g = rig("ag-live");
    verdict(&g, CURL, "block");
    let token = g.b.text("MonitorOpen", &(opts(&[("include_listen", true.into())]),));
    assert!(g.fw.busy());
    assert!(g.guard.state.lock().unwrap().monitor);
    let app_id = g.active().apps.values().next().unwrap().app_id;
    g.guard.state.lock().unwrap().events.push(abi::FwEvent {
        tgid: 77,
        app_id,
        family: 4,
        proto: 6,
        hook: abi::FWH_CONNECT as u8,
        reason: abi::FWE_APP_BLOCK as u8,
        dport: 443,
        daddr: [93, 184, 216, 34, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        comm: *b"curl\0\0\0\0\0\0\0\0\0\0\0\0",
        ..Default::default()
    });
    let d = g.b.json("MonitorPoll", &(token.as_str(), 0u64));
    assert_eq!(d["full"], true);
    assert_eq!(d["seq"], 1);
    let ev = &d["events"][0];
    assert_eq!((&ev["app"], &ev["comm"], &ev["remote"], &ev["rport"]), (&json!(CURL), &json!("curl"), &json!("93.184.216.34"), &json!(443)));
    assert_eq!((&ev["hook"], &ev["reason"]), (&json!("connect"), &json!("app")));
    // The next poll with the right `since` is a delta.
    let d2 = g.b.json("MonitorPoll", &(token.as_str(), 1u64));
    assert_eq!(d2["full"], false);
    assert!(d2["events"].as_array().unwrap().is_empty());
    // A client that lost track gets everything again.
    assert_eq!(g.b.json("MonitorPoll", &(token.as_str(), 99u64))["full"], true);
    g.b.call("MonitorClose", &(token.as_str(),)).unwrap();
    assert!(!g.fw.busy());
    assert!(!g.guard.state.lock().unwrap().monitor);
    assert_eq!(g.b.error("MonitorPoll", &(token.as_str(), 0u64)), "Invalid");
    // A window that vanished ends its session.
    let t2 = g.b.text("MonitorOpen", &(opts(&[]),));
    g.fw.connect(MockBus::new(false));
    *g.fw.last_expire.lock().unwrap() = std::time::Instant::now() - std::time::Duration::from_secs(5);
    assert!(!g.fw.busy());
    assert_eq!(g.b.error("MonitorPoll", &(t2.as_str(), 0u64)), "Invalid");
}

#[test]
fn live_view_sessions_belong_to_their_bus_name() {
    let g = rig("ag-live-owner");
    let token = g.b.text("MonitorOpen", &(opts(&[]),));
    // Another caller who learned the token can neither read nor end the session.
    let other = g.b.call_as(":1.6", "MonitorPoll", &(token.as_str(), 0u64));
    assert!(other.is_err(), "a foreign poll was answered");
    let _ = g.b.call_as(":1.6", "MonitorClose", &(token.as_str(),));
    assert!(g.fw.busy(), "a foreign close ended the session");
    g.b.json("MonitorPoll", &(token.as_str(), 0u64));
    g.b.call("MonitorClose", &(token.as_str(),)).unwrap();
    assert!(!g.fw.busy());
}

#[test]
fn one_user_cannot_take_every_live_view() {
    let g = rig("ag-live-cap");
    let mine: Vec<String> =
        (0..appguard::monitor::MAX_PER_USER).map(|_| g.b.text("MonitorOpen", &(opts(&[]),))).collect();
    assert_eq!(g.b.error("MonitorOpen", &(opts(&[]),)), "Failed");
    // Someone else still gets one.
    let theirs = g.b.call_as(":1.6", "MonitorOpen", &(opts(&[]),));
    assert!(theirs.is_ok(), "{:?}", theirs.err());
    for t in &mine {
        g.b.call("MonitorClose", &(t.as_str(),)).unwrap();
    }
}

#[test]
fn a_live_view_that_could_not_start_leaves_nothing_behind() {
    let g = rig("ag-live-fail");
    *g.guard.fail_monitor.lock().unwrap() = Some("no programs".into());
    assert_eq!(g.b.error("MonitorOpen", &(opts(&[]),)), "Failed");
    assert!(!g.fw.busy(), "a session that never worked keeps the helper busy");
    assert_eq!(g.fw.monitor.session_count(), 0);
    *g.guard.fail_monitor.lock().unwrap() = None;
    let t = g.b.text("MonitorOpen", &(opts(&[]),));
    g.b.call("MonitorClose", &(t.as_str(),)).unwrap();
}

#[test]
fn live_view_never_opens_a_program_path() {
    use appguard::monitor::{replaced_on_disk, shown_path, Viewer};
    // A deleted program's path that now names a FIFO: looked at with lstat only, never opened
    // (an open would wait for a writer forever), and not taken for a replaced program.
    let dir = g_tmp("ag-live-fifo");
    let fifo = dir.join("game");
    let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    // SAFETY: a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let (tx, rx) = std::sync::mpsc::channel();
    let f = fifo.clone();
    std::thread::spawn(move || {
        let _ = tx.send(replaced_on_disk(&f));
    });
    assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)), Ok(false));
    assert!(!replaced_on_disk(std::path::Path::new("/dev/null")), "a device node is no program");
    let file = dir.join("updated");
    std::fs::write(&file, b"x").unwrap();
    assert!(replaced_on_disk(&file));
    let _ = std::fs::remove_dir_all(&dir);
    // Paths of other users' processes stay private to administrators.
    let user = Viewer { sender: ":1.5".into(), uid: 1000, admin: false };
    assert_eq!(shown_path(&user, 1000, "/home/u/game"), "/home/u/game");
    assert_eq!(shown_path(&user, 1001, "/home/v/secret-tool"), "");
    let admin = Viewer { admin: true, ..user.clone() };
    assert_eq!(shown_path(&admin, 1001, "/home/v/secret-tool"), "/home/v/secret-tool");
}

fn g_tmp(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("nfua-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn administrators_come_from_the_group_file() {
    let r = temp_root("ag-admins");
    r.write("/etc/passwd", "root:x:0:0::/root:/bin/sh\nann:x:1000:1000::/home/ann:/bin/sh\nbob:x:1001:1001::/home/bob:/bin/sh\nwil:x:1002:27::/home/wil:/bin/sh\n");
    r.write("/etc/group", "sudo:x:27:ann\nann:x:1000:\nbob:x:1001:\n");
    let cfg = r.config();
    assert!(appguard::monitor::is_admin(&cfg, 0));
    assert!(appguard::monitor::is_admin(&cfg, 1000), "listed in sudo");
    assert!(appguard::monitor::is_admin(&cfg, 1002), "sudo is the primary group");
    assert!(!appguard::monitor::is_admin(&cfg, 1001));
    assert!(!appguard::monitor::is_admin(&cfg, 4242), "no such user");
}

#[test]
fn identify_program_warns_about_interpreters_and_system_programs() {
    let g = rig("ag-ident");
    g.r.write("/usr/bin/python3", "py");
    let v = g.b.json("IdentifyProgram", &("/usr/bin/python3",));
    assert_eq!(v["exists"], true);
    assert!(v["interpreter"]["en"].as_str().unwrap().contains("every Python program"));
    let v = g.b.json("IdentifyProgram", &("/usr/lib/systemd/systemd-resolved",));
    assert_eq!(v["critical"]["what"], "resolver");
    let v = g.b.json("IdentifyProgram", &("/nope",));
    assert_eq!(v["exists"], false);
    assert_eq!(g.b.error("IdentifyProgram", &("nope",)), "Invalid");
    // No climbing out of a folder, and no `.` or empty parts: the path is refused before any
    // file is looked at.
    for bad in ["/usr/bin/../../etc/shadow", "/..", "/home/u/../v/secret-tool", "/usr/./bin/ssh", "//usr/bin/ssh", "/usr/bin/", "/"] {
        assert_eq!(g.b.error("IdentifyProgram", &(bad,)), "Invalid", "{bad:?}");
    }
    let v = g.b.json("IdentifyProgram", &("/usr/bin/..x",));
    assert_eq!(v["exists"], false, "a name that only starts with two dots is a plain name");
}

#[test]
fn replaced_and_missing_programs_show_in_the_list() {
    let g = rig("ag-health");
    verdict(&g, CURL, "block");
    // An update writes a new file (new inode).
    let p = g.r.path(CURL);
    std::fs::remove_file(&p).unwrap();
    g.r.write(CURL, "curl build 2");
    assert_eq!(g.b.json("ListAppRules", &())[0]["health"], "replaced");
    // The refresh job takes the new inode in.
    g.fw.refresh().unwrap();
    assert_eq!(g.b.json("ListAppRules", &())[0]["health"], "ok");
    assert_ne!(g.app_flags(CURL) & abi::FWA_BLOCK_ALL, 0);
    std::fs::remove_file(&p).unwrap();
    assert_eq!(g.b.json("ListAppRules", &())[0]["health"], "missing");
}

#[test]
fn app_guard_follows_the_firewall_switch() {
    let g = rig("ag-switch");
    verdict(&g, CURL, "block");
    g.b.call("SetEnabled", &(false, Vec::<Fields>::new())).unwrap();
    assert!(g.guard.active().is_none());
    g.b.call("SetEnabled", &(true, Vec::<Fields>::new())).unwrap();
    assert_ne!(g.app_flags(CURL), 0);
    g.b.call("SetAppGuardOptions", &(opts(&[("enabled", false.into())]),)).unwrap();
    assert!(g.guard.active().is_none());
    assert_eq!(g.b.json("GetAppGuard", &())["enabled"], false);
}

#[test]
fn unrelated_changes_do_not_touch_the_kernel() {
    let g = rig("ag-quiet");
    verdict(&g, CURL, "block");
    let n = g.guard.calls().len();
    g.b.call("SetLogging", &("medium",)).unwrap();
    assert_eq!(g.guard.calls().len(), n);
}

#[test]
fn test_roots_never_reach_the_real_kernel_or_system() {
    let watched = ["/etc/nfua-firewall", "/var/lib/nfua-firewall", "/sys/fs/bpf/nfua-fw", "/etc/sysctl.d"];
    let before: Vec<_> = watched.iter().map(|d| snapshot(std::path::Path::new(d))).collect();
    let g = rig("ag-real");
    verdict(&g, CURL, "block");
    g.b.call("SetAppGuardOptions", &(opts(&[("udp_bytes", true.into())]),)).unwrap();
    assert!(g.r.path("/etc/sysctl.d/60-nfua-firewall-acct.conf").exists());
    let after: Vec<_> = watched.iter().map(|d| snapshot(std::path::Path::new(d))).collect();
    assert_eq!(before, after);
    // The production constructor picks the stand-in for any root other than `/`.
    let fw = Firewall::new(g.r.config(), g.tools.clone());
    assert!(fw.guard.status().stats.is_empty());
    assert!(!fw.guard.status().loaded);
}

#[test]
fn lockdown_script_without_a_resolver_user() {
    let s = super::guard_glue::lockdown_nft_script(None);
    assert!(!s.contains("skuid"));
    assert!(s.contains("oif \"lo\" accept"));
    assert!(s.contains("udp sport 68 udp dport 67 accept"));
    assert!(s.contains("mld-listener-report"));
    let lift = super::guard_glue::lift_lockdown_nft_script();
    assert!(lift.contains("delete table inet nfua_appguard_lockdown") && !lift.contains("nfua_firewall"));
}

#[test]
fn the_shipped_policy_has_every_action() {
    let policy = include_str!("../../data/firewall/io.github.nfuaos.firewall.policy");
    for action in [READ, CHANGE, SWITCH, MONITOR] {
        assert!(policy.contains(&format!("<action id=\"{action}\">")), "{action}");
    }
    let monitor = policy.split(&format!("<action id=\"{MONITOR}\">")).nth(1).unwrap();
    let monitor = monitor.split("</action>").next().unwrap();
    assert!(monitor.contains("<allow_active>yes</allow_active>"));
    assert!(monitor.contains("<allow_any>no</allow_any>") && monitor.contains("<allow_inactive>no</allow_inactive>"));
}

#[test]
fn identify_program_blocks_inaccessible_0700_dirs_and_symlinks() {
    use std::os::unix::fs::PermissionsExt;
    let g = rig("ag-ident-oracle");
    g.r.write("/root-secret/bin/tool", "bin");
    std::fs::set_permissions(g.r.path("/root-secret"), std::fs::Permissions::from_mode(0o700)).unwrap();
    g.r.link("/tmp/leak", "/root-secret/bin/tool");
    let fw = Firewall::with_guard(g.r.config(), g.tools.clone(), g.guard.clone());
    let unpriv = crate::polkit::Caller { sender: ":1.99".into(), pid: 42, uid: 65534 };
    let root = crate::polkit::Caller { sender: ":1.1".into(), pid: 1, uid: 0 };
    for p in ["/root-secret/bin/tool", "/root-secret/bin/does-not-exist", "/tmp/leak"] {
        let err = fw.identify(&unpriv, p).unwrap_err();
        assert_eq!(err.kind, crate::error::Kind::NotAuthorized, "must block {p} for unpriv caller");
    }
    assert_eq!(fw.identify(&root, "/root-secret/bin/tool").unwrap()["exists"], true);
    // Restore permissions so TempRoot Drop can remove it cleanly.
    std::fs::set_permissions(g.r.path("/root-secret"), std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn post_auth_recheck_refuses_toctou_blocking_rule_mutation() {
    let g = rig("ag-toctou");
    let fw = Arc::new(Firewall::with_guard(g.r.config(), g.tools.clone(), g.guard.clone()));
    // Insert an outbound allow rule (does not require SWITCH to delete).
    let mut r = Rule::plain("TestOut".into(), "", "", "out", "allow");
    r.local_ports = "443".into();
    let id = fw.change(|s, cfg| fw.add(s, cfg, &r, false, false)).unwrap();
    // Simulate a DeleteRule prepared while the rule was "allow" (action = CHANGE, elevated = false),
    // then flipped to "deny" before the lock is acquired post-auth.
    fw.change(|s, cfg| {
        s.rules.get_mut(&id).unwrap().action = "deny".into();
        fw.sync_nft(s, cfg, false)
    })
    .unwrap();
    let err = fw.change(|s, cfg| fw.delete(s, cfg, std::slice::from_ref(&id), false)).unwrap_err();
    assert_eq!(err.kind, crate::error::Kind::Refused);
    assert!(fw.load().unwrap().rules.contains_key(&id), "blocking rule must survive TOCTOU delete");
}
