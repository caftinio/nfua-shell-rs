use super::*;
use crate::runner::{Io, Output, Runner};
use crate::testing::{ok, refusals, snapshot, temp_root, Bench, MockRunner, TempRoot};
use std::sync::Mutex;

type Fields = HashMap<&'static str, ZValue<'static>>;

/// Stateful fake `nft` + `ip` runner with optional failure trigger on script substring.
struct FakeNft {
    live_table: Mutex<Option<String>>,
    calls: Mutex<Vec<String>>,
    scripts: Mutex<Vec<String>>,
    fail_on: &'static str,
}

impl FakeNft {
    fn new(live_active: bool, fail_on: &'static str) -> Arc<Self> {
        let init = if live_active {
            Some(
                "table inet nfua_firewall {\n    chain input {\n        type filter hook input priority filter; policy drop;\n    }\n}\n"
                    .into(),
            )
        } else {
            None
        };
        Arc::new(Self {
            live_table: Mutex::new(init),
            calls: Mutex::new(Vec::new()),
            scripts: Mutex::new(Vec::new()),
            fail_on,
        })
    }

    fn lines(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn table(&self) -> String {
        self.live_table.lock().unwrap().clone().unwrap_or_default()
    }

    fn last_script(&self) -> String {
        self.scripts.lock().unwrap().last().cloned().unwrap_or_default()
    }
}

impl Runner for FakeNft {
    fn run_io(&self, tool: Tool, args: &[&str], io: Io<'_>) -> std::result::Result<Output, String> {
        self.calls.lock().unwrap().push(format!("{tool:?} {}", args.join(" ")));
        if tool == Tool::Ip {
            return ok(
                r#"[{"ifname": "lan0", "addr_info": [{"local": "10.1.2.3", "prefixlen": 24}]},
                    {"ifname": "wan0", "addr_info": [{"local": "203.0.113.5", "prefixlen": 24}]}]"#,
            );
        }
        if tool == Tool::Conntrack {
            return Err("conntrack unavailable in test runner".into());
        }
        assert_eq!(tool, Tool::Nft);
        match args {
            ["list", "table", "inet", "nfua_firewall"] => {
                if let Some(ref t) = *self.live_table.lock().unwrap() {
                    ok(t)
                } else {
                    Ok(Output {
                        ok: false,
                        code: Some(1),
                        stdout: String::new(),
                        stderr: "Error: No such file or directory\nlist table inet nfua_firewall\n".into(),
                    })
                }
            }
            ["-f", "-"] => {
                let script = io.stdin.unwrap_or("").to_string();
                self.scripts.lock().unwrap().push(script.clone());
                if !self.fail_on.is_empty() && script.contains(self.fail_on) {
                    return Ok(Output {
                        ok: false,
                        code: Some(1),
                        stdout: String::new(),
                        stderr: format!("Error: synthetic failure matching {}", self.fail_on),
                    });
                }
                if script.contains("delete table inet nfua_firewall") {
                    *self.live_table.lock().unwrap() = None;
                } else {
                    *self.live_table.lock().unwrap() = Some(script);
                }
                ok("")
            }
            _ => panic!("unexpected nft args: {args:?}"),
        }
    }
}

struct Rig {
    r: TempRoot,
    b: Bench,
    run: Arc<FakeNft>,
}

fn rig_on(r: TempRoot, live_active: bool, broken: &'static str) -> Rig {
    let run = FakeNft::new(live_active, broken);
    let b = Bench::new(&r.config(), Arc::new(Firewall::new(r.config(), run.clone())));
    Rig { r, b, run }
}

fn rig(tag: &str, broken: &'static str) -> Rig {
    let r = temp_root(tag);
    r.write(
        NFUA_FW_CONF,
        r#"{"enabled":true,"loglevel":"low","default_input":"drop","default_output":"accept","default_forward":"drop","ipv6":true}"#,
    );
    for (n, st) in [("lan0", "up"), ("wan0", "up"), ("lo", "unknown")] {
        r.write(&format!("/sys/class/net/{n}/operstate"), st);
    }
    // Mix profiles across both /etc/nfua-firewall/applications.d and /etc/ufw/applications.d
    r.write(
        &format!("{NFUA_FW_APPS}/nfua-fw-sharing"),
        "[File and Printer Sharing]\ntitle=File sharing\nports=445/tcp\n\n[Network Discovery]\nports=3702/udp\n",
    );
    r.write(
        &format!("{UFW_APPS}/nfua-fw-web"),
        "# x\n[Web]\ntitle=Web server\ndescription=d\nports=80/tcp\n[Other]\nports=1/tcp\n",
    );
    r.write(&format!("{UFW_APPS}/foreign"), "[Foreign]\nports=22/tcp\n");
    rig_on(r, true, broken)
}

impl Rig {
    fn state(&self) -> Value {
        self.b.json("GetState", &())
    }
    fn rules(&self) -> Vec<Value> {
        self.state()["rules"].as_array().unwrap().clone()
    }
    fn nft(&self) -> String {
        self.run.table()
    }
    fn private(&self) {
        self.b.call("SetNetworkCategory", &("lan0", "private")).unwrap();
    }
}

fn web() -> Fields {
    Fields::from([
        ("name", "Web server".into()),
        ("protocol", "tcp".into()),
        ("local_ports", "80,443".into()),
        ("remote_addresses", "10.1.2.3/8".into()),
        ("profiles", vec!["private", "public"].into()),
        ("group", "Servers".into()),
    ])
}

#[test]
fn add_list_switch_and_delete_a_rule() {
    let g = rig("fw-add", "");
    let id = g.b.text("AddRule", &(web(),));
    let nft = g.nft();
    assert!(nft.contains("add table inet nfua_firewall"));
    assert!(nft.contains("flush table inet nfua_firewall"));
    assert!(nft.contains("iif \"lo\" accept"));
    assert!(nft.contains("ct state invalid drop"));
    assert!(nft.contains("ct state established,related accept"));
    assert!(nft.contains("icmp type { destination-unreachable, time-exceeded, parameter-problem, echo-request } accept"));
    assert!(nft.contains("nd-router-advert"));
    assert!(nft.contains("udp sport 67 udp dport 68 accept"));
    assert!(nft.contains("udp sport 547 udp dport 546 accept"));
    assert!(nft.contains("ip saddr 10.0.0.0/8 tcp dport { 80, 443 } accept comment \"Web server\""), "{nft}");
    assert_eq!(g.r.read(NFUA_FW_RULES), nft, "rules.nft must be persisted atomically");

    let (st, rules) = (g.state(), g.rules());
    let r = &rules[0];
    assert_eq!((r["id"].as_str(), r["status"].as_str(), r["group"].as_str()), (Some(id.as_str()), Some("active"), Some("Servers")));
    assert_eq!((&r["local_ports"], &r["remote_addresses"][0]), (&json!("80,443"), &json!("10.0.0.0/8")));
    assert_eq!((&st["enabled"], &st["status"], &st["logging"]), (&json!(true), &json!("active"), &json!("low")));
    assert_eq!(st["defaults"], json!({"incoming": "drop", "outgoing": "accept", "routed": "drop"}));
    assert_eq!(st["categories"], json!({"lan0": "public", "wan0": "public"}));
    assert!(!st["builtin"].as_array().unwrap().is_empty());

    // GetRuleset returns live table when active.
    assert!(g.b.text("GetRuleset", &()).contains("tcp dport { 80, 443 } accept"));

    g.b.call("SetRulesEnabled", &(vec![id.as_str()], false)).unwrap();
    assert_eq!(g.rules()[0]["status"], "disabled");
    assert!(!g.nft().contains("Web server"));

    g.b.call("SetRulesEnabled", &(vec![id.as_str()], true)).unwrap();
    assert_eq!(g.rules()[0]["status"], "active");
    assert!(g.nft().contains("Web server"));

    let mut f = web();
    f.insert("local_ports", "8080".into());
    f.insert("name", "Renamed".into());
    assert_eq!(g.b.text("UpdateRule", &(id.as_str(), f)), id);
    assert_eq!((g.rules().len(), &g.rules()[0]["name"]), (1, &json!("Renamed")));
    assert!(g.nft().contains("tcp dport 8080 accept comment \"Renamed\""));

    g.b.call("DeleteRules", &(vec![id.as_str()],)).unwrap();
    assert!(g.rules().is_empty() && !g.nft().contains("Renamed"));
    assert_eq!(g.b.error("DeleteRule", &(id,)), "Invalid");
    assert!(g.r.read("/var/lib/nfua-firewall/changes.log").contains("Web server"));
}

#[test]
fn bad_rules_never_reach_nft_or_polkit() {
    let g = rig("fw-bad", "");
    let bad: &[(&'static str, ZValue<'static>)] = &[
        ("name", "x' ; id".into()), ("name", "x\" ; drop".into()), ("name", "a\\b".into()),
        ("name", "--force".into()), ("name", 5i32.into()), ("name", "a\nb".into()),
        ("protocol", "tcp from any".into()), ("local_ports", "22 to any".into()),
        ("remote_addresses", "any to any".into()), ("remote_addresses", 5u32.into()), ("interface", "any".into()),
        ("interface", "eth0\" ; accept".into()), ("action", "delete".into()), ("direction", "both".into()),
        ("profiles", vec!["domain"].into()), ("profiles", Vec::<&str>::new().into()),
        ("app", "Web".into()), ("program", "relative".into()), ("local_addresses", "fe80::1".into()),
        ("enabled", "yes".into()), ("surprise", "x".into()), ("description", "x".repeat(401).into()),
    ];
    for (k, v) in bad {
        let mut f = web();
        f.insert(k, v.try_clone().unwrap());
        assert_eq!(g.b.error("AddRule", &(f,)), "Invalid", "{k}={v:?}");
    }
    assert!(g.run.lines().is_empty() && g.b.auth.asked.lock().unwrap().is_empty());
    // An unknown profile is found out before nft is asked to change anything.
    assert_eq!(g.b.error("AddRule", &(Fields::from([("name", "x".into()), ("app", "None".into())]),)), "Invalid");
    assert!(g.run.lines().is_empty());
}

#[test]
fn nft_comment_and_interface_injection_sanitization() {
    // Defense-in-depth even if a tampered state.json bypasses D-Bus validation.
    assert_eq!(
        sanitize_nft_comment("Evil \" } ; flush ruleset # \n\r\t \\ ok"),
        "Evil flush ruleset ok"
    );
    assert!(!sanitize_nft_comment("a\"b\\c;d{e}f#g\nh").contains(['"', '\\', ';', '{', '}', '#', '\n']));
    assert!(sanitize_nft_comment(&"Я".repeat(100)).len() <= 120);

    // Tampered state.json with injection payload in rule name cannot break out of nft comment.
    let mut s = State::default();
    let r = Rule {
        name: "Bad\" } ; flush ruleset ; # \n".into(),
        direction: "in".into(),
        action: "allow".into(),
        protocol: "tcp".into(),
        local_ports: "443".into(),
        profiles: vec!["private".into(), "public".into()],
        enabled: true,
        ..Rule::default()
    };
    s.insert("r1", r, false);
    let script = render_nft_script(&s, &FwConfig::default(), &Networks::default(), &[]).unwrap();
    assert!(script.contains("tcp dport 443 accept comment \"Bad flush ruleset\""), "{script}");
    assert!(!script.contains("flush ruleset;"));

    assert_eq!(sanitize_nft_iface("wg0").unwrap(), "wg0");
    assert_eq!(sanitize_nft_iface("tun+").unwrap(), "tun*");
    assert_eq!(sanitize_nft_iface("wg*").unwrap(), "wg*");
    assert_eq!(sanitize_nft_iface("abcdefghijklmn+").unwrap(), "abcdefghijklmn*");
    for bad in [
        "", "+", "*", "eth0\" accept", "eth0;drop", "eth0\naccept", "../etc",
        "abcdefghijklmno+", "abcdefghijklmno*",
    ] {
        assert!(sanitize_nft_iface(bad).is_err(), "must reject iface {bad:?}");
    }
}

#[test]
fn rules_follow_the_type_of_their_networks() {
    let g = rig("fw-cat", "");
    let mut f = web();
    f.insert("profiles", vec!["private"].into());
    g.b.text("AddRule", &(f,));
    // No private network is here: nothing is opened.
    assert_eq!(g.rules()[0]["status"], "waiting");
    assert!(!g.nft().contains("Web server"));
    g.private();
    assert!(g.nft().contains("iifname \"lan0\" ip saddr 10.0.0.0/8 tcp dport { 80, 443 } accept"));
    assert!(!g.nft().contains("wan0"));
    assert_eq!(g.state()["categories"]["lan0"], "private");
    g.b.call("SetNetworkCategory", &("lan0", "public")).unwrap();
    assert!(!g.nft().contains("Web server"));
    for (i, c) in [("any", "private"), ("lan0", "home"), ("a b", "private"), ("", "private")] {
        assert_eq!(g.b.error("SetNetworkCategory", &(i, c)), "Invalid");
    }
}

#[test]
fn several_addresses_protocols_ranges_and_rate_limits_render_valid_nft() {
    let g = rig("fw-many", "");
    let mut f = web();
    f.insert("protocol", "any".into());
    f.insert("local_ports", "80,6000-6010".into());
    f.insert("remote_addresses", vec!["10.0.0.1", "fe80::1"].into());
    g.b.text("AddRule", &(f,));
    assert_eq!((g.rules().len(), &g.rules()[0]["ufw_count"]), (1, &json!(4)));
    let nft = g.nft();
    assert!(nft.contains("ip saddr 10.0.0.1 tcp dport { 80, 6000-6010 } accept"), "{nft}");
    assert!(nft.contains("ip saddr 10.0.0.1 udp dport { 80, 6000-6010 } accept"), "{nft}");
    assert!(nft.contains("ip6 saddr fe80::1 tcp dport { 80, 6000-6010 } accept"), "{nft}");
    assert!(nft.contains("ip6 saddr fe80::1 udp dport { 80, 6000-6010 } accept"), "{nft}");

    // Rate-limited SSH rule (`action: limit`)
    let ssh = Fields::from([
        ("name", "SSH limit".into()),
        ("direction", "in".into()),
        ("action", "limit".into()),
        ("protocol", "tcp".into()),
        ("local_ports", "22".into()),
    ]);
    g.b.text("AddRule", &(ssh,));
    let nft = g.nft();
    assert!(nft.contains("tcp dport 22 ct state new limit rate over 10/minute burst 6 packets drop comment \"SSH limit\""), "{nft}");
    assert!(nft.contains("tcp dport 22 accept comment \"SSH limit\""), "{nft}");

    // Outbound rule with source port and destination address
    let out_rule = Fields::from([
        ("name", "Out test".into()),
        ("direction", "out".into()),
        ("action", "allow".into()),
        ("protocol", "any".into()),
        ("local_ports", "5".into()),
        ("remote_addresses", vec!["10.0.0.1"].into()),
    ]);
    g.b.text("AddRule", &(out_rule,));
    let nft = g.nft();
    assert!(nft.contains("ip daddr 10.0.0.1 tcp sport 5 accept comment \"Out test\""), "{nft}");
    assert!(nft.contains("ip daddr 10.0.0.1 udp sport 5 accept comment \"Out test\""), "{nft}");
}

#[test]
fn turning_on_adds_rules_first_and_a_failure_brings_everything_back() {
    let g = rig("fw-on", "");
    g.b.call("SetEnabled", &(false, Vec::<Fields>::new())).unwrap();
    assert_eq!(g.state()["status"], "inactive");
    // GetRuleset while disabled returns rendered preview.
    assert!(g.b.text("GetRuleset", &()).contains("inactive"));

    g.b.call("SetEnabled", &(true, vec![web()])).unwrap();
    assert_eq!(g.state()["status"], "active");
    // Single atomic `nft -f -` loaded the table WITH Web server already in place!
    assert!(g.run.last_script().contains("tcp dport { 80, 443 } accept comment \"Web server\""));

    // Failure during SetEnabled rolls back /etc/nfua-firewall and state.json cleanly.
    let g = rig("fw-onfail", "dport 99");
    let first_id = g.b.text("AddRule", &(web(),));
    let before = snapshot(&g.r.path("/etc"));
    let before_state = g.r.read("/var/lib/nfua-firewall/state.json");
    let mut broken = web();
    broken.insert("name", "Broken 99".into());
    broken.insert("local_ports", "99".into());
    assert_eq!(g.b.error("SetEnabled", &(true, vec![broken.clone()])), "Failed");
    assert_eq!(before, snapshot(&g.r.path("/etc")));
    assert_eq!(before_state, g.r.read("/var/lib/nfua-firewall/state.json"));
    assert_eq!(g.rules().len(), 1);
    assert!(g.nft().contains("Web server") && !g.nft().contains("dport 99"));

    // An update that fails keeps the old rule.
    assert_eq!(g.b.error("UpdateRule", &(first_id.as_str(), broken)), "Failed");
    assert_eq!(before, snapshot(&g.r.path("/etc")));
    assert_eq!(g.rules().iter().filter(|r| r["status"] == "active").count(), 1);
    assert_eq!(g.b.error("SetEnabled", &(false, vec![web()])), "Invalid");
}

#[test]
fn defaults_profiles_and_logging() {
    // SetDefaults: reject uses `policy drop;` + terminal `reject` rule.
    let g = rig("fw-def-ok", "");
    g.b.call("SetDefaults", &("reject", "deny", "allow")).unwrap();
    let nft = g.nft();
    assert!(nft.contains("type filter hook input priority filter; policy drop;"));
    assert!(nft.contains("        reject\n    }"), "{nft}");
    assert!(nft.contains("type filter hook forward priority filter; policy accept;"));
    assert!(nft.contains("type filter hook output priority filter; policy drop;"));
    assert_eq!(
        g.state()["defaults"],
        json!({"incoming": "reject", "outgoing": "drop", "routed": "accept"})
    );

    // Logging levels off / low / medium / high / full
    for (lvl, expect_log) in [("off", false), ("low", true), ("medium", true), ("high", true), ("full", true)] {
        g.b.call("SetLogging", &(lvl,)).unwrap();
        assert_eq!(g.state()["logging"], lvl);
        assert_eq!(g.nft().contains("[NFUA-FW BLOCK] "), expect_log, "level={lvl}");
    }

    // SetDefaults failure rolls back cleanly.
    let g = rig("fw-def-fail", "policy drop;\n        oif");
    assert_eq!(g.b.error("SetDefaults", &("reject", "deny", "")), "Failed");
    assert_eq!(g.state()["defaults"]["outgoing"], "accept");
    assert_eq!(g.b.error("SetDefaults", &("open", "", "")), "Invalid");
    assert_eq!(g.b.error("SetDefaults", &("", "", "")), "Invalid");
    assert_eq!(g.b.error("SetLogging", &("loud",)), "Invalid");
    assert_eq!(g.b.auth.asked.lock().unwrap()[0], (SWITCH.to_string(), true));

    // UpdateAppProfile writes nfua-fw-* to /etc/nfua-firewall/applications.d and reloads nft.
    let g = rig("fw-prof", "dport 2");
    g.b.call("SetAllowedApp", &("app:Web", true, true)).unwrap();
    assert!(g.nft().contains("tcp dport 80 accept"));
    g.b.call("UpdateAppProfile", &("Web", "8080/tcp | 8081/udp")).unwrap();
    let nfua_web = format!("{NFUA_FW_APPS}/nfua-fw-web");
    assert_eq!(
        g.r.read(&nfua_web),
        "# x\n[Web]\ntitle=Web server\ndescription=d\nports=8080/tcp|8081/udp\n[Other]\nports=1/tcp\n"
    );
    assert!(g.nft().contains("tcp dport 8080 accept") && g.nft().contains("udp dport 8081 accept"), "{}", g.nft());

    // Failure during UpdateAppProfile rolls back profile file cleanly!
    g.b.call("SetAllowedApp", &("app:Other", true, true)).unwrap();
    let before = g.r.read(&nfua_web);
    assert_eq!(g.b.error("UpdateAppProfile", &("Other", "2/tcp")), "Failed");
    assert_eq!(g.r.read(&nfua_web), before);

    for (n, p) in [
        ("Foreign", "1/tcp"), ("None", "1/tcp"), ("Web", "/tcp"), ("Web", "any/tcp"),
        ("Web", "1"), ("Web", ""), ("Web", "1/tcp\nx"), ("--x", "1/tcp"),
    ] {
        assert_eq!(g.b.error("UpdateAppProfile", &(n, p)), "Invalid", "{n} {p:?}");
    }
    assert!(g.r.read(&format!("{UFW_APPS}/foreign")).contains("22/tcp"));
}

#[test]
fn allowed_apps_and_file_sharing_stay_local() {
    let g = rig("fw-app", "");
    let sharing = |g: &Rig| match g.b.call("GetFileSharing", &()).unwrap().reply {
        Reply::Bool(b) => b,
        other => panic!("{other:?}"),
    };
    assert_eq!(g.b.error("SetFileSharing", &(true,)), "Invalid", "no private network is connected");
    assert!(!sharing(&g) && !g.nft().contains("445"));
    g.private();
    g.b.call("SetFileSharing", &(true,)).unwrap();
    assert!(sharing(&g));
    assert!(g.nft().contains("iifname \"lan0\" ip saddr 10.1.2.0/24 tcp dport 445 accept"));
    assert!(!g.nft().contains("3702"));
    g.b.call("SetNetworkDiscovery", &(true,)).unwrap();
    assert!(g.nft().contains("iifname \"lan0\" ip saddr 10.1.2.0/24 udp dport 3702 accept"));
    g.b.call("SetNetworkDiscovery", &(false,)).unwrap();
    g.b.call("SetFileSharing", &(false,)).unwrap();
    assert!(!sharing(&g) && !g.nft().contains("445") && !g.nft().contains("3702"));

    g.b.call("SetAllowedApp", &("app:Web", true, true)).unwrap();
    let r = g.rules().into_iter().find(|r| r["app"] == "Web").unwrap();
    assert_eq!((&r["name"], &r["profiles"], &r["group"]), (&json!("Web server"), &json!(["private", "public"]), &json!("Allowed apps")));
    assert!(g.nft().contains("tcp dport 80 accept"));
    g.b.call("SetAllowedApp", &(format!("rule:{}", r["id"].as_str().unwrap()), false, false)).unwrap();
    assert!(!g.nft().contains("tcp dport 80 accept"));
    for key in ["app:None", "Web", "rule:none", "rule:block-all-public", ""] {
        assert_eq!(g.b.error("SetAllowedApp", &(key, true, false)), "Invalid", "{key}");
    }
}

#[test]
fn block_all_is_on_top_and_cannot_be_edited_as_a_rule() {
    let g = rig("fw-block", "");
    g.b.text("AddRule", &(web(),));
    g.b.call("SetBlockAll", &("public", true)).unwrap();
    let nft = g.nft();
    // No private interfaces yet -> hotplug-safe `iifname != "lo" drop`.
    let block_pos = nft.lines().position(|l| l.contains("iifname != \"lo\" drop")).expect("hotplug-safe block-all-public drop");
    let web_pos = nft.lines().position(|l| l.contains("Web server")).expect("web allow");
    assert!(block_pos < web_pos, "block-all must precede user allow rules:\n{nft}");
    assert_eq!(g.state()["block_all"], json!({"private": false, "public": true}));

    let id = "block-all-public";
    assert_eq!(g.b.error("DeleteRule", &(id,)), "Invalid");
    assert_eq!(g.b.error("SetRulesEnabled", &(vec![id], false)), "Invalid");
    assert_eq!(g.b.error("UpdateRule", &(id, web())), "Invalid");
    // The same rule under another name would take the switch's rule away with it.
    let twin = Fields::from([("name", "twin".into()), ("action", "deny".into()), ("interface", "wan0".into())]);
    assert_eq!(g.b.error("AddRule", &(twin,)), "Invalid");
    // Once lan0 is private, block-all-public exempts only lo + lan0 so wan0 AND any future hotplugged NIC drop immediately.
    g.private();
    assert!(g.nft().contains("iifname != { \"lo\", \"lan0\" } drop"), "{}", g.nft());
    g.b.call("SetBlockAll", &("public", false)).unwrap();
    assert!(!g.nft().contains("iifname != "));
    assert_eq!(g.b.error("SetBlockAll", &("domain", true)), "Invalid");
}

#[test]
fn kill_switch_blocks_everything_but_the_tunnel_and_goes_away_cleanly() {
    let r = temp_root("fw-kill");
    r.write(
        NFUA_FW_CONF,
        r#"{"enabled":false,"loglevel":"low","default_input":"drop","default_output":"accept","default_forward":"drop","ipv6":true}"#,
    );
    for (n, st) in [("lan0", "up"), ("wan0", "up"), ("lo", "unknown")] {
        r.write(&format!("/sys/class/net/{n}/operstate"), st);
    }
    let g = rig_on(r, false, "");
    g.b.text("AddRule", &(web(),));
    let o = Fields::from([
        ("vpn_name", "Home".into()),
        ("allow_lan", false.into()),
        ("interfaces", vec!["wg0", "tun+"].into()),
        ("endpoints", vec!["203.0.113.9:51820/udp", "[2001:db8::1]:443/tcp"].into()),
    ]);
    g.b.call("SetVpnKillSwitch", &(true, o)).unwrap();
    let nft = g.nft();
    let wg_pos = nft.lines().position(|l| l.contains("oifname \"wg0\" accept")).expect("wg0");
    let tun_pos = nft.lines().position(|l| l.contains("oifname \"tun*\" accept")).expect("tun*");
    let ep4_pos = nft.lines().position(|l| l.contains("ip daddr 203.0.113.9 udp dport 51820 accept")).expect("ep4");
    let ep6_pos = nft.lines().position(|l| l.contains("ip6 daddr 2001:db8::1 tcp dport 443 accept")).expect("ep6");
    let dhcp4_pos = nft.lines().position(|l| l.contains("ip daddr 255.255.255.255 udp sport 68 udp dport 67 accept")).expect("dhcp4");
    let dhcp6_pos = nft.lines().position(|l| l.contains("ip6 daddr ff02::1:2 udp sport 546 udp dport 547 accept")).expect("dhcp6");
    let deny_pos = nft.lines().position(|l| l.trim().starts_with("drop comment \"nfua-ks-deny VPN Kill Switch (Home): block outside VPN\"")).expect("deny");
    assert!(wg_pos < tun_pos && tun_pos < ep4_pos && ep4_pos < ep6_pos && ep6_pos < dhcp4_pos && dhcp4_pos < dhcp6_pos && dhcp6_pos < deny_pos, "{nft}");

    let k = g.b.json("GetVpnKillSwitch", &());
    assert_eq!((&k["active"], &k["was_enabled"], &k["endpoints"][1]), (&json!(true), &json!(false), &json!("[2001:db8::1]:443/tcp")));
    assert_eq!(k["conntrack_flushed"], json!(false));
    assert!(k["conntrack_warning"].as_str().is_some_and(|w| w.contains("conntrack")));
    assert!(g.run.lines().iter().any(|l| l == "Conntrack -F"), "conntrack must route through Runner");
    assert_eq!(g.state()["enabled"], true);

    // If someone externally flushes the kernel table, GetVpnKillSwitch reports degraded!
    *g.run.live_table.lock().unwrap() = None;
    let deg = g.b.json("GetVpnKillSwitch", &());
    assert_eq!((&deg["active"], &deg["configured"], &deg["degraded"]), (&json!(false), &json!(true), &json!(true)));

    // Set again with default options: what was before the first time stays known.
    g.b.call("SetVpnKillSwitch", &(true, Fields::new())).unwrap();
    assert_eq!(g.b.json("GetVpnKillSwitch", &())["was_enabled"], false);
    assert!(g.nft().contains("oifname \"wg*\" accept") && g.nft().contains("oifname \"tun*\" accept"));
    assert!(g.nft().contains("ip daddr 192.168.0.0/16 accept"));

    g.b.call("SetVpnKillSwitch", &(false, Fields::new())).unwrap();
    // Turning the kill switch off must remove its rules without silently disabling the firewall.
    assert!(!g.nft().contains("block outside VPN") && g.nft().contains("Web server"));
    assert_eq!(g.state()["enabled"], true);
    assert_eq!(g.b.json("GetVpnKillSwitch", &())["active"], false);

    for (key, v) in [
        ("endpoints", ZValue::from(vec!["any"])), ("endpoints", vec!["0.0.0.0/0"].into()), ("endpoints", vec!["vpn.example.org"].into()),
        ("endpoints", vec!["1.2.3.4:99999"].into()), ("interfaces", vec!["+"].into()), ("interfaces", vec!["*"].into()),
        ("interfaces", vec!["a b"].into()), ("vpn_name", "a'b".into()), ("vpn_name", "a\"b".into()),
        ("allow_lan", "no".into()), ("other", "x".into()),
    ] {
        assert_eq!(g.b.error("SetVpnKillSwitch", &(true, Fields::from([(key, v.try_clone().unwrap())]))), "Invalid", "{key}={v:?}");
    }
}

#[test]
fn a_kill_switch_that_fails_half_way_leaves_nothing() {
    let g = rig("fw-killfail", "udp dport 67");
    g.b.text("AddRule", &(web(),));
    let before = snapshot(&g.r.path("/"));
    assert_eq!(g.b.error("SetVpnKillSwitch", &(true, Fields::new())), "Failed");
    let same = |v: Vec<(PathBuf, Vec<u8>)>| v.into_iter().filter(|f| !f.0.ends_with("changes.log")).collect::<Vec<_>>();
    assert_eq!(same(before), same(snapshot(&g.r.path("/"))));
    assert!(g.nft().contains("Web server") && !g.nft().contains("block outside VPN"));
}

#[test]
fn policies_are_exported_and_imported_whole_or_not_at_all() {
    let g = rig("fw-import", "dport 99");
    g.private();
    g.b.text("AddRule", &(web(),));
    g.b.call("SetBlockAll", &("public", true)).unwrap();
    let policy = g.b.text("ExportPolicy", &());
    let v: Value = serde_json::from_str(&policy).unwrap();
    assert_eq!((v["rules"].as_array().unwrap().len(), &v["block_all"]["public"]), (1, &json!(true)));
    g.b.call("Reset", &()).unwrap();
    assert!(g.rules().is_empty());
    assert!(g.nft().is_empty(), "Reset must flush table inet nfua_firewall");

    let kept = g.b.text("ImportPolicy", &(policy.as_str(),));
    assert!(g.r.read(&kept).contains(POLICY));
    assert_eq!((g.rules().len(), &g.state()["enabled"], &g.state()["block_all"]["public"]), (2, &json!(true), &json!(true)));
    assert!(g.nft().contains("Web server") && g.nft().contains("iifname != { \"lo\", \"lan0\" } drop"));

    let before = (snapshot(&g.r.path("/etc")), g.r.read("/var/lib/nfua-firewall/state.json"));
    let mut broken = v.clone();
    broken["rules"][0]["local_ports"] = json!("99");
    broken["rules"].as_array_mut().unwrap().insert(0, json!({"name": "first"}));
    assert_eq!(g.b.error("ImportPolicy", &(broken.to_string(),)), "Failed");
    assert_eq!(before, (snapshot(&g.r.path("/etc")), g.r.read("/var/lib/nfua-firewall/state.json")));

    let runs = g.run.lines().len();
    for (k, x) in [("format", json!("x")), ("rules", json!({})), ("logging", json!("loud")), ("rules", json!([{"name": "a", "x": 1}])), ("rules", json!(["a"]))] {
        let mut bad = v.clone();
        bad[k] = x;
        assert_eq!(g.b.error("ImportPolicy", &(bad.to_string(),)), "Invalid", "{k}");
    }
    assert_eq!((g.b.error("ImportPolicy", &("no json",)), g.run.lines().len()), ("Invalid".into(), runs));
}

#[test]
fn reset_makes_a_backup_first() {
    let g = rig("fw-reset", "");
    g.private();
    g.b.text("AddRule", &(web(),));
    let rules_nft = g.r.read(NFUA_FW_RULES);
    let name = g.b.text("Reset", &());
    assert!(g.r.read(&name).contains("Web server"));
    let stamp = store::list_backups(&g.r.path("/var/lib/nfua-firewall"), "firewall").pop().unwrap();
    assert_eq!(g.r.read(&format!("/var/lib/nfua-firewall/backups/firewall/{stamp}/rules.nft")), rules_nft);
    assert_eq!(g.state()["categories"]["lan0"], "private", "networks keep their type");
    assert_eq!(g.state()["enabled"], false);
    assert_eq!(g.state()["status"], "inactive");
    // Without a backup there is no reset.
    let g = rig("fw-noreset", "");
    g.r.write("/var/lib/nfua-firewall/backups", "a file in the way");
    assert_eq!(g.b.error("RestoreDefaults", &()), "Failed");
    assert!(!g.run.lines().iter().any(|l| l.contains("-f -")));
}

#[test]
fn records_of_the_old_helper_and_legacy_ufw_conf_are_read_and_damaged_ones_never_replaced() {
    let r = temp_root("fw-old");
    // Legacy UFW config files (no /etc/nfua-firewall/config.json yet!)
    r.write(UFW_CONF, "ENABLED=yes\nLOGLEVEL=medium\n");
    r.write(UFW_DEFAULTS, "IPV6=yes\nDEFAULT_INPUT_POLICY=\"DROP\"\nDEFAULT_OUTPUT_POLICY=\"ACCEPT\"\n");
    for (n, st) in [("lan0", "up"), ("lo", "unknown")] {
        r.write(&format!("/sys/class/net/{n}/operstate"), st);
    }
    let old = r#"{"version": 1, "networks": {"lan0": "private"}, "order": ["rabc"], "rules": {"rabc": {
        "name": "Old", "description": "", "group": "", "direction": "in", "action": "allow", "app": "", "protocol": "tcp",
        "local_ports": "22", "remote_ports": "", "local_addresses": [], "remote_addresses": [], "profiles": ["private"],
        "program": "", "interface": "", "enabled": true, "applied": [{"action": "allow", "direction": "in", "iface": "lan0",
        "proto": "tcp", "comment": "Old", "app": "", "src": "any", "sport": "", "dst": "any", "dport": "22"}]}},
        "kill_switch": {"active": true, "was_enabled": true, "vpn_name": "V", "allow_lan": true, "interfaces": ["wg0"], "endpoints": []}}"#;
    r.write("/var/lib/nfua-firewall/state.json", old);
    let g = rig_on(r, true, "");
    let st = g.state();
    assert_eq!((&st["enabled"], &st["logging"]), (&json!(true), &json!("medium")));
    let l = g.rules();
    assert_eq!((l.len(), &l[0]["id"], &l[0]["status"]), (1, &json!("rabc"), &json!("active")));
    assert_eq!(g.b.json("GetVpnKillSwitch", &())["vpn_name"], "V");
    g.b.call("DeleteRule", &("rabc",)).unwrap();
    assert!(g.rules().is_empty());
    // Damaged state.json is never replaced.
    g.r.write("/var/lib/nfua-firewall/state.json", "{broken");
    assert_eq!(g.b.error("AddRule", &(web(),)), "Failed");
    assert_eq!(g.r.read("/var/lib/nfua-firewall/state.json"), "{broken");
}

#[test]
fn refused_callers_change_nothing() {
    for (answer, gate, kind) in refusals() {
        let g = rig("fw-deny", "");
        let policy = g.b.text("ExportPolicy", &());
        let before = snapshot(&g.r.path("/etc"));
        let run = FakeNft::new(true, "");
        let b = Bench::with(&g.r.config(), Arc::new(Firewall::new(g.r.config(), run.clone())), answer, gate);
        assert_eq!(b.error("SetEnabled", &(true, vec![web()])), kind);
        assert_eq!(b.error("AddRule", &(web(),)), kind);
        assert_eq!(b.error("RestoreDefaults", &()), kind);
        assert_eq!(b.error("SetRulesEnabled", &(vec!["x"], true)), kind);
        assert_eq!(b.error("SetAllowedApp", &("app:Web", true, true)), kind);
        assert_eq!(b.error("SetNetworkCategory", &("lan0", "private")), kind);
        assert_eq!(b.error("UpdateAppProfile", &("Web", "1/tcp")), kind);
        assert_eq!(b.error("SetFileSharing", &(true,)), kind);
        assert_eq!(b.error("SetBlockAll", &("public", true)), kind);
        assert_eq!(b.error("SetVpnKillSwitch", &(true, Fields::new())), kind);
        assert_eq!(b.error("ImportPolicy", &(policy.as_str(),)), kind);
        assert!(run.lines().is_empty(), "{kind}");
        assert_eq!(before, snapshot(&g.r.path("/etc")));
        assert!(g.r.read("/var/lib/nfua-firewall/changes.log").contains("\"event\":\"denied\""));
    }
}

#[test]
fn local_addresses_are_told_from_others() {
    for yes in ["10.0.0.0/8", "192.168.0.0/16", "172.16.0.1", "fe80::/10", "fd00::1"] {
        assert!(is_private(yes), "{yes}");
    }
    for no in ["8.8.8.8", "100.64.0.1", "100.64.0.0/10", "10.0.0.0/1", "172.16.0.0/8", "0.0.0.0/0", "2001:db8::1", "fe80::/5", "x", ""] {
        assert!(!is_private(no), "{no}");
    }
    assert!(lan_only("Network Discovery") && !lan_only("Web"));
}

#[test]
fn interface_scoped_rules_respect_profile_transitions_and_lan_rejects_cgnat() {
    let g = rig("fw-iface", "");
    let mut f = web();
    f.insert("interface", "lan0".into());
    f.insert("profiles", vec!["private"].into());
    g.b.text("AddRule", &(f,));
    // Initially lan0 is public, so private-scoped interface rule must NOT be applied.
    assert!(!g.nft().contains("Web server"));
    g.private();
    assert!(g.nft().contains("iifname \"lan0\""), "{}", g.nft());
    g.b.call("SetNetworkCategory", &("lan0", "public")).unwrap();
    assert!(!g.nft().contains("Web server"));

    // lan() filters out CGNAT (100.64.0.0/10) and public IPs (203.0.113.0/24).
    let net = Networks {
        here: vec![("wan0".into(), "up".into()), ("cg0".into(), "up".into()), ("lan0".into(), "up".into())],
        types: BTreeMap::from([("lan0".into(), "private".into()), ("cg0".into(), "private".into()), ("wan0".into(), "private".into())]),
    };
    let r = temp_root("fw-cgnat");
    let run = MockRunner::new(|_, _| {
        ok(r#"[{"ifname": "lan0", "addr_info": [{"local": "192.168.10.5", "prefixlen": 24}]},
              {"ifname": "cg0", "addr_info": [{"local": "100.64.1.2", "prefixlen": 10}]},
              {"ifname": "wan0", "addr_info": [{"local": "203.0.113.5", "prefixlen": 24}]}]"#)
    });
    let fw = Firewall::new(r.config(), run);
    assert_eq!(fw.lan(&net, &["private".into()]).unwrap(), ["192.168.10.0/24"]);
}

#[test]
fn boot_apply_loads_enabled_ruleset_and_flushes_when_disabled_in_fake_root() {
    let r = temp_root("fw-boot");
    for (n, st) in [("lan0", "up"), ("lo", "unknown")] {
        r.write(&format!("/sys/class/net/{n}/operstate"), st);
    }
    r.write(
        NFUA_FW_CONF,
        r#"{"enabled":true,"loglevel":"low","default_input":"drop","default_output":"accept","default_forward":"drop","ipv6":true}"#,
    );
    r.write(
        "/var/lib/nfua-firewall/state.json",
        r#"{"version":1,"networks":{"lan0":"private"},"order":["r1"],"rules":{"r1":{
            "name":"Boot SSH","direction":"in","action":"allow","protocol":"tcp",
            "local_ports":"22","profiles":["private"],"enabled":true}}}"#,
    );

    let run = FakeNft::new(false, "");
    let logs = Mutex::new(Vec::new());
    let rc = boot_apply(r.config(), run.clone(), &|m| logs.lock().unwrap().push(m.to_string()));
    assert_eq!(rc, 0);
    assert!(run.table().contains("iifname \"lan0\" tcp dport 22 accept comment \"Boot SSH\""), "{}", run.table());
    assert!(r.read(NFUA_FW_RULES).contains("Boot SSH"));

    // Now disable in config.json -> boot_apply must flush table inet nfua_firewall.
    r.write(
        NFUA_FW_CONF,
        r#"{"enabled":false,"loglevel":"low","default_input":"drop","default_output":"accept","default_forward":"drop","ipv6":true}"#,
    );
    let rc2 = boot_apply(r.config(), run.clone(), &|m| logs.lock().unwrap().push(m.to_string()));
    assert_eq!(rc2, 0);
    assert!(run.table().is_empty(), "disabled boot_apply must flush live table");
    assert!(run.last_script().contains("delete table inet nfua_firewall"));

    // Corrupted state.json while disabled still flushes cleanly (firewall is off).
    r.write("/var/lib/nfua-firewall/state.json", "{corrupted");
    let rc3 = boot_apply(r.config(), run.clone(), &|m| logs.lock().unwrap().push(m.to_string()));
    assert_eq!(rc3, 0);
    assert!(run.table().is_empty());

    // Fail-closed: enabled=true + corrupted state.json -> falls back to persisted rules.nft!
    r.write(
        NFUA_FW_CONF,
        r#"{"enabled":true,"loglevel":"low","default_input":"drop","default_output":"accept","default_forward":"drop","ipv6":true}"#,
    );
    let rc4 = boot_apply(r.config(), run.clone(), &|m| logs.lock().unwrap().push(m.to_string()));
    assert_eq!(rc4, 1, "degraded boot_apply returns 1 while loading fail-closed fallback");
    assert!(run.table().contains("Boot SSH"), "must apply persisted rules.nft:\n{}", run.table());

    // Fail-closed: unreadable config.json while rules.nft exists -> falls back to persisted rules.nft!
    r.write(NFUA_FW_CONF, "{damaged-config");
    let rc5 = boot_apply(r.config(), run.clone(), &|m| logs.lock().unwrap().push(m.to_string()));
    assert_eq!(rc5, 1);
    assert!(run.table().contains("Boot SSH"), "corrupted config.json with rules.nft must NOT fail open");

    // Fail-closed emergency table: if persisted rules.nft ALSO fails to load, load minimal drop table
    // (with chain output drop if rules.nft had the kill-switch marker!).
    r.write(NFUA_FW_RULES, "# broken syntax\n# nfua-ks-deny\nBROKEN_RULE\n");
    let run_fail = FakeNft::new(false, "BROKEN_RULE");
    let rc6 = boot_apply(r.config(), run_fail.clone(), &|m| logs.lock().unwrap().push(m.to_string()));
    assert_eq!(rc6, 1);
    let em = run_fail.table();
    assert!(em.contains("hook input priority filter; policy drop;"), "{em}");
    assert!(em.contains("hook forward priority filter; policy drop;"), "{em}");
    assert!(em.contains("hook output priority filter; policy drop;"), "{em}");
    assert!(em.contains("nfua-ks-deny emergency fail-closed"), "{em}");
}

#[test]
fn ipv6_disabled_keeps_blocking_rules_dual_stack_and_preserves_slash_zero_family() {
    let r = temp_root("fw-v6off");
    r.write(
        NFUA_FW_CONF,
        r#"{"enabled":true,"loglevel":"low","default_input":"drop","default_output":"accept","default_forward":"drop","ipv6":false}"#,
    );
    for (n, st) in [("lan0", "up"), ("wan0", "up"), ("lo", "unknown")] {
        r.write(&format!("/sys/class/net/{n}/operstate"), st);
    }
    let g = rig_on(r, true, "");
    // User inbound deny, allow, and explicit /0 rules.
    let deny_in = Fields::from([
        ("name", "Deny Telnet".into()),
        ("direction", "in".into()),
        ("action", "deny".into()),
        ("protocol", "tcp".into()),
        ("local_ports", "23".into()),
    ]);
    let allow_in = Fields::from([
        ("name", "Allow HTTP".into()),
        ("direction", "in".into()),
        ("action", "allow".into()),
        ("protocol", "tcp".into()),
        ("local_ports", "80".into()),
        ("profiles", vec!["private", "public"].into()),
    ]);
    let deny_v6_zero = Fields::from([
        ("name", "Deny All V6".into()),
        ("direction", "in".into()),
        ("action", "deny".into()),
        ("remote_addresses", vec!["::/0"].into()),
    ]);
    let allow_v4_zero = Fields::from([
        ("name", "Allow V4 SSH".into()),
        ("direction", "in".into()),
        ("action", "allow".into()),
        ("protocol", "tcp".into()),
        ("local_ports", "22".into()),
        ("remote_addresses", vec!["0.0.0.0/0"].into()),
    ]);
    g.b.text("AddRule", &(deny_in,));
    g.b.text("AddRule", &(allow_in,));
    g.b.text("AddRule", &(deny_v6_zero,));
    g.b.text("AddRule", &(allow_v4_zero,));
    g.b.call("SetBlockAll", &("public", true)).unwrap();
    g.b.call("SetVpnKillSwitch", &(true, Fields::from([("allow_lan", false.into()), ("interfaces", vec!["wg0"].into())]))).unwrap();

    let nft = g.nft();
    // Allow rules are restricted to ipv4 when cfg.ipv6 == false.
    assert!(nft.contains("meta nfproto ipv4 tcp dport 80 accept comment \"Allow HTTP\""), "{nft}");
    assert!(nft.contains("meta nfproto ipv4 tcp dport 22 accept comment \"Allow V4 SSH\""), "{nft}");
    // Explicit ::/0 deny preserves meta nfproto ipv6!
    assert!(nft.contains("meta nfproto ipv6 drop comment \"Deny All V6\""), "{nft}");
    // Dual-stack deny/reject, block-all-public, and killswitch-deny NEVER emit `meta nfproto ipv4`!
    assert!(nft.contains("        tcp dport 23 drop comment \"Deny Telnet\""), "{nft}");
    assert!(nft.contains("        iifname != \"lo\" drop comment \"Block all incoming connections"), "{nft}");
    assert!(nft.contains("        drop comment \"nfua-ks-deny "), "{nft}");
    assert!(!nft.contains("meta nfproto ipv4 drop comment \"nfua-ks-deny"), "{nft}");
    assert!(!nft.contains("meta nfproto ipv4 tcp dport 23 drop"), "{nft}");
}

#[test]
fn lan_only_enforced_regardless_of_group_and_utf8_vpn_name_preserves_ks_marker() {
    let g = rig("fw-lan-utf8", "");
    g.private();
    // Attacker tries to bypass lan_only by setting group="Custom" and empty or public remote_addresses.
    for bad_remote in [Vec::<&str>::new(), vec!["8.8.8.8"], vec!["0.0.0.0/0"], vec!["192.168.1.0/24", "1.1.1.1"]] {
        let mut f = Fields::from([
            ("name", "Bypass SMB".into()),
            ("group", "Custom".into()),
            ("direction", "in".into()),
            ("action", "allow".into()),
            ("app", "File and Printer Sharing".into()),
            ("profiles", vec!["private"].into()),
        ]);
        if !bad_remote.is_empty() {
            f.insert("remote_addresses", bad_remote.into());
        }
        assert_eq!(g.b.error("AddRule", &(f,)), "Invalid", "lan_only must reject empty/non-private remote_addresses regardless of group");
    }

    // Valid private remote_addresses with custom group is accepted, and still reconciled when roaming!
    let ok_custom = Fields::from([
        ("name", "Custom SMB".into()),
        ("group", "Custom".into()),
        ("direction", "in".into()),
        ("action", "allow".into()),
        ("app", "File and Printer Sharing".into()),
        ("remote_addresses", vec!["192.168.50.0/24"].into()),
        ("profiles", vec!["private"].into()),
    ]);
    g.b.text("AddRule", &(ok_custom,));
    assert!(g.nft().contains("ip saddr 192.168.50.0/24 tcp dport 445 accept"));
    g.b.call("SetAllPublic", &()).unwrap();
    assert!(!g.nft().contains("tcp dport 445 accept"), "reconcile_rules must revoke custom-group lan_only on SetAllPublic");

    // 40-char Ukrainian UTF-8 vpn_name (80+ UTF-8 bytes) must NEVER truncate `nfua-ks-deny` marker!
    let long_ua = "УкраїнськийЗахищенийТунельКиївЛьвівОдеса";
    assert_eq!(long_ua.chars().count(), 40);
    let opts = Fields::from([
        ("vpn_name", long_ua.into()),
        ("allow_lan", false.into()),
        ("interfaces", vec!["abcdefghijklmn*"].into()), // exact 14-char base + wildcard
    ]);
    g.b.call("SetVpnKillSwitch", &(true, opts)).unwrap();
    let ks = g.b.json("GetVpnKillSwitch", &());
    assert_eq!(ks["active"], true, "GetVpnKillSwitch must stay active with 40-char Ukrainian name: {ks}");
    assert_eq!(ks["degraded"], false);
    assert!(g.nft().contains("oifname \"abcdefghijklmn*\" accept"));

    // 15-char base + wildcard (16 chars total > IFNAMSIZ) must be rejected!
    let too_long_if = Fields::from([("interfaces", vec!["abcdefghijklmno*"].into())]);
    assert_eq!(g.b.error("SetVpnKillSwitch", &(true, too_long_if)), "Invalid");

    // Apply lock refuses symlink (O_NOFOLLOW).
    let lock_path = g.r.path("/var/lib/nfua-firewall/apply.lock");
    let _ = std::fs::remove_file(&lock_path);
    g.r.link("/var/lib/nfua-firewall/apply.lock", "/etc/passwd");
    assert_eq!(g.b.error("SetLogging", &("medium",)), "Failed");
}

#[test]
fn update_app_profile_persists_state_json_and_explicit_outbound_deny_precedes_ks_allow() {
    let g = rig("fw-prof-save", "");
    g.private();
    g.b.call("SetAllowedApp", &("app:Web", true, false)).unwrap();
    // Modify state.json applied field to verify set_profile re-persists state.json!
    let state_path = "/var/lib/nfua-firewall/state.json";
    let mut val: Value = serde_json::from_str(&g.r.read(state_path)).unwrap();
    for r in val["rules"].as_object_mut().unwrap().values_mut() {
        r["applied"] = json!([]);
    }
    g.r.write(state_path, &val.to_string());
    g.b.call("UpdateAppProfile", &("Web", "8443/tcp")).unwrap();
    let saved_after: Value = serde_json::from_str(&g.r.read(state_path)).unwrap();
    let applied_len = saved_after["rules"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()["applied"]
        .as_array()
        .unwrap()
        .len();
    assert!(applied_len > 0, "UpdateAppProfile must save updated state.json");

    // Explicit user outbound deny precedes Kill Switch tunnel allow; explicit user outbound allow sits AFTER killswitch-deny!
    let out_deny = Fields::from([
        ("name", "Block Telemetry".into()),
        ("direction", "out".into()),
        ("action", "deny".into()),
        ("remote_addresses", vec!["203.0.113.55"].into()),
    ]);
    let out_allow = Fields::from([
        ("name", "Old Out Allow".into()),
        ("direction", "out".into()),
        ("action", "allow".into()),
        ("remote_addresses", vec!["1.1.1.1"].into()),
    ]);
    g.b.text("AddRule", &(out_deny,));
    g.b.text("AddRule", &(out_allow,));
    g.b.call("SetVpnKillSwitch", &(true, Fields::from([("interfaces", vec!["wg0"].into())]))).unwrap();
    let nft = g.nft();
    let out_start = nft.lines().position(|l| l.trim().starts_with("chain output")).unwrap();
    let pos = |pat: &str| {
        nft.lines()
            .enumerate()
            .skip(out_start)
            .find(|(_, l)| l.contains(pat))
            .map(|(i, _)| i)
            .unwrap_or_else(|| panic!("missing {pat} in:\n{nft}"))
    };
    let deny_pos = pos("ip daddr 203.0.113.55 drop comment \"Block Telemetry\"");
    let wg_pos = pos("oifname \"wg0\" accept");
    let ndp_pos = pos("ip6 hoplimit 255 icmpv6 type { nd-router-solicit, nd-neighbor-solicit, nd-neighbor-advert } accept");
    let ks_deny_pos = pos("drop comment \"nfua-ks-deny");
    let estab_pos = pos("ct state established,related accept");
    let allow_pos = pos("ip daddr 1.1.1.1 accept comment \"Old Out Allow\"");
    assert!(deny_pos < wg_pos, "user outbound deny must precede kill switch allows");
    assert!(wg_pos < ndp_pos && ndp_pos < ks_deny_pos, "NDP must sit between tunnel/DHCP and killswitch-deny");
    assert!(ks_deny_pos < estab_pos && estab_pos < allow_pos, "killswitch-deny must precede established,related and user outbound allows");
}

#[test]
fn real_kernel_nft_accepts_every_generated_scenario_in_unprivileged_netns() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    if !std::path::Path::new("/usr/sbin/nft").is_file() {
        return;
    }
    // Probe unprivileged user+net namespace support (read-only on host!).
    let probe = Command::new("unshare")
        .args(["-r", "-n", "/usr/sbin/nft", "list", "ruleset"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !probe.is_ok_and(|s| s.success()) {
        return;
    }

    let apply_and_list = |label: &str, script: &str| -> String {
        let mut child = Command::new("unshare")
            .args([
                "-r",
                "-n",
                "/bin/sh",
                "-c",
                "/usr/sbin/nft -f - && /usr/sbin/nft list table inet nfua_firewall 2>/dev/null || true",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn unshare nft");
        {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(script.as_bytes()).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "scenario {label:?} failed in real kernel nft:\nstderr:\n{}\nscript:\n{script}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let apply_strict = |label: &str, script: &str| {
        let mut child = Command::new("unshare")
            .args(["-r", "-n", "/usr/sbin/nft", "-f", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn unshare nft");
        {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(script.as_bytes()).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "scenario {label:?} failed in real kernel nft:\nstderr:\n{}\nscript:\n{script}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    // 1. Default enabled
    let g = rig("fw-real-1", "");
    g.b.call("SetEnabled", &(true, Vec::<Fields>::new())).unwrap();
    apply_strict("default-enabled", &g.nft());

    // 2. Disabled / flush
    apply_strict("disabled-flush", NFT_FLUSH_SCRIPT);

    // 3. block-all-public (0 private ifaces -> iifname != "lo", then 1 private iface -> iifname != { "lo", "lan0" })
    g.b.call("SetBlockAll", &("public", true)).unwrap();
    let listed_pub0 = apply_and_list("block-all-public-no-priv", &g.nft());
    assert!(listed_pub0.contains("iifname != \"lo\" drop"), "{listed_pub0}");
    g.private();
    let listed_pub1 = apply_and_list("block-all-public-with-priv", &g.nft());
    assert!(listed_pub1.contains("iifname != { \"lo\", \"lan0\" } drop"), "{listed_pub1}");
    g.b.call("SetBlockAll", &("private", true)).unwrap();
    apply_strict("block-all-both", &g.nft());
    g.b.call("SetBlockAll", &("private", false)).unwrap();
    g.b.call("SetBlockAll", &("public", false)).unwrap();

    // 4. App profiles, port ranges, rate limit, /0 IPv4+IPv6 family, reject default, full logging
    g.b.call("SetFileSharing", &(true,)).unwrap();
    g.b.call("SetAllowedApp", &("app:Web", true, false)).unwrap();
    g.b.call("UpdateAppProfile", &("Web", "8080/tcp|8081:8085/udp")).unwrap();
    let mut range_rule = web();
    range_rule.insert("protocol", "any".into());
    range_rule.insert("local_ports", "80,6000-6010".into());
    range_rule.insert("remote_addresses", vec!["10.0.0.1", "fe80::1"].into());
    g.b.text("AddRule", &(range_rule,));
    let limit_rule = Fields::from([
        ("name", "SSH limit".into()),
        ("direction", "in".into()),
        ("action", "limit".into()),
        ("protocol", "tcp".into()),
        ("local_ports", "22".into()),
        ("profiles", vec!["private"].into()),
    ]);
    g.b.text("AddRule", &(limit_rule,));
    let v4_zero = Fields::from([
        ("name", "V4 Zero Allow".into()),
        ("direction", "in".into()),
        ("action", "allow".into()),
        ("protocol", "tcp".into()),
        ("local_ports", "443".into()),
        ("remote_addresses", vec!["0.0.0.0/0"].into()),
        ("profiles", vec!["private"].into()),
    ]);
    let v6_zero = Fields::from([
        ("name", "V6 Zero Deny".into()),
        ("direction", "in".into()),
        ("action", "deny".into()),
        ("remote_addresses", vec!["::/0"].into()),
    ]);
    g.b.text("AddRule", &(v4_zero,));
    g.b.text("AddRule", &(v6_zero,));
    g.b.call("SetDefaults", &("reject", "allow", "deny")).unwrap();
    g.b.call("SetLogging", &("full",)).unwrap();
    apply_strict("apps-ranges-limit-slash0-full-log", &g.nft());

    // 5. VPN Kill Switch with allow_lan=true, 14-char wildcard, UTF-8 Ukrainian 40-char name, endpoints, outbound deny
    let out_deny = Fields::from([
        ("name", "Out Block".into()),
        ("direction", "out".into()),
        ("action", "deny".into()),
        ("remote_addresses", vec!["198.51.100.7"].into()),
    ]);
    g.b.text("AddRule", &(out_deny,));
    let long_ua = "УкраїнськийЗахищенийТунельКиївЛьвівОдеса";
    let ks_lan = Fields::from([
        ("vpn_name", long_ua.into()),
        ("allow_lan", true.into()),
        ("interfaces", vec!["tun+", "wg+", "abcdefghijklmn*"].into()),
        ("endpoints", vec!["203.0.113.9:51820/udp", "[2001:db8::1]:443/tcp"].into()),
    ]);
    g.b.call("SetVpnKillSwitch", &(true, ks_lan)).unwrap();
    let listed_ks_lan = apply_and_list("kill-switch-allow-lan-utf8-14char", &g.nft());
    assert!(listed_ks_lan.contains(KS_DENY_MARKER), "real kernel nft must preserve {KS_DENY_MARKER}:\n{listed_ks_lan}");
    let fw_chk = Firewall::new(g.r.config(), g.run.clone());
    let state_chk = fw_chk.load().unwrap();
    assert!(
        Firewall::killswitch_deny_present(&state_chk, Some(&listed_ks_lan)),
        "killswitch_deny_present must recognize real kernel `nft list table` output:\n{listed_ks_lan}"
    );

    // 6. VPN Kill Switch with allow_lan=false
    let ks_nolan = Fields::from([
        ("vpn_name", "NoLan".into()),
        ("allow_lan", false.into()),
        ("interfaces", vec!["wg0"].into()),
        ("endpoints", vec!["203.0.113.9:51820/udp"].into()),
    ]);
    g.b.call("SetVpnKillSwitch", &(true, ks_nolan)).unwrap();
    let listed_ks_nolan = apply_and_list("kill-switch-no-lan", &g.nft());
    assert!(listed_ks_nolan.contains("oifname != \"wg0\" drop"), "{listed_ks_nolan}");

    // 7. ipv6=false with Kill Switch + block-all-public + dual-stack deny
    g.r.write(
        NFUA_FW_CONF,
        r#"{"enabled":true,"loglevel":"low","default_input":"drop","default_output":"accept","default_forward":"drop","ipv6":false}"#,
    );
    g.b.call("SetBlockAll", &("public", true)).unwrap();
    let listed_v6off = apply_and_list("ipv6-false-ks-block-all", &g.nft());
    assert!(listed_v6off.contains(KS_DENY_MARKER), "{listed_v6off}");
    assert!(listed_v6off.contains("meta nfproto ipv6 drop"), "{listed_v6off}");

    // 8. Emergency fail-closed scripts (both kill_switch=false and kill_switch=true)
    apply_strict("emergency-no-ks", emergency_nft_script(false));
    let listed_em_ks = apply_and_list("emergency-with-ks", emergency_nft_script(true));
    assert!(listed_em_ks.contains("nfua-ks-deny emergency fail-closed"), "{listed_em_ks}");
}
