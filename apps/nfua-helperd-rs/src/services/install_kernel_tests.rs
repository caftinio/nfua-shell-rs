//! Install1 and the kernel planner: KernelPlan, PruneKernels, the guard, the automatic prune.

use super::*;
use crate::testing::{ok, refusals, temp_root, Bench, ClosedGate, MockAuthority, MockBus, MockRunner, TempRoot};
use std::sync::atomic::AtomicBool;

const T: &str = "0123456789abcdef";
const ME: &str = ":1.7";

/// nfua2 running, nfua1, 7.0.14-nfua2, generic 48 and 42 (same shape as the planner's host fixture).
fn kernel_rows() -> String {
    let mut rows = Vec::new();
    for abi in ["7.3.8-nfua2", "7.3.8-nfua1", "7.0.14-nfua2"] {
        rows.push(format!("linux-image-{abi}\t{abi}-1\tamd64\tlinux-nfua\tii \t200000"));
        rows.push(format!("linux-headers-{abi}\t{abi}-1\tamd64\tlinux-nfua\tii \t70000"));
    }
    for n in ["7.0.0-48", "7.0.0-42"] {
        rows.push(format!("linux-image-{n}-generic\t{n}.1\tamd64\tlinux-signed\tii \t17000"));
        rows.push(format!("linux-modules-{n}-generic\t{n}.1\tamd64\tlinux\tii \t160000"));
    }
    rows.join("\n") + "\n"
}

fn system(tag: &str) -> TempRoot {
    let r = temp_root(tag);
    r.write("/var/lib/apt/lists/x_Packages", "");
    r.write("/proc/sys/kernel/osrelease", "7.3.8-nfua2\n");
    r.write("/proc/1/mountinfo", "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n");
    for abi in ["7.3.8-nfua2", "7.3.8-nfua1", "7.0.14-nfua2", "7.0.0-48-generic", "7.0.0-42-generic"] {
        r.write(&format!("/boot/vmlinuz-{abi}"), "k");
        r.write(&format!("/boot/initrd.img-{abi}"), "i");
        r.write(&format!("/usr/lib/modules/{abi}/modules.dep"), "");
    }
    let rows: Vec<Value> = ["7.3.8-nfua2", "7.3.8-nfua1", "7.0.0-48-generic"].iter().map(|a| json!({"abi": a, "last_seen": 1.0})).collect();
    r.write(kernels::BOOTED, &json!({"kernels": rows}).to_string());
    r
}

/// The package manager: kernel inventory, a clean audit, purge simulations echo their list.
/// `real` decides the real runs; `sim` answers other simulations.
fn runner(
    sim: &'static str,
    real: impl Fn(&[&str]) -> std::result::Result<crate::runner::Output, String> + Send + Sync + 'static,
) -> Arc<MockRunner> {
    let gone = Arc::new(AtomicBool::new(false));
    MockRunner::new(move |t, a| match (t, a) {
        (Tool::DpkgQuery, _) if a.iter().any(|w| w.contains("source:Package")) => ok(&kernel_rows()),
        (Tool::DpkgQuery, _) if gone.load(Ordering::Relaxed) => ok("linux-image-7.3.8-nfua2\tamd64\t1\tinstalled\t1\n"),
        (Tool::DpkgQuery, _) => ok("up1\tamd64\t1.0\tinstalled\t10\n"),
        (Tool::Dpkg, ["--audit"]) => ok(""),
        (Tool::AptGet, ["-s", rest @ ..]) if rest.contains(&"purge") => {
            let at = rest.iter().position(|w| *w == "purge").unwrap();
            ok(&rest[at + 1..].iter().map(|n| format!("Purg {n} [1]")).collect::<Vec<_>>().join("\n"))
        }
        (Tool::AptGet, ["-s", ..]) => ok(sim),
        (Tool::AptGet, ["--print-uris", ..]) => ok(""),
        (Tool::AptGet, _) => {
            if a.contains(&"purge") {
                gone.store(true, Ordering::Relaxed);
            }
            real(a)
        }
        _ => ok(""),
    })
}

struct Rig {
    b: Bench,
    svc: Arc<Install>,
    run: Arc<MockRunner>,
}

fn rig_with(r: &TempRoot, run: Arc<MockRunner>, free: Option<u64>) -> Rig {
    let mut svc = Install::new(r.config(), run.clone());
    svc.boot_free_override = free;
    let svc = Arc::new(svc);
    svc.connect(MockBus::new(true));
    Rig { b: Bench::new(&r.config(), svc.clone()), svc, run }
}

impl Rig {
    fn go(&self, method: &str, mut v: Value) -> std::result::Result<Value, (String, String)> {
        v["token"] = json!(T);
        match self.b.call_as(ME, method, &(v.to_string(),)) {
            Ok(d) => match d.reply {
                Reply::Text(t) => Ok(serde_json::from_str(&t).unwrap()),
                other => panic!("{other:?}"),
            },
            Err(e) => Err((e.name().rsplit('.').next().unwrap().into(), e.message().into())),
        }
    }
    fn purges(&self) -> Vec<String> {
        self.run.lines().into_iter().filter(|l| l.contains("purge") && !l.starts_with("AptGet -s")).collect()
    }
}

#[test]
fn info_lists_the_new_methods_signals_and_features() {
    let r = system("ik-info");
    let g = rig_with(&r, runner("", |_| ok("")), None);
    let i: Value = serde_json::from_str(&g.b.text("GetInfo", &())).unwrap();
    assert_eq!(i["version"], "1.4");
    for f in ["kernel-prune", "parallel-download", "transfer-signal", "job-mirror"] {
        assert!(i["features"].as_array().unwrap().contains(&json!(f)), "{f}");
    }
    for m in ["KernelPlan", "PruneKernels", "GetJob"] {
        assert!(INFO.methods.iter().any(|x| x.name == m), "{m}");
    }
    assert!(INFO.signals.iter().any(|s| s.0 == "Transfer"));
    assert_eq!(serde_json::from_str::<Value>(&g.b.text("GetJob", &())).unwrap(), json!({}));
}

#[test]
fn kernel_plan_is_open_and_changes_nothing() {
    let r = system("ik-plan");
    let run = runner("", |_| ok(""));
    let svc = Arc::new(Install::new(r.config(), run.clone()));
    let b = Bench::with(&r.config(), svc, Err("no polkit".into()), Arc::new(ClosedGate));
    let p: Value = serde_json::from_str(&b.text("KernelPlan", &("{}".to_string(),))).unwrap();
    assert_eq!(p["running"], "7.3.8-nfua2");
    let list: Vec<&str> = p["packages"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(list, ["linux-headers-7.0.14-nfua2", "linux-image-7.0.0-42-generic", "linux-image-7.0.14-nfua2", "linux-modules-7.0.0-42-generic"]);
    // Only reads and simulations ran.
    assert!(run.lines().iter().all(|l| l.starts_with("DpkgQuery") || l.starts_with("Dpkg --audit") || l.starts_with("AptGet -s")), "{:?}", run.lines());
    // A preview with another policy (7.0.14-nfua2 started fine once, so it may be kept); out of range is refused.
    let rows: Vec<Value> = ["7.3.8-nfua2", "7.3.8-nfua1", "7.0.14-nfua2", "7.0.0-48-generic"].iter().map(|a| json!({"abi": a, "last_seen": 1.0})).collect();
    r.write(kernels::BOOTED, &json!({"kernels": rows}).to_string());
    let p3: Value = serde_json::from_str(&b.text("KernelPlan", &(json!({"keep_nfua": 3}).to_string(),))).unwrap();
    assert!(!p3["packages"].as_array().unwrap().contains(&json!("linux-image-7.0.14-nfua2")));
    assert_eq!(b.error("KernelPlan", &(json!({"keep_total": 1}).to_string(),)), "Invalid");
}

#[test]
fn prune_runs_exactly_the_plan_the_user_saw() {
    let r = system("ik-prune");
    let g = rig_with(&r, runner("", |_| ok("Removing")), None);
    let p: Value = serde_json::from_str(&g.b.text("KernelPlan", &("{}".to_string(),))).unwrap();
    // A wrong id or one extra package: nothing runs, the new plan comes back.
    let (kind, msg) = g.go("PruneKernels", json!({"plan_id": "0".repeat(64), "packages": p["packages"]})).unwrap_err();
    assert_eq!(kind, "PlanChanged");
    assert!(msg.contains("kernels changed"));
    let mut more = p["packages"].as_array().unwrap().clone();
    more.push(json!("linux-image-7.0.0-48-generic"));
    assert_eq!(g.go("PruneKernels", json!({"plan_id": p["plan_id"], "packages": more})).unwrap_err().0, "PlanChanged");
    assert!(g.purges().is_empty());
    // The plan as seen: one purge of exactly that list, labelled for the restore point.
    let v = g.go("PruneKernels", json!({"plan_id": p["plan_id"], "packages": p["packages"]})).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    let purges = g.purges();
    assert_eq!(purges.len(), 1);
    assert!(purges[0].ends_with("purge linux-headers-7.0.14-nfua2 linux-image-7.0.0-42-generic linux-image-7.0.14-nfua2 linux-modules-7.0.0-42-generic"), "{}", purges[0]);
    let env = g.run.env.lock().unwrap().join("\n");
    assert!(env.contains("NFUA_RESTORE_DESCRIPTION=Remove old kernels: 7.0.0-42-generic, 7.0.14-nfua2"), "{env}");
    assert!(!env.contains("NFUA_RESTORE_SKIP"));
    assert!(r.read(kernels::PRUNED_LOG).contains("linux-image-7.0.14-nfua2"));
    assert_eq!(v["kept"], json!(["7.0.0-48-generic", "7.3.8-nfua1", "7.3.8-nfua2"]));
}

#[test]
fn prune_is_refused_for_automation_and_unauthorised_callers() {
    let r = system("ik-gate");
    for (answer, gate, want) in refusals() {
        let run = runner("", |_| ok(""));
        let svc = Arc::new(Install::new(r.config(), run.clone()));
        let b = Bench::with(&r.config(), svc, answer, gate);
        let req = json!({"token": T, "plan_id": "a".repeat(64), "packages": ["linux-image-7.0.14-nfua2"]});
        assert_eq!(b.error("PruneKernels", &(req.to_string(),)), want);
        assert!(!run.lines().iter().any(|l| l.starts_with("AptGet")));
    }
    let _ = MockAuthority::answering(Ok(crate::polkit::Verdict::Authorized));
}

#[test]
fn prune_and_run_share_the_job_slot() {
    let r = system("ik-slot");
    let g = rig_with(&r, runner("", |_| ok("")), None);
    let busy = Job {
        token: "x".into(), uid: 1, method: "Run".into(), cancelled: false, phase: "download".into(), status: String::new(), percent: 40.0,
        started: 1.0, transfer: Some("{\"done\":1}".into()), touched: false, questions: None,
    };
    g.svc.jobs().running = Some(busy);
    let p = json!({"plan_id": "a".repeat(64), "packages": ["linux-image-7.0.14-nfua2"]});
    assert_eq!(g.go("PruneKernels", p).unwrap_err().0, "Busy");
    let job: Value = serde_json::from_str(&g.b.text("GetJob", &())).unwrap();
    assert_eq!((&job["op"], &job["phase"], &job["transfer"]["done"]), (&json!("Run"), &json!("download"), &json!(1)));
}

#[test]
fn a_plan_that_would_remove_a_protected_kernel_is_refused() {
    let r = system("ik-guard");
    let g = rig_with(&r, runner("Remv linux-image-7.0.0-48-generic [1]\nRemv linux-modules-7.0.0-48-generic [1]\n", |_| ok("")), None);
    let accept = json!({"remove": ["linux-image-7.0.0-48-generic", "linux-modules-7.0.0-48-generic"]});
    let (kind, msg) = g.go("Run", json!({"op": "autoremove", "accept": accept})).unwrap_err();
    assert_eq!(kind, "Invalid");
    assert!(msg.contains("protected kernel: 7.0.0-48-generic"), "{msg}");
    assert!(g.purges().is_empty() && !g.run.lines().iter().any(|l| l.starts_with("AptGet") && !l.starts_with("AptGet -s")));
    // Clean only takes names of the plan.
    let (kind, why) = g.go("Clean", json!({"kernels": ["linux-image-7.0.0-48-generic"]})).unwrap_err();
    assert_eq!(kind, "Invalid", "{why}");
}

#[test]
fn set_auto_checks_the_new_keys() {
    let r = system("ik-auto");
    r.write("/usr/lib/systemd/system/nfua-update.timer", "");
    let g = rig_with(&r, runner("", |_| ok("")), None);
    for bad in [json!({"download_workers": 9}), json!({"keep_total": 1}), json!({"keep_nfua": 0}), json!({"download_game_mode": "x"}), json!({"kernel_pins": ["a b"]})] {
        assert_eq!(g.go("SetAuto", json!({"settings": bad.clone()})).unwrap_err().0, "Invalid", "{bad}");
    }
    let v = g.go("SetAuto", json!({"settings": {"download_workers": 6, "prune_kernels": false, "keep_nfua": 3}})).unwrap();
    assert_eq!((&v["settings"]["download_workers"], &v["settings"]["prune_kernels"]), (&json!(6), &json!(false)));
    // Defaults for an old file without the keys.
    r.write(AUTO_CONF, r#"{"enabled": false}"#);
    let s = g.svc.auto_settings();
    assert_eq!((&s["parallel_downloads"], &s["keep_total"]), (&json!(true), &json!(2)));
    let v = g.go("SetAuto", json!({"settings": {"kernel_pins": ["7.0.0-42-generic"]}})).unwrap();
    assert_eq!(v["kernel_pins"], json!(["7.0.0-42-generic"]));
    assert!(r.read(kernels::PINS).contains("7.0.0-42-generic"));
}

const KERNEL_UPDATE: &str = "Inst linux-image-7.3.9-nfua1 (7.3.9-nfua1-1 nfua [amd64])\n";

#[test]
fn old_kernels_go_after_a_successful_kernel_update_only() {
    // Success: the update, then one purge of the planned list.
    let r = system("ik-post");
    let g = rig_with(&r, runner(KERNEL_UPDATE, |_| ok("")), None);
    let v = g.go("Run", json!({"op": "install", "packages": ["linux-image-7.3.9-nfua1"]})).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["prune"]["ok"], true, "{v}");
    assert_eq!(g.purges().len(), 1);
    // A failed update: no purge.
    let r = system("ik-post-fail");
    let g = rig_with(&r, runner(KERNEL_UPDATE, |_| Ok(crate::runner::Output { ok: false, code: Some(100), ..Default::default() })), None);
    let v = g.go("Run", json!({"op": "install", "packages": ["linux-image-7.3.9-nfua1"]})).unwrap();
    assert_eq!(v["ok"], false);
    assert!(g.purges().is_empty());
    // An update without a kernel: no purge.
    let r = system("ik-post-nok");
    let g = rig_with(&r, runner("Inst up1 [1.0] (2.0 x [amd64])\n", |_| ok("")), None);
    g.go("Run", json!({"op": "update", "packages": ["up1"]})).unwrap();
    assert!(g.purges().is_empty());
    // A purge that fails never turns the good update into a failure.
    let r = system("ik-post-purgefail");
    let g = rig_with(&r, runner(KERNEL_UPDATE, |a| if a.contains(&"purge") { Ok(crate::runner::Output { ok: false, code: Some(100), ..Default::default() }) } else { ok("") }), None);
    let v = g.go("Run", json!({"op": "install", "packages": ["linux-image-7.3.9-nfua1"]})).unwrap();
    assert_eq!((&v["ok"], &v["prune"]["ok"]), (&json!(true), &json!(false)), "{v}");
}

#[test]
fn a_full_boot_stops_a_kernel_update_before_any_download() {
    let r = system("ik-boot");
    r.write(AUTO_CONF, r#"{"prune_kernels": false}"#);
    let g = rig_with(&r, runner(KERNEL_UPDATE, |_| ok("")), Some(100 << 20));
    let (kind, msg) = g.go("Run", json!({"op": "install", "packages": ["linux-image-7.3.9-nfua1"]})).unwrap_err();
    assert_eq!(kind, "NoSpace");
    assert!(msg.contains("/boot needs 240 MB") && msg.contains("kernel_plan"), "{msg}");
    assert!(!g.run.lines().iter().any(|l| l.starts_with("AptGet") && !l.starts_with("AptGet -s")), "nothing downloaded or installed");
    // With pruning on: old kernels go first (same plan, same checks), then the update.
    let r = system("ik-boot-pre");
    let g = rig_with(&r, runner(KERNEL_UPDATE, |_| ok("")), Some(100 << 20));
    let err = g.go("Run", json!({"op": "install", "packages": ["linux-image-7.3.9-nfua1"]})).unwrap_err();
    // The stand-in free space never grows, so the pre-prune ran and the update is still refused.
    assert_eq!(err.0, "NoSpace");
    assert_eq!(g.purges().len(), 1, "the pre-prune ran first");
    let g = rig_with(&system("ik-boot-ok"), runner(KERNEL_UPDATE, |_| ok("")), Some(10 << 30));
    assert_eq!(g.go("Run", json!({"op": "install", "packages": ["linux-image-7.3.9-nfua1"]})).unwrap()["ok"], true);
    let _ = temp_root("ik-unused");
}

/// After the /boot pre-prune removed old kernels, a later error or cancel never says "nothing was
/// changed" without naming them.
#[test]
fn an_error_after_the_pre_prune_names_what_was_removed() {
    let pruned = json!({"ok": true, "removed": ["linux-image-7.0.14-nfua2", "linux-headers-7.0.14-nfua2"]});
    let e = with_pre_prune(HelperError::new(Kind::Busy, "another package manager is running"), Some(&pruned));
    assert_eq!(e.kind, Kind::Busy);
    assert!(e.message.contains("old kernels had been removed before") && e.message.contains("linux-image-7.0.14-nfua2"), "{}", e.message);
    // No pre-prune, or one that did not remove anything: the message stays as it was.
    assert_eq!(with_pre_prune(HelperError::failed("x"), None).message, "x");
    assert_eq!(with_pre_prune(HelperError::failed("x"), Some(&json!({"ok": false}))).message, "x");
}
