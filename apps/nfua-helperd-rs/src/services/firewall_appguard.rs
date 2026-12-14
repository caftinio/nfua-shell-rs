//! App Guard inside the firewall service: which rules go to the kernel, the staged switch around
//! the nftables load, rollback, generation history, undo, confirm-or-revert, boot, and the
//! window's methods (one-click verdicts, live connections, options).

use super::*;
use crate::services::appguard::abi::FwIdent;
use crate::services::appguard::history::{History, Pending, Record};
use crate::services::appguard::ident::{self as gident, Cache, Health};
use crate::services::appguard::monitor::{self, Opts, Viewer};
use crate::services::appguard::{AppRuleIn, Matcher, Resolved};
use std::collections::BTreeSet;
use std::sync::PoisonError;

/// The managed group of one-click rules.
pub(super) const APP_GROUP: &str = "App Network Access";
/// How long a risky change waits for `ConfirmGeneration`.
const REVERT_SECS: u64 = 30;
const HELPER: &str = "/usr/libexec/nfua/nfua-helperd";

/// A compiled ruleset about to replace the running one.
pub(super) struct Plan {
    pub compiled: Compiled,
    pub generation: u64,
    /// Executables that were not blocked before and are now: their connections are closed.
    pub newly_blocked: BTreeSet<FwIdent>,
    /// Users that were not blocked before and are now.
    pub newly_blocked_uids: BTreeSet<u32>,
    /// Executables whose host/port rules are new or changed: their connections that the new
    /// rules refuse are closed.
    pub rules_changed: BTreeSet<FwIdent>,
    /// Close the connections of newly blocked apps (`close_existing`, the default).
    pub close_existing: bool,
    /// App Guard settings before the change (the first history record keeps them).
    pub base_settings: appguard::Settings,
}

/// The rule as the compiler sees it.
fn rule_in(id: &str, r: &Rule) -> AppRuleIn {
    AppRuleIn {
        id: id.to_string(),
        name: r.name.clone(),
        program: r.program.clone(),
        matcher: appguard::Matcher::parse(&r.program_match).unwrap_or_default(),
        action: r.action.clone(),
        protocol: r.protocol.clone(),
        remote_addresses: r.remote_addresses.clone(),
        remote_ports: r.remote_ports.clone(),
        loopback: r.loopback,
        alert: r.alert,
    }
}

pub(super) fn app_rules(s: &State) -> Vec<AppRuleIn> {
    s.order
        .iter()
        .filter_map(|id| s.rules.get(id).map(|r| (id, r)))
        .filter(|(_, r)| r.enabled && r.is_app_guard())
        .map(|(id, r)| rule_in(id, r))
        .collect()
}

fn blocked_uids(c: &Compiled) -> BTreeSet<u32> {
    c.uids
        .iter()
        .filter(|(_, a)| a.flags & appguard::abi::FWA_BLOCK_ALL != 0 && a.flags & appguard::abi::FWA_NET_RULES == 0)
        .map(|(u, _)| *u)
        .collect()
}

fn blocked_idents(c: &Compiled) -> BTreeSet<FwIdent> {
    c.apps
        .iter()
        .filter(|(_, a)| a.flags & appguard::abi::FWA_BLOCK_ALL != 0 && a.flags & appguard::abi::FWA_NET_RULES == 0)
        .map(|(k, _)| *k)
        .collect()
}

/// Executables whose host/port rules are new or different in `new`.
pub(super) fn rules_changed(old: Option<&Compiled>, new: &Compiled) -> BTreeSet<FwIdent> {
    let rules_of = |c: &Compiled, k: &FwIdent| c.apps.get(k).and_then(|a| c.rules.get(&a.app_id).map(|r| (a.flags, r.clone())));
    new.apps
        .iter()
        .filter(|(_, a)| a.flags & appguard::abi::FWA_NET_RULES != 0)
        .filter(|(k, _)| old.is_none_or(|o| rules_of(o, k) != rules_of(new, k)))
        .map(|(k, _)| *k)
        .collect()
}

/// A connection of an app with new host/port rules that those rules refuse (the same decision
/// the connect hook makes, from what sock_diag shows of the socket).
pub(super) fn refused_now(c: &Compiled, changed: &BTreeSet<FwIdent>, o: &appguard::monitor::Owned) -> bool {
    use appguard::eval::{self, Call, Outcome};
    let Some(k) = o.ident.filter(|k| changed.contains(k)) else { return false };
    let tcp = o.row.protocol == 6;
    let call = Call {
        uid: o.row.uid,
        family: if o.row.family == nfua_common_rs::net::sockdiag::AF_INET6 { 6 } else { 4 },
        sock_type: if tcp { 1 } else { 2 },
        protocol: u32::from(o.row.protocol),
        ..Call::exe(k)
    };
    matches!(eval::connect(c, &call, o.row.remote_ip(), o.row.dport, false), Outcome::Deny(_))
}

/// Rules compare equal across generations when only the runtime bits differ.
fn same_rules(a: &Compiled, b: &Compiled) -> bool {
    let strip = |c: &Compiled| {
        let mut c = c.clone();
        c.flags &= !(appguard::abi::FWC_MONITOR | appguard::abi::FWC_ATTRIB | appguard::abi::FWC_ALERTS);
        c.enforced.clear();
        c.waiting.clear();
        c
    };
    strip(a) == strip(b)
}

impl Firewall {
    pub(super) fn history(&self) -> History {
        History::new(self.state_dir().join("appguard"))
    }

    fn idents_file(&self) -> PathBuf {
        self.state_dir().join("appguard").join("idents.json")
    }

    fn load_idents(&self) -> Cache {
        std::fs::read_to_string(self.idents_file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    fn save_idents(&self, c: &Cache) -> Result<()> {
        let dir = self.state_dir().join("appguard");
        let text = serde_json::to_string_pretty(c).map_err(|e| HelperError::failed(e.to_string()))? + "\n";
        store::ensure_dir(&dir, 0o700)
            .and_then(|()| store::write_atomic(&self.idents_file(), text.as_bytes(), 0o600))
            .map_err(|e| HelperError::failed(format!("the App Guard identity cache could not be written: {e}")))
    }

    /// A system user (`_apt`) or uid (`1001`) → uid.
    fn uid_of(&self, name: &str) -> Option<u32> {
        if let Ok(n) = name.parse::<u32>() {
            return Some(n);
        }
        let passwd = std::fs::read_to_string(self.cfg.path("/etc/passwd")).ok()?;
        passwd.lines().find_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.first() == Some(&name)).then(|| f.get(2)?.parse().ok()).flatten()
        })
    }

    /// The cgroup ids of a running system unit (the cgroup id is the folder's inode number).
    fn unit_cgroups(&self, unit: &str) -> Vec<u64> {
        use std::os::unix::fs::MetadataExt;
        let base = self.cfg.path("/sys/fs/cgroup/system.slice");
        let mut out = Vec::new();
        let mut check = |p: PathBuf| {
            if let Ok(m) = std::fs::metadata(&p) {
                if m.is_dir() {
                    out.push(m.ino());
                }
            }
        };
        check(base.join(unit));
        // Template instances live one slice deeper: system-name.slice/name@x.service.
        if let Some((stem, _)) = unit.split_once('@') {
            check(base.join(format!("system-{}.slice", stem.replace('-', "\\x2d"))).join(unit));
        }
        out
    }

    /// Resolve every program of the rules; refreshes the identity cache as a side effect.
    fn resolver(&self, rules: &[AppRuleIn]) -> Result<BTreeMap<(String, Matcher), Resolved>> {
        let mut cache = self.load_idents();
        let mut changed = false;
        let running = std::cell::OnceCell::new();
        let proc_dir = self.cfg.path("/proc");
        let mut out = BTreeMap::new();
        for r in rules {
            let key = (r.program.clone(), r.matcher);
            if out.contains_key(&key) {
                continue;
            }
            let res = match r.matcher {
                Matcher::Exe | Matcher::ExeChildren => {
                    let path = self.cfg.path(&r.program);
                    let now = self.guard.ident_of(&path);
                    let pin = r.program.clone();
                    let entry_pinned = cache.programs.get(&pin).is_some_and(|e| e.pinned);
                    let is_running =
                        |k: &FwIdent| running.get_or_init(|| gident::running_idents_of(&*self.guard, &proc_dir)).contains(k);
                    let blocks = rules.iter().any(|x| x.program == r.program && x.matcher == r.matcher && x.denies());
                    if now.is_ok() || cache.programs.contains_key(&pin) {
                        changed |= cache.refresh(
                            &pin,
                            now,
                            blocks,
                            || entry_pinned.then(|| gident::file_sha256(&path).ok()).flatten(),
                            &is_running,
                        );
                    }
                    let keys = cache.keys(&pin);
                    let init = self.init_idents();
                    if keys.is_empty() || keys.iter().any(|k| init.contains(k)) {
                        // The system's own init never gets a rule, under any name.
                        Resolved::Missing
                    } else {
                        Resolved::Exe(keys)
                    }
                }
                Matcher::Service => {
                    let ids = self.unit_cgroups(&r.program);
                    if ids.is_empty() {
                        Resolved::Missing
                    } else {
                        Resolved::Cgroups(ids)
                    }
                }
                Matcher::Uid => self.uid_of(&r.program).map(Resolved::Uid).unwrap_or(Resolved::Missing),
            };
            out.insert(key, res);
        }
        if changed {
            self.save_idents(&cache)?;
        }
        Ok(out)
    }

    fn compile_state(&self, s: &State, cfg: &FwConfig) -> Result<Compiled> {
        let mut settings = cfg.appguard.clone();
        // App Guard follows the firewall switch.
        settings.enabled &= cfg.enabled;
        let rules = app_rules(s);
        let resolved = if settings.enabled { self.resolver(&rules)? } else { BTreeMap::new() };
        let rt = appguard::compile::Runtime { monitor: self.monitor.busy(), alerts: false };
        appguard::compile::compile(&rules, &settings, rt, &|r| {
            resolved.get(&(r.program.clone(), r.matcher)).cloned().unwrap_or(Resolved::Missing)
        })
        .map_err(HelperError::invalid)
    }

    /// What the kernel runs now. Learned from the record whenever the kernel runs another
    /// generation than the one remembered: the revert timer, refreshes and boot jobs switch it
    /// from other processes (the kernel keeps running the last committed ruleset meanwhile).
    ///
    /// The rules are learned from what is saved, never from `s`/`cfg` themselves: during a change
    /// those hold the edit that is not in the kernel yet.
    pub(super) fn active_guard(&self, s: &State, cfg: &FwConfig) -> Option<(Compiled, u64)> {
        let st = self.guard.status();
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        let stale = match active.as_ref() {
            Some((c, g)) if st.loaded => c.is_empty() || *g != st.generation,
            Some((c, _)) => !c.is_empty(),
            None => true,
        };
        if stale {
            *active = None;
            if st.loaded {
                let saved = self.load().ok().zip(self.load_config().ok());
                let (ss, sc) = match &saved {
                    Some((ss, sc)) => (ss, sc),
                    None => (s, cfg),
                };
                if let Ok(c) = self.compile_state(ss, sc) {
                    *active = Some((c, st.generation));
                }
            } else {
                *active = Some((Compiled::default(), self.history().latest()));
            }
        }
        active.clone()
    }

    fn next_generation(&self) -> u64 {
        let st = self.guard.status();
        let cur = self.active.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map_or(0, |a| a.1);
        st.generation.max(self.history().latest()).max(cur) + 1
    }

    /// The new ruleset, or `None` when the kernel already runs exactly these rules.
    pub(super) fn plan_guard(&self, s: &State, cfg: &FwConfig) -> Result<Option<Plan>> {
        let compiled = self.compile_state(s, cfg)?;
        let prev = self.active_guard(s, cfg);
        let restoring = self.restoring.lock().unwrap_or_else(PoisonError::into_inner).is_some();
        if let Some((p, _)) = &prev {
            if same_rules(p, &compiled) && !restoring {
                // Same rules: keep which ids are enforced up to date for the window.
                if let Some(a) = self.active.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
                    a.0.enforced = compiled.enforced.clone();
                    a.0.waiting = compiled.waiting.clone();
                }
                return Ok(None);
            }
        }
        let before = prev.as_ref().map(|(c, _)| blocked_idents(c)).unwrap_or_default();
        let newly_blocked = blocked_idents(&compiled).difference(&before).copied().collect();
        let before_uids = prev.as_ref().map(|(c, _)| blocked_uids(c)).unwrap_or_default();
        let newly_blocked_uids = blocked_uids(&compiled).difference(&before_uids).copied().collect();
        let rules_changed = rules_changed(prev.as_ref().map(|(c, _)| c), &compiled);
        let close_existing = !*self.skip_close.lock().unwrap_or_else(PoisonError::into_inner);
        // Read before this change saves anything: the settings the rules ran with until now.
        let base_settings = self.load_config().map(|c| c.appguard).unwrap_or_else(|_| cfg.appguard.clone());
        Ok(Some(Plan {
            compiled,
            generation: self.next_generation(),
            newly_blocked,
            newly_blocked_uids,
            rules_changed,
            close_existing,
            base_settings,
        }))
    }

    /// Switch the kernel, record the generation, close connections of newly blocked apps.
    pub(super) fn commit_guard(&self, s: &State, cfg: &FwConfig, p: Plan) -> Result<()> {
        self.guard
            .commit(&p.compiled, p.generation)
            .map_err(|e| HelperError::failed(format!("App Guard could not switch to the new app rules: {e}")))?;
        let restored_from = self.restoring.lock().unwrap_or_else(PoisonError::into_inner).take();
        *self.active.lock().unwrap_or_else(PoisonError::into_inner) = Some((p.compiled.clone(), p.generation));
        let ids: Vec<String> = s.order.iter().filter(|id| s.rules.get(*id).is_some_and(Rule::is_app_guard)).cloned().collect();
        let rec = Record {
            generation: p.generation,
            time: store::unix_now(),
            what: restored_from.map_or_else(|| "change".to_string(), |g| format!("restore {g}")),
            settings: cfg.appguard.clone(),
            rules: ids.iter().filter_map(|id| Some((id.clone(), serde_json::to_value(s.rules.get(id)?).ok()?))).collect(),
            order: ids,
            hooks: p.compiled.hooks.iter().map(|h| h.name().to_string()).collect(),
            apps: p.compiled.names.len(),
        };
        // The history is for undo; a full disk must not turn a working switch into a failure.
        let h = self.history();
        if h.generations().is_empty() && restored_from.is_none() {
            // The first switch ever: keep what came before it (the record on disk is still the old
            // one until the change is saved), so undo can go all the way back.
            let old = self.load().unwrap_or_default();
            let old_ids: Vec<String> =
                old.order.iter().filter(|id| old.rules.get(*id).is_some_and(Rule::is_app_guard)).cloned().collect();
            let base = Record {
                generation: p.generation.saturating_sub(1),
                time: store::unix_now(),
                what: "before App Guard".into(),
                settings: p.base_settings.clone(),
                rules: old_ids
                    .iter()
                    .filter_map(|id| Some((id.clone(), serde_json::to_value(old.rules.get(id)?).ok()?)))
                    .collect(),
                order: old_ids,
                hooks: Vec::new(),
                apps: 0,
            };
            let _ = h.save(&base);
        }
        let _ = h.save(&rec);
        // A loaded ruleset ends a boot lockdown.
        self.lift_lockdown();
        // "Keep existing connections" only refuses new ones.
        let blocked_now = !p.newly_blocked.is_empty() || !p.newly_blocked_uids.is_empty() || !p.rules_changed.is_empty();
        if p.close_existing && blocked_now {
            let mut closed = 0;
            let mut failed = Vec::new();
            let refused = |o: &appguard::monitor::Owned| refused_now(&p.compiled, &p.rules_changed, o);
            let mut targets = vec![
                appguard::destroy::Target::Idents(&p.newly_blocked),
                appguard::destroy::Target::Uids(&p.newly_blocked_uids),
            ];
            if !p.rules_changed.is_empty() {
                targets.push(appguard::destroy::Target::Denied(&refused));
            }
            for target in targets {
                match appguard::destroy::close(&self.monitor, &*self.guard, target) {
                    Ok(n) => closed += n,
                    Err(e) => failed.push(e),
                }
            }
            *self.last_close.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(json!({"generation": p.generation, "closed": closed, "failed": failed}));
        }
        Ok(())
    }

    /// Put the previous ruleset back after a failed change. Judged by what the kernel runs
    /// now, never by what this process remembers: a commit that failed half way may have
    /// switched anyway.
    pub(super) fn roll_back_guard(&self, prev: Option<&(Compiled, u64)>) -> std::result::Result<(), String> {
        let Some((old, old_gen)) = prev else { return Ok(()) };
        let runs = |st: &appguard::KernelStatus, c: &Compiled, g: u64| {
            if c.is_empty() {
                !st.loaded
            } else {
                st.loaded && st.generation == g
            }
        };
        if runs(&self.guard.status(), old, *old_gen) {
            *self.active.lock().unwrap_or_else(PoisonError::into_inner) = Some((old.clone(), *old_gen));
            return Ok(());
        }
        let generation = self.next_generation();
        let put_back = self.guard.stage(old, generation).and_then(|()| self.guard.commit(old, generation));
        if let Err(e) = put_back {
            self.guard.abandon(old);
            // Unknown now: learned again from the kernel on the next look.
            *self.active.lock().unwrap_or_else(PoisonError::into_inner) = None;
            return Err(e);
        }
        if !runs(&self.guard.status(), old, generation) {
            *self.active.lock().unwrap_or_else(PoisonError::into_inner) = None;
            return Err(format!("the kernel does not run the earlier app rules (generation {generation})"));
        }
        *self.active.lock().unwrap_or_else(PoisonError::into_inner) = Some((old.clone(), generation));
        Ok(())
    }

    pub(super) fn guard_summary(&self, cfg: &FwConfig, active: Option<&(Compiled, u64)>) -> Value {
        let st = self.guard.status();
        json!({
            "enabled": cfg.appguard.enabled && cfg.enabled,
            "loaded": st.loaded,
            "generation": active.map_or(st.generation, |a| a.1),
            "error": st.error,
            "waiting": active.map_or(0, |a| a.0.waiting.len()),
        })
    }

    /// `GetAppGuard`.
    pub(super) fn get_app_guard(&self) -> Result<Value> {
        let s = self.load()?;
        let cfg = self.load_config()?;
        let active = self.active_guard(&s, &cfg);
        let st = self.guard.status();
        let release = std::fs::read_to_string(self.cfg.path("/proc/sys/kernel/osrelease")).unwrap_or_default();
        let boot = std::fs::read_to_string(self.state_dir().join("appguard").join("boot.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .unwrap_or(Value::Null);
        let has_rules = !app_rules(&s).is_empty() || cfg.appguard.deny_by_default();
        let enforced = active.as_ref().is_some_and(|a| !a.0.is_empty());
        let error = if !st.error.is_empty() {
            st.error.clone()
        } else if cfg.enabled && cfg.appguard.enabled && has_rules && !enforced && active.as_ref().is_some_and(|a| a.0.waiting.is_empty()) {
            "the app rules are not in the kernel".to_string()
        } else {
            boot["error"].as_str().unwrap_or("").to_string()
        };
        Ok(json!({
            "enabled": cfg.appguard.enabled,
            "firewall_enabled": cfg.enabled,
            "loaded": st.loaded,
            "kernel": release.trim(),
            "lockdown": st.lockdown,
            "hooks": st.hooks,
            "generation": active.as_ref().map_or(st.generation, |a| a.1),
            "mode": cfg.appguard.mode,
            "hardened": cfg.appguard.hardened,
            "attrib": cfg.appguard.attrib,
            "fail": cfg.appguard.fail,
            "udp_bytes": cfg.appguard.udp_bytes,
            "reverse_dns": cfg.appguard.reverse_dns,
            "alerts": cfg.appguard.alerts,
            "error": error,
            "stats": st.stats,
            "pending": self.history().pending(),
            "waiting": active.as_ref().map(|a| a.0.waiting.iter().cloned().collect::<Vec<_>>()).unwrap_or_default(),
            "apps": active.as_ref().map_or(0, |a| a.0.names.len()),
            "monitor_sessions": self.monitor.session_count(),
            "last_close": self.last_close.lock().unwrap_or_else(PoisonError::into_inner).clone().unwrap_or(Value::Null),
        }))
    }

    fn health_of(&self, cache: &Cache, program: &str, matcher: Matcher) -> Health {
        if !matches!(matcher, Matcher::Exe | Matcher::ExeChildren) {
            return Health::Ok;
        }
        let now = self.guard.ident_of(&self.cfg.path(program));
        let deleted = now.is_err()
            && cache.keys(program).iter().any(|k| gident::running_idents_of(&*self.guard, &self.cfg.path("/proc")).contains(k));
        cache.health(program, &now, deleted)
    }

    /// `ListAppRules`: the program rules with what the kernel knows about them.
    pub(super) fn list_app_rules(&self) -> Result<Value> {
        let s = self.load()?;
        let cfg = self.load_config()?;
        let active = self.active_guard(&s, &cfg);
        let cache = self.load_idents();
        let hits = self.guard.hits();
        let mut out = Vec::new();
        for id in &s.order {
            let Some(r) = s.rules.get(id).filter(|r| r.is_app_guard()) else { continue };
            let matcher = appguard::Matcher::parse(&r.program_match).unwrap_or_default();
            let app_id = active
                .as_ref()
                .and_then(|(c, _)| c.names.iter().find(|(_, n)| **n == r.program).map(|(i, _)| *i));
            let (blocked, last) = app_id.and_then(|i| hits.get(&i).copied()).unwrap_or((0, 0));
            let host_rules = !rule_in(id, r).app_level();
            out.push(json!({
                "id": id, "name": r.name, "group": r.group, "program": r.program, "match": matcher.as_str(),
                "action": r.action, "enabled": r.enabled, "host_rules": host_rules,
                "protocol": r.protocol, "remote_addresses": r.remote_addresses, "remote_ports": r.remote_ports,
                "loopback": r.loopback, "alert": r.alert, "pin": r.program_pin,
                "display": gident::display_name(&r.program),
                "health": self.health_of(&cache, &r.program, matcher),
                "enforced": active.as_ref().is_some_and(|(c, _)| c.enforced.contains(id)),
                "app_id": app_id.unwrap_or(0), "blocked": blocked, "last_ns": last,
                "critical": self.critical_target(&r.program, &r.program_match).is_some(),
            }));
        }
        Ok(json!(out))
    }

    /// Primary and supplementary GIDs of `uid` from `/etc/passwd` + `/etc/group`.
    fn caller_gids(&self, uid: u32) -> Vec<u32> {
        let mut gids = Vec::new();
        let mut user = None;
        if let Ok(passwd) = std::fs::read_to_string(self.cfg.path("/etc/passwd")) {
            for line in passwd.lines() {
                let f: Vec<&str> = line.split(':').collect();
                if f.get(2).and_then(|s| s.parse::<u32>().ok()) == Some(uid) {
                    if let Some(g) = f.get(3).and_then(|s| s.parse::<u32>().ok()) {
                        gids.push(g);
                    }
                    user = f.first().map(|s| (*s).to_string());
                    break;
                }
            }
        }
        if let Some(uname) = user {
            if let Ok(group) = std::fs::read_to_string(self.cfg.path("/etc/group")) {
                for line in group.lines() {
                    let f: Vec<&str> = line.split(':').collect();
                    let members = f.get(3).copied().unwrap_or("");
                    if members.split(',').any(|m| m == uname) {
                        if let Some(g) = f.get(2).and_then(|s| s.parse::<u32>().ok()) {
                            if !gids.contains(&g) {
                                gids.push(g);
                            }
                        }
                    }
                }
            }
        }
        gids
    }

    /// Verify that `uid` has POSIX directory-traverse (`+x`) permission across every ancestor
    /// directory of `path` (following symlinks up to 40 hops), preventing root `O_PATH` probes
    /// from leaking file existence or `(dev, ino, gen)` metadata inside `0700` directories.
    pub(super) fn caller_can_traverse(&self, uid: u32, path: &str) -> Result<()> {
        use std::collections::VecDeque;
        use std::os::unix::fs::MetadataExt;
        if uid == 0 {
            return Ok(());
        }
        let gids = self.caller_gids(uid);
        let root = self.cfg.path("/");
        let mut cur = root.clone();
        let mut rest: VecDeque<String> = path
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let mut symlinks = 0u32;
        while let Some(part) = rest.pop_front() {
            if part == "." {
                continue;
            }
            if part == ".." {
                if cur != root {
                    cur.pop();
                }
                continue;
            }
            // Check execute/traverse on the parent directory `cur` (when under `root`).
            if cur != root {
                let meta = match std::fs::symlink_metadata(&cur) {
                    Ok(m) => m,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(_) => {
                        return Err(HelperError::new(
                            crate::error::Kind::NotAuthorized,
                            "path is not accessible to the caller",
                        ))
                    }
                };
                if meta.is_dir() {
                    let mode = meta.mode();
                    let ok = if meta.uid() == uid {
                        mode & 0o100 != 0
                    } else if gids.contains(&meta.gid()) {
                        mode & 0o010 != 0
                    } else {
                        mode & 0o001 != 0
                    };
                    if !ok {
                        return Err(HelperError::new(
                            crate::error::Kind::NotAuthorized,
                            "path is not accessible to the caller",
                        ));
                    }
                }
            }
            let next = cur.join(&part);
            let meta = match std::fs::symlink_metadata(&next) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(_) => {
                    return Err(HelperError::new(
                        crate::error::Kind::NotAuthorized,
                        "path is not accessible to the caller",
                    ))
                }
            };
            if meta.file_type().is_symlink() {
                symlinks += 1;
                if symlinks > 40 {
                    return Err(HelperError::new(
                        crate::error::Kind::NotAuthorized,
                        "too many symbolic links",
                    ));
                }
                let target = std::fs::read_link(&next).map_err(|_| {
                    HelperError::new(
                        crate::error::Kind::NotAuthorized,
                        "path is not accessible to the caller",
                    )
                })?;
                let target_s = target.to_string_lossy();
                let new_parts: Vec<String> = target_s
                    .trim_start_matches('/')
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                if target.is_absolute() {
                    cur = root.clone();
                }
                for p in new_parts.into_iter().rev() {
                    rest.push_front(p);
                }
                continue;
            }
            cur = next;
        }
        Ok(())
    }

    /// `IdentifyProgram`.
    pub(super) fn identify(&self, caller: &crate::polkit::Caller, path: &str) -> Result<Value> {
        // A plain full path: no `..` (or `.`, or empty) part, so the answer never describes a file
        // reached by climbing out of a folder.
        if !path.starts_with('/')
            || path.len() > 4096
            || path.chars().any(char::is_control)
            || path.split('/').skip(1).any(|s| s.is_empty() || s == "." || s == "..")
        {
            return invalid("a program is a full path");
        }
        self.caller_can_traverse(caller.uid, path)?;
        let ident = self.guard.ident_of(&self.cfg.path(path));
        let critical = self.critical_target(path, "exe");
        let interp = appguard::safety::interpreter(path);
        Ok(json!({
            "path": path,
            "display": gident::display_name(path),
            "exists": ident.is_ok(),
            "keys": ident.as_ref().map(|k| vec![json!({"dev": k.dev, "ino": k.ino, "gen": k.gen})]).unwrap_or_default(),
            "untouchable": self.untouchable_target(path, "exe"),
            "critical": critical.map(|c| json!({"what": c.what, "en": c.en, "uk": c.uk})),
            "interpreter": interp.map(|i| json!({"kind": i.kind, "en": i.en, "uk": i.uk})),
        }))
    }

    /// The one-click rule of a program, if there is one.
    fn one_click(s: &State, program: &str, matcher: &str) -> Option<String> {
        s.order
            .iter()
            .find(|id| {
                s.rules.get(*id).is_some_and(|r| {
                    r.group == APP_GROUP
                        && r.program == program
                        && r.program_match == matcher
                        && r.is_app_guard()
                        && rule_in(id, r).app_level()
                })
            })
            .cloned()
    }

    /// `SetAppVerdict`: allow, block or default (remove the one-click rule).
    pub(super) fn set_app_verdict(
        &self,
        s: &mut State,
        cfg: &mut FwConfig,
        v: &AppVerdict,
        probe_rule: &Rule,
        elevated: bool,
        risky_confirmed: bool,
    ) -> Result<String> {
        self.check_target(probe_rule)?;
        let now_risky = v.verdict == "block" && self.critical_target(&v.path, &v.matcher).is_some();
        if (!elevated && (now_risky || v.loopback)) || (!risky_confirmed && now_risky) {
            return Err(HelperError::new(
                crate::error::Kind::Refused,
                "program target changed during authorization: administrator confirmation is required",
            ));
        }
        let matcher = if v.matcher == "exe" { String::new() } else { v.matcher.clone() };
        let existing = Self::one_click(s, &v.path, &matcher);
        let id = match v.verdict.as_str() {
            "default" => {
                if let Some(id) = &existing {
                    s.rules.remove(id);
                    s.order.retain(|i| i != id);
                }
                existing.unwrap_or_default()
            }
            verdict => {
                let action = if verdict == "block" { "deny" } else { "allow" };
                let mut r = Rule::plain(
                    format!("App: {}", gident::display_name(&v.path)),
                    APP_GROUP,
                    "",
                    "out",
                    action,
                );
                r.program = v.path.clone();
                r.program_match = matcher;
                r.loopback = v.loopback;
                r.program_pin = v.pin;
                match existing {
                    Some(id) => {
                        let keep = s.rules.get(&id).map(|o| o.description.clone()).unwrap_or_default();
                        r.description = keep;
                        s.rules.insert(id.clone(), r);
                        id
                    }
                    None => self.insert_rule(s, &r)?,
                }
            }
        };
        if v.pin {
            let mut cache = self.load_idents();
            let e = cache.programs.entry(v.path.clone()).or_default();
            e.pinned = true;
            e.sha256 = gident::file_sha256(&self.cfg.path(&v.path)).unwrap_or_default();
            self.save_idents(&cache)?;
        }
        if !v.close_existing {
            // The caller keeps existing connections: only new ones are refused.
            *self.skip_close.lock().unwrap_or_else(PoisonError::into_inner) = true;
        }
        let r = self.sync_nft(s, cfg, false);
        *self.skip_close.lock().unwrap_or_else(PoisonError::into_inner) = false;
        r?;
        Ok(id)
    }

    /// `AddAppNetRule`: a program + host/port rule in the managed group.
    pub(super) fn add_app_net_rule(
        &self,
        s: &mut State,
        cfg: &FwConfig,
        r: &Rule,
        elevated: bool,
        risky_confirmed: bool,
    ) -> Result<String> {
        self.check_target(r)?;
        let now_risky = self.risky_rule(r);
        if (!elevated && (r.loopback || now_risky)) || (!risky_confirmed && now_risky) {
            return Err(HelperError::new(
                crate::error::Kind::Refused,
                "program target changed during authorization: administrator confirmation is required",
            ));
        }
        let id = self.insert_rule(s, r)?;
        self.sync_nft(s, cfg, false)?;
        Ok(id)
    }

    /// `CloseConnections`: an administrator closes any listed socket, anyone else only their own.
    pub(super) fn close_connections(&self, caller: &crate::polkit::Caller, list: &[(u64, u64)]) -> Result<u32> {
        let only = (!monitor::is_admin(&self.cfg, caller.uid)).then_some(caller.uid);
        appguard::destroy::close_exact(&self.monitor, &*self.guard, list, only).map_err(|e| {
            if only.is_some() && e.contains("administrator") {
                HelperError::new(crate::error::Kind::NotAuthorized, e)
            } else {
                HelperError::failed(e)
            }
        })
    }

    /// `SetAppGuardOptions`.
    pub(super) fn set_options(&self, s: &mut State, cfg: &mut FwConfig, o: &GuardOptions) -> Result<u64> {
        let g = &mut cfg.appguard;
        if let Some(v) = &o.mode {
            g.mode = v.clone();
        }
        if let Some(v) = &o.fail {
            g.fail = v.clone();
        }
        for (want, to) in [
            (o.enabled, &mut g.enabled),
            (o.hardened, &mut g.hardened),
            (o.attrib, &mut g.attrib),
            (o.udp_bytes, &mut g.udp_bytes),
            (o.reverse_dns, &mut g.reverse_dns),
            (o.alerts, &mut g.alerts),
        ] {
            if let Some(v) = want {
                *to = v;
            }
        }
        if o.udp_bytes.is_some() {
            self.set_conntrack_acct(g.udp_bytes)?;
        }
        if !g.enabled {
            // Turning App Guard off removes it from the kernel entirely.
            self.touched.store(true, Ordering::Relaxed);
        }
        self.sync_nft(s, cfg, false)?;
        if !cfg.appguard.enabled || cfg.appguard.fail == "alert" {
            self.lift_lockdown();
        }
        Ok(self.active.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map_or(0, |a| a.1))
    }

    /// Per-flow byte counters (`nf_conntrack_acct`), kept across boots by a sysctl file.
    fn set_conntrack_acct(&self, on: bool) -> Result<()> {
        let file = self.cfg.path("/etc/sysctl.d/60-nfua-firewall-acct.conf");
        if on {
            store::ensure_dir(&self.cfg.path("/etc/sysctl.d"), 0o755)
                .and_then(|()| store::write_atomic(&file, b"net.netfilter.nf_conntrack_acct = 1\n", 0o644))
                .map_err(|e| HelperError::failed(format!("the sysctl file could not be written: {e}")))?;
        } else if let Err(e) = std::fs::remove_file(&file) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(HelperError::failed(format!("the sysctl file could not be removed: {e}")));
            }
        }
        let live = self.cfg.path("/proc/sys/net/netfilter/nf_conntrack_acct");
        if live.exists() {
            std::fs::write(&live, if on { "1\n" } else { "0\n" })
                .map_err(|e| HelperError::failed(format!("nf_conntrack_acct: {e}")))?;
        }
        Ok(())
    }

    /// Replace the program rules and settings with those of one recorded generation, and apply.
    fn restore_record(&self, s: &mut State, cfg: &mut FwConfig, rec: &Record) -> Result<()> {
        self.restore_into(s, cfg, rec)?;
        *self.restoring.lock().unwrap_or_else(PoisonError::into_inner) = Some(rec.generation);
        self.sync_nft(s, cfg, false)
    }

    /// The program rules and settings of one recorded generation, into `s` and `cfg` only.
    fn restore_into(&self, s: &mut State, cfg: &mut FwConfig, rec: &Record) -> Result<()> {
        let mine: Vec<String> = s.rules.iter().filter(|(_, r)| r.is_app_guard()).map(|(id, _)| id.clone()).collect();
        for id in &mine {
            s.rules.remove(id);
        }
        s.order.retain(|id| !mine.contains(id));
        for id in &rec.order {
            let Some(v) = rec.rules.get(id) else { continue };
            let r: Rule = serde_json::from_value(v.clone())
                .map_err(|e| HelperError::failed(format!("generation {} is damaged: {e}", rec.generation)))?;
            s.insert(id, r, false);
        }
        cfg.appguard = rec.settings.clone().normalized();
        Ok(())
    }

    /// The generation the current one was made from (an undo restores an older one).
    fn base_of(&self, generation: u64) -> u64 {
        self.history()
            .load(generation)
            .and_then(|r| r.what.strip_prefix("restore ").and_then(|g| g.parse().ok()))
            .unwrap_or(generation)
    }

    /// `UndoAppGuard`: back to the generation before the current one.
    pub(super) fn undo(&self) -> Result<u64> {
        self.change(|s, cfg| {
            let cur = self.active_guard(s, cfg).map_or(0, |a| a.1);
            let h = self.history();
            let target = h.before(self.base_of(cur)).ok_or_else(|| HelperError::invalid("there is nothing to undo"))?;
            let rec = h.load(target).ok_or_else(|| HelperError::failed("the earlier generation cannot be read"))?;
            self.restore_record(s, cfg, &rec)?;
            Ok(self.active.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map_or(0, |a| a.1))
        })
    }

    /// A change that can cut this PC off (blocking a critical program, service or user, deny by
    /// default, App Guard off, `fail=alert`): it stays only if confirmed within 30 s. The commit,
    /// the pending entry and its timer happen under one apply lock, and if the timer cannot be
    /// armed the change is undone at once.
    pub(super) fn risky_change<T>(&self, work: impl FnOnce(&mut State, &mut FwConfig) -> Result<T>) -> Result<T> {
        let baseline = std::cell::Cell::new(0u64);
        self.change_then(
            |s, cfg| {
                baseline.set(self.confirmed_baseline(s, cfg));
                work(s, cfg)
            },
            |_| self.arm_revert(baseline.get()),
        )
    }

    /// The generation a revert goes back to: the last confirmed one. A risky change made while
    /// another still waits for its confirmation keeps that older, confirmed baseline.
    fn confirmed_baseline(&self, s: &State, cfg: &FwConfig) -> u64 {
        match self.history().pending() {
            Some(p) => p.previous,
            None => self.active_guard(s, cfg).map_or(0, |a| a.1),
        }
    }

    /// Arm the revert job (apply lock held): unless confirmed within 30 s, `previous` comes back.
    fn arm_revert(&self, previous: u64) -> Result<()> {
        let generation = self.active.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map_or(0, |a| a.1);
        let h = self.history();
        if generation == 0 || generation == previous {
            return Ok(());
        }
        if h.load(previous).is_none() {
            return Err(HelperError::failed(format!(
                "the rules this change would go back to (generation {previous}) are not recorded, so it was not kept"
            )));
        }
        let old = h.pending();
        let p = Pending { generation, previous, deadline: store::unix_now() + REVERT_SECS };
        h.set_pending(Some(&p)).map_err(|e| HelperError::failed(format!("the safety timer could not be recorded: {e}")))?;
        let unit = format!("--unit=nfua-fw-revert-{generation}");
        let delay = format!("--on-active={REVERT_SECS}s");
        let gen_text = generation.to_string();
        let armed = self
            .runner
            .run(Tool::SystemdRun, &[&delay, &unit, "--collect", HELPER, "--firewall-revert-unconfirmed", &gen_text])
            .map_err(HelperError::failed)
            .and_then(|out| {
                if out.ok {
                    Ok(())
                } else {
                    Err(HelperError::failed(format!("the safety timer could not be set: {}", out.why())))
                }
            });
        if let Err(e) = armed {
            let _ = h.set_pending(old.as_ref());
            return Err(e);
        }
        // The timer of an earlier unconfirmed change is replaced by this one.
        if let Some(o) = old.filter(|o| o.generation != generation) {
            let _ = self.runner.run(Tool::Systemctl, &["stop", &format!("nfua-fw-revert-{}.timer", o.generation)]);
        }
        Ok(())
    }

    /// `ConfirmGeneration`: keep a risky change.
    pub(super) fn confirm(&self, generation: u64) -> Result<()> {
        let _lock = self.acquire_apply_lock()?;
        let h = self.history();
        match h.pending() {
            Some(p) if p.generation == generation => {
                let unit = format!("nfua-fw-revert-{generation}.timer");
                let _ = self.runner.run(Tool::Systemctl, &["stop", &unit]);
                h.set_pending(None).map_err(|e| HelperError::failed(e.to_string()))
            }
            Some(_) => invalid("that change is no longer waiting for confirmation"),
            None => Ok(()),
        }
    }

    /// `--firewall-revert-unconfirmed <gen>`: the 30 s passed without a confirmation. The pending
    /// entry is read, used and cleared under the same apply lock as `ConfirmGeneration`.
    pub fn revert_unconfirmed(&self, generation: u64) -> Result<bool> {
        let h = self.history();
        self.change_then(
            |s, cfg| {
                let Some(p) = h.pending().filter(|p| p.generation == generation) else { return Ok(false) };
                let rec = h.load(p.previous).ok_or_else(|| HelperError::failed("the earlier generation cannot be read"))?;
                self.restore_record(s, cfg, &rec)?;
                Ok(true)
            },
            |done| {
                if *done {
                    // A pending entry left behind only means boot reverts once more.
                    let _ = h.set_pending(None);
                }
                Ok(())
            },
        )
    }

    /// Boot, before anything is applied: a change still waiting for its confirmation lost its
    /// timer with the reboot, so the confirmed rules are put back in the saved files. The apply
    /// lock is held by the caller.
    pub(super) fn revert_pending_at_boot(&self, log: &dyn Fn(&str)) {
        let h = self.history();
        let Some(p) = h.pending() else { return };
        let Some(rec) = h.load(p.previous) else {
            log(&format!("nfua-firewall: generation {} was never confirmed, but generation {} cannot be read", p.generation, p.previous));
            return;
        };
        let put_back = (|| -> Result<()> {
            let mut s = self.load()?;
            let mut cfg = self.load_config()?;
            self.restore_into(&mut s, &mut cfg, &rec)?;
            self.save_config(&cfg)?;
            self.save(&s)
        })();
        match put_back {
            Ok(()) => {
                *self.restoring.lock().unwrap_or_else(PoisonError::into_inner) = Some(rec.generation);
                let _ = h.set_pending(None);
                log(&format!(
                    "nfua-firewall: generation {} was never confirmed: back to generation {}",
                    p.generation, p.previous
                ));
            }
            Err(e) => log(&format!("nfua-firewall: the unconfirmed generation {} could not be reverted: {}", p.generation, e.message)),
        }
    }

    /// `--firewall-refresh-idents` (after package updates) and `--firewall-bind-cgroup` (a unit
    /// started): recompile so new inodes and cgroup ids get in. A no-op when nothing changed.
    pub fn refresh(&self) -> Result<()> {
        self.change(|s, cfg| self.sync_nft(s, cfg, false))
    }

    fn viewer(&self, caller: &crate::polkit::Caller) -> Viewer {
        Viewer { sender: caller.sender.clone(), uid: caller.uid, admin: monitor::is_admin(&self.cfg, caller.uid) }
    }

    /// Live view. A session belongs to the bus name that opened it.
    pub(super) fn monitor_open(&self, caller: &crate::polkit::Caller, opts: Opts) -> Result<String> {
        self.monitor.open(&self.viewer(caller), opts, &*self.guard).map_err(HelperError::failed)
    }

    pub(super) fn monitor_poll(&self, caller: &crate::polkit::Caller, token: &str, since: u64) -> Result<Value> {
        let active = self.active.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let (apps, names) = active.map(|(c, _)| (c.apps, c.names)).unwrap_or_default();
        self.monitor
            .poll(token, &self.viewer(caller), since, &*self.guard, &|k| apps.get(k).copied(), &|id| names.get(&id).cloned())
            .map_err(HelperError::invalid)
    }

    pub(super) fn monitor_close(&self, caller: &crate::polkit::Caller, token: &str) {
        self.monitor.close(token, &caller.sender, &*self.guard);
    }

    /// Sessions whose window stopped polling or went away end here (called about twice a second
    /// while the helper idles).
    pub(super) fn expire_sessions(&self) {
        if !self.monitor.busy() {
            return;
        }
        let mut last = self.last_expire.lock().unwrap_or_else(PoisonError::into_inner);
        if last.elapsed() < std::time::Duration::from_secs(2) {
            return;
        }
        *last = std::time::Instant::now();
        drop(last);
        let bus = self.bus.lock().unwrap_or_else(PoisonError::into_inner).clone();
        self.monitor.expire(&*self.guard, &|name| bus.as_ref().is_none_or(|b| b.has_name(name)));
    }

    fn lockdown_marker(&self) -> PathBuf {
        self.state_dir().join("appguard").join("lockdown")
    }

    /// End a boot lockdown, if one is in place.
    pub(super) fn lift_lockdown(&self) {
        let marker = self.lockdown_marker();
        if !marker.exists() {
            return;
        }
        if self.nft_apply_script(&lift_lockdown_nft_script()).is_ok() {
            let _ = std::fs::remove_file(&marker);
        }
    }

    /// The identities of the system's own init, under any of its names.
    fn init_idents(&self) -> Vec<FwIdent> {
        ["/usr/lib/systemd/systemd", "/sbin/init"].iter().filter_map(|p| self.guard.ident_of(&self.cfg.path(p)).ok()).collect()
    }

    /// The real path of a program as this system resolves it (`/bin/ssh` is `/usr/bin/ssh`).
    fn real_path(&self, program: &str) -> Option<String> {
        let real = std::fs::canonicalize(self.cfg.path(program)).ok()?;
        let root = std::fs::canonicalize(&self.cfg.root).ok()?;
        let rel = real.strip_prefix(&root).ok()?;
        Some(format!("/{}", rel.display()))
    }

    /// A program rule target that must never get a rule: init, by name, real path or identity.
    pub(super) fn untouchable_target(&self, program: &str, matcher: &str) -> bool {
        if !matches!(Matcher::parse(matcher).unwrap_or_default(), Matcher::Exe | Matcher::ExeChildren) {
            return false;
        }
        if appguard::safety::untouchable(program) || self.real_path(program).is_some_and(|p| appguard::safety::untouchable(&p)) {
            return true;
        }
        let init = self.init_idents();
        !init.is_empty() && gident::ident_stat(&self.cfg.path(program)).is_ok_and(|k| init.iter().any(|i| i.dev == k.dev && i.ino == k.ino))
    }

    /// The critical program, service or user a rule would reach, judged by what it really
    /// reaches: merged-/usr aliases, symlinks, hard links and bind mounts of a critical file,
    /// critical system units and root or the network's system users.
    pub(super) fn critical_target(&self, program: &str, matcher: &str) -> Option<appguard::safety::Critical> {
        use appguard::safety;
        match Matcher::parse(matcher).unwrap_or_default() {
            Matcher::Service => safety::critical_unit(program),
            Matcher::Uid => safety::critical_user(program, self.uid_of(program)),
            Matcher::Exe | Matcher::ExeChildren => {
                if let Some(c) = safety::critical(program).or_else(|| self.real_path(program).and_then(|p| safety::critical(&p))) {
                    return Some(c);
                }
                let me = gident::ident_stat(&self.cfg.path(program)).ok()?;
                safety::critical_files()
                    .find(|f| gident::ident_stat(&self.cfg.path(f)).is_ok_and(|k| k.dev == me.dev && k.ino == me.ino))
                    .and_then(safety::critical)
            }
        }
    }

    /// A program rule that blocks something critical: the switch-level password and a
    /// confirm-or-revert.
    pub(super) fn risky_rule(&self, r: &Rule) -> bool {
        r.enabled
            && r.is_app_guard()
            && matches!(r.action.as_str(), "deny" | "reject")
            && self.critical_target(&r.program, &r.program_match).is_some()
    }

    /// App Guard at boot, after nftables is loaded. If the programs cannot be loaded while
    /// rules need them, `fail=lockdown` keeps the network closed except for the basics.
    pub(super) fn boot_guard(&self, s: &State, cfg: &FwConfig, log: &dyn Fn(&str)) -> i32 {
        let record = |err: &str| {
            let dir = self.state_dir().join("appguard");
            let text = json!({"time": store::unix_now(), "error": err}).to_string() + "\n";
            let _ = store::ensure_dir(&dir, 0o700).and_then(|()| store::write_atomic(&dir.join("boot.json"), text.as_bytes(), 0o600));
        };
        let result = (|| -> std::result::Result<Compiled, String> {
            let c = self.compile_state(s, cfg).map_err(|e| e.message)?;
            let generation = self.next_generation();
            self.guard.stage(&c, generation)?;
            if let Err(e) = self.guard.commit(&c, generation) {
                self.guard.abandon(&c);
                return Err(e);
            }
            *self.active.lock().unwrap_or_else(PoisonError::into_inner) = Some((c.clone(), generation));
            Ok(c)
        })();
        match result {
            Ok(c) => {
                record("");
                self.lift_lockdown();
                if !c.is_empty() {
                    log(&format!("nfua-firewall: App Guard enforces {} app(s), hooks: {}", c.names.len(), c.hooks.len()));
                }
                0
            }
            Err(e) => {
                record(&e);
                let needs = cfg.appguard.deny_by_default()
                    || app_rules(s).iter().any(|r| r.denies() || cfg.appguard.deny_by_default());
                if needs && cfg.appguard.fail != "alert" {
                    let script = lockdown_nft_script(self.uid_of("systemd-resolve"));
                    match self.nft_apply_script(&script) {
                        Ok(()) => {
                            let _ = store::write_atomic(&self.lockdown_marker(), b"{}\n", 0o600);
                            log(&format!("nfua-firewall: App Guard failed ({e}); new outgoing traffic locked down to the basics"))
                        }
                        Err(n) => log(&format!("nfua-firewall: CRITICAL: App Guard failed ({e}) and the lockdown table failed too: {}", n.message)),
                    }
                    1
                } else {
                    log(&format!("nfua-firewall: App Guard is not enforced: {e}"));
                    if needs { 1 } else { 0 }
                }
            }
        }
    }
}

/// Parsed `SetAppVerdict` request.
#[derive(Debug, Clone)]
pub(super) struct AppVerdict {
    pub path: String,
    pub verdict: String,
    pub matcher: String,
    pub close_existing: bool,
    pub loopback: bool,
    pub pin: bool,
}

/// Parsed `SetAppGuardOptions` request.
#[derive(Debug, Clone, Default)]
pub(super) struct GuardOptions {
    pub enabled: Option<bool>,
    pub mode: Option<String>,
    pub hardened: Option<bool>,
    pub attrib: Option<bool>,
    pub fail: Option<String>,
    pub udp_bytes: Option<bool>,
    pub reverse_dns: Option<bool>,
    pub alerts: Option<bool>,
}

impl GuardOptions {
    /// Turning on deny-by-default, turning App Guard off, or `fail=alert` weakens or risks the
    /// network: the switch-level password and a confirm-or-revert.
    pub fn risky(&self) -> bool {
        self.mode.as_deref() == Some("deny") || self.enabled == Some(false) || self.fail.as_deref() == Some("alert")
    }
}

/// The table boot adds when app rules exist but cannot be enforced (`fail=lockdown`).
pub(super) const LOCKDOWN_TABLE: &str = "nfua_appguard_lockdown";

/// What boot loads when app rules exist but cannot be enforced: a table of its own with only an
/// `output` chain, so the user's input and forward rules (SSH, file sharing, bridged VMs) keep
/// working and nothing of `nfua_firewall` is touched. Flows that already exist keep running
/// (replies of inbound SSH sessions included); new outbound traffic is refused except loopback,
/// DHCP, IPv6 neighbour discovery and multicast listener reports, and the resolver's own DNS.
/// It goes away by itself once App Guard loads, is turned off, or is set to `fail=alert`.
pub(super) fn lockdown_nft_script(resolver_uid: Option<u32>) -> String {
    let dns = resolver_uid
        .map(|u| {
            format!(
                "        meta skuid {u} udp dport {{ 53, 853 }} accept\n        meta skuid {u} tcp dport {{ 53, 853 }} accept\n"
            )
        })
        .unwrap_or_default();
    format!(
        "add table inet {LOCKDOWN_TABLE}\n\
delete table inet {LOCKDOWN_TABLE}\n\n\
table inet {LOCKDOWN_TABLE} {{\n\
    chain output {{\n\
        type filter hook output priority filter; policy drop;\n\
        oif \"lo\" accept\n\
        ct state established,related accept\n\
        meta nfproto ipv4 udp sport 68 udp dport 67 accept\n\
        udp sport 546 udp dport 547 accept\n\
        icmpv6 type {{ nd-neighbor-solicit, nd-neighbor-advert, nd-router-solicit, mld-listener-report, mld2-listener-report }} accept\n\
{dns}        drop comment \"nfua-appguard-lockdown\"\n\
    }}\n\
}}\n"
    )
}

/// Removes the lockdown table (and nothing else).
pub(super) fn lift_lockdown_nft_script() -> String {
    format!("add table inet {LOCKDOWN_TABLE}\ndelete table inet {LOCKDOWN_TABLE}\n")
}
