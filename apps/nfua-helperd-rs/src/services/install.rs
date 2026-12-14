//! `io.github.nfuaos.Install1`: install, remove and update packages, on the user's click only.
//!
//! A request is checked before the password prompt. After it, the same change is simulated as root: when
//! it would now remove or downgrade more than the user accepted, nothing runs and the error carries the
//! new plan. A package file is copied with the caller's own rights into a folder only root can read, and
//! only that copy, with the hash the user saw, is installed. Old versions are kept for Undo.
//!
//! One job at a time. The slot is taken only after polkit said yes. Cancellation requests a graceful group interrupt.

mod corefonts;

use super::{args, brief, locale, method, not_supported, Access, Bus, Event, Info, Method, Prepared, Reply, Service};
use crate::debconf::{Answers, Debconf};
use crate::error::{HelperError, Kind, Result};
use crate::packages::{self as pk, Accept, Apt, Change, Expect, Installed, Plan, Request};
use crate::polkit::Caller;
use crate::runner::{Io, Runner, Tool};
use crate::kernels::{self, Kernels, Policy};
use crate::{asuser, read_optional, safety, store, Config};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use zbus::message::Body;

const REFRESH: &str = "io.github.nfuaos.install.refresh";
const CHANGE: &str = "io.github.nfuaos.install.change";
const AUTO: &str = "io.github.nfuaos.install.auto";
const KERNELS: &str = "io.github.nfuaos.install.kernels";
/// 1.3 was `InstallResolve`; 1.4 adds the kernel planner, the job mirror and parallel downloads.
const SERVICE_VERSION: &str = "1.4";
/// Clients feature-detect, they never compare versions.
const FEATURES: &[&str] = &["kernel-prune", "job-mirror", "parallel-download", "transfer-signal"];

type Sig = &'static [(&'static str, &'static str)];
const REQUEST: Sig = &[("request", "s")];
const RESULT: Sig = &[("result", "s")];

const METHODS: &[Method] = &[
    method("GetInfo", &[], &[("info", "s")]),
    method("Run", REQUEST, RESULT),
    method("Cancel", &[("token", "s")], &[("stopped", "b")]),
    method("Undo", REQUEST, RESULT),
    method("Clean", REQUEST, RESULT),
    method("SetAuto", REQUEST, RESULT),
    method("Language", REQUEST, RESULT),
    method("InstallResolve", REQUEST, RESULT),
    method("KernelPlan", REQUEST, RESULT),
    method("PruneKernels", REQUEST, RESULT),
    method("GetJob", &[], &[("job", "s")]),
    method("Answer", &[("token", "s"), ("qid", "s"), ("answers", "s")], &[("taken", "b")]),
];

pub static INFO: Info = Info {
    key: "install",
    iface: "io.github.nfuaos.Install1",
    path: "/io/github/nfuaos/Install1",
    state_dir: "nfua-install",
    methods: METHODS,
    signals: &[
        ("Question", &[("token", "s"), ("qid", "s"), ("questions", "s")]),
        ("Progress", &[("token", "s"), ("phase", "s"), ("percent", "d"), ("text", "s")]),
        ("Output", &[("token", "s"), ("line", "s")]),
        ("Step", &[("token", "s"), ("phase", "s"), ("package", "s"), ("percent", "d"), ("text", "s")]),
        ("Transfer", &[("token", "s"), ("data", "s")]),
    ],
    properties: &[],
};

/// Methods that need the job slot.
const JOBS: &[&str] = &["Run", "Undo", "Clean", "Language", "PruneKernels"];
/// Their changes are kept as an update set.
const SET_OPS: &[&str] = &["install", "remove", "purge", "update", "update-all", "full-upgrade", "deb", "change"];
const TAIL: usize = 60;
const ASK_WAIT: Duration = Duration::from_secs(1800);
const QUIET: Duration = Duration::from_secs(30);
const PARTIAL: &str = "Warning: an optional repository could not be refreshed; continuing with available package lists.";

const AUTO_CONF: &str = "/etc/nfua-install/auto.json";
const AUTO_DROPIN: &str = "/etc/systemd/system/nfua-update.timer.d/10-schedule.conf";
const AUTO_TIMER: &str = "nfua-update.timer";
const DAYS: &[&str] = &["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

/// Descriptors of data a package fetches after it is set up (one file per package, named after it).
const DATA_HOOKS: &str = "/usr/share/package-data-downloads";
/// Fonts land below this folder; a change here needs a font cache rebuild.
const FONT_DIR: &str = "/usr/share/fonts";

const LOCALE_GEN: &str = "/etc/locale.gen";
const LOCALES: &str = "/usr/lib/locale";

struct Job {
    token: String,
    uid: u32,
    method: String,
    cancelled: bool,
    phase: String,
    status: String,
    percent: f64,
    started: f64,
    /// The last `Transfer` of a parallel download (for `GetJob` mirrors).
    transfer: Option<String>,
    /// The package manager began to change packages.
    touched: bool,
    questions: Option<Arc<Debconf>>,
}

#[derive(Default)]
struct Jobs {
    running: Option<Job>,
    /// Polkit is still being asked about these.
    waiting: Vec<Job>,
}

pub struct Install {
    cfg: Config,
    apt: Apt,
    jobs: Mutex<Jobs>,
    auto: Mutex<()>,
    bus: Mutex<Option<Arc<dyn Bus>>>,
    ask_wait: Duration,
    /// Fetch package data after an install: only on the real system, never below a test root.
    data_downloads: bool,
    /// Test stand-in for the free bytes of /boot (`None` = measure).
    boot_free_override: Option<u64>,
    /// `KernelPlan` is open to everybody and runs dpkg and an apt simulation: rate-limited.
    plan_limit: super::RateLimit,
}

fn invalid<T>(m: impl Into<String>) -> Result<T> {
    Err(HelperError::invalid(m))
}

fn busy<T>() -> Result<T> {
    Err(HelperError::new(Kind::Busy, "another package job is running; wait until it has finished"))
}

/// The result of a job, as the clients read it.
#[derive(Debug, Clone, Default)]
struct Outcome {
    ok: bool,
    rc: Option<i32>,
    op: String,
    cancelled: bool,
    phase: String,
    tail: Vec<String>,
    note: String,
    /// Everything that could say why a refresh failed.
    said: Vec<String>,
    more: Map<String, Value>,
}

impl Outcome {
    fn json(self) -> Value {
        let mut v = json!({
            "ok": self.ok, "rc": self.rc, "op": self.op, "cancelled": self.cancelled, "phase": self.phase,
            "tail": self.tail[self.tail.len().saturating_sub(TAIL)..], "note": self.note,
        });
        for (k, x) in self.more {
            v[k] = x;
        }
        v
    }
}

/// Holds the job slot and the lock file shared with the update timer.
struct Slot<'a> {
    me: &'a Install,
    token: String,
    op: String,
    /// Label of the restore point the package manager's hook makes: type, description, skip.
    label: Option<(Option<String>, String, bool)>,
    /// The kernel a typed Full Control request may remove (handed to the package manager hook).
    kernel_override: Option<String>,
    _lock: File,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if let Some(q) = self.me.jobs().running.take().and_then(|j| j.questions) {
            q.stop();
        }
    }
}

impl Slot<'_> {
    fn job<T>(&self, f: impl FnOnce(&mut Job) -> T) -> Option<T> {
        self.me.jobs().running.as_mut().map(f)
    }
    fn cancelled(&self) -> bool {
        self.job(|j| j.cancelled).unwrap_or(true)
    }
    fn emit(&self, e: Event<'_>) {
        self.me.emit(e);
    }
    fn progress(&self, phase: &str, percent: f64, text: &str) {
        self.job(|j| {
            j.phase = phase.into();
            j.status = text.into();
            j.percent = percent;
        });
        self.emit(Event::Progress { token: &self.token, phase, percent, text });
    }
    fn output(&self, line: &str) {
        self.emit(Event::Output { token: &self.token, line });
    }
    /// The next package manager call of this job starts fresh.
    fn again(&self) {
        self.job(|j| j.touched = false);
    }
    fn outcome(&self, rc: Option<i32>, tail: Vec<String>, note: &str) -> Outcome {
        let (cancelled, phase) = self.job(|j| (j.cancelled, j.phase.clone())).unwrap_or_default();
        Outcome {
            ok: rc == Some(0) && !cancelled, rc, op: self.op.clone(), cancelled, phase, tail, note: note.into(),
            ..Outcome::default()
        }
    }
    fn nothing_ran(&self) -> Outcome {
        self.outcome(None, vec![], "cancelled before anything ran")
    }
}

/// An error after old kernels were already removed to make room says so (the user must not read
/// "nothing changed").
fn with_pre_prune(mut e: HelperError, pruned: Option<&Value>) -> HelperError {
    if let Some(p) = pruned.filter(|p| p["ok"] == true) {
        let list: Vec<&str> = p["removed"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        e.message = format!("{} (old kernels had been removed before, to make room in /boot: {})", e.message, list.join(", "));
    }
    e
}

/// `pmstatus:PACKAGE:12.5:TEXT`; the package may hold a colon itself.
fn status_line(l: &str) -> Option<(&str, &str, f64, &str)> {
    let (kind, rest) = l.split_once(':')?;
    rest.match_indices(':').find_map(|(at, _)| {
        let (number, text) = rest[at + 1..].split_once(':')?;
        let plain = number.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        Some((kind, &rest[..at], number.parse().ok().filter(|_| plain)?, text))
    })
}

/// Read the lines of a pipe until `done` is set and nothing is left. A program that keeps the other end
/// open never holds this up.
fn read_status(mut from: File, done: &AtomicBool, line: &dyn Fn(&str)) {
    let (mut buf, mut rest) = ([0u8; 4096], Vec::new());
    loop {
        let ended = done.load(Ordering::Acquire);
        let mut p = libc::pollfd { fd: from.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid `pollfd` that lives for the call.
        let ready = unsafe { libc::poll(&mut p, 1, if ended { 0 } else { 100 }) };
        if ready <= 0 {
            if ended {
                return;
            }
            continue;
        }
        match from.read(&mut buf) {
            Ok(n @ 1..) => {
                for b in &buf[..n] {
                    if *b == b'\n' {
                        line(&String::from_utf8_lossy(&std::mem::take(&mut rest)));
                    } else if rest.len() < 65536 {
                        rest.push(*b);
                    }
                }
            }
            _ => return,
        }
    }
}

fn status_pipe() -> Result<(File, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two new descriptors.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(HelperError::failed(std::io::Error::last_os_error().to_string()));
    }
    // SAFETY: two fresh descriptors that nothing else owns.
    Ok(unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

impl Install {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        let state = cfg.state_dir(INFO.state_dir);
        Self {
            apt: Apt { cfg: cfg.clone(), runner, state },
            jobs: Mutex::default(),
            auto: Mutex::default(),
            bus: Mutex::default(),
            ask_wait: ASK_WAIT,
            data_downloads: cfg_is_live(&cfg),
            boot_free_override: None,
            plan_limit: super::RateLimit::new(6, Duration::from_secs(10)),
            cfg,
        }
    }

    fn jobs(&self) -> MutexGuard<'_, Jobs> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn the_bus(&self) -> Option<Arc<dyn Bus>> {
        self.bus.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn emit(&self, e: Event<'_>) {
        if let Some(b) = self.the_bus() {
            b.emit(&INFO, e);
        }
    }

    /// Permission was given: take the slot and the lock of the timer, unless the caller cancelled or
    /// someone was faster.
    fn claim(&self, method: &str, token: &str, uid: u32, op: &str) -> Result<Slot<'_>> {
        let mut jobs = self.jobs();
        let at = jobs.waiting.iter().position(|j| j.token == token && j.uid == uid && j.method == method);
        let Some(job) = at.map(|i| jobs.waiting.remove(i)) else {
            return Err(HelperError::failed("this request is not known any more"));
        };
        if jobs.running.is_some() {
            return busy();
        }
        let fail = |e: std::io::Error| HelperError::failed(format!("the job lock cannot be used: {e}"));
        store::ensure_dir(&self.apt.state, 0o755).map_err(fail)?;
        let Some(lock) = store::lock(&self.apt.state.join("job.lock"), Duration::ZERO).map_err(fail)? else {
            return busy();
        };
        let mut job = job;
        job.started = store::unix_now_f64();
        jobs.running = Some(job);
        Ok(Slot { me: self, token: token.into(), op: op.into(), label: None, kernel_override: None, _lock: lock })
    }

    fn cancel(&self, token: &str, uid: u32) -> bool {
        let mut jobs = self.jobs();
        let mine = |j: &&mut Job| j.token == token && (j.uid == uid || uid == 0);
        if let Some(j) = jobs.waiting.iter_mut().find(mine) {
            j.cancelled = true;
            return true;
        }
        let Some(j) = jobs.running.as_mut().filter(|j| mine(j)) else { return false };
        j.cancelled = true;
        if let Some(q) = &j.questions {
            q.cancel();
        }
        true
    }

    fn answer(&self, token: &str, qid: &str, answers: Answers, uid: u32) -> bool {
        let q = self.jobs().running.as_ref().filter(|j| j.token == token && j.uid == uid).and_then(|j| j.questions.clone());
        q.is_some_and(|q| q.take(qid, answers))
    }

    // --- the package manager

    fn execute(&self, s: &Slot<'_>, c: &Change) -> Result<Outcome> {
        let (from, to) = status_pipe()?;
        let a = pk::command(c, false, Some(to.as_raw_fd()))?;
        let words: Vec<&str> = a.iter().map(String::as_str).collect();
        let refresh = c.op == "refresh";
        s.progress("download", 0.0, if refresh { "Checking for updates" } else { "Downloading" });
        if s.cancelled() {
            return Ok(s.nothing_ran());
        }
        let mut env: Vec<(&str, &str)> = pk::APT_ENV.to_vec();
        if let Some((kind, text, skip)) = s.label.as_ref().filter(|_| !refresh) {
            env.push(("NFUA_RESTORE_DESCRIPTION", text));
            env.extend(kind.as_deref().map(|k| ("NFUA_RESTORE_TYPE", k)));
            env.extend(skip.then_some(("NFUA_RESTORE_SKIP", "1")));
        }
        let questions = s.job(|j| j.questions.clone()).flatten().filter(|_| !refresh);
        let socket = questions.as_ref().and_then(|q| q.path.to_str().map(str::to_string));
        if let Some(p) = &socket {
            env.extend([("DEBIAN_FRONTEND", "passthrough"), ("DEBCONF_PIPE", p.as_str())]);
        }
        if let Some(k) = &s.kernel_override {
            env.push((crate::snapshot_modes::KERNEL_OVERRIDE_ENV, k.as_str()));
        }
        let (mut tail, mut said) = (Vec::new(), Vec::new());
        let (done, last) = (AtomicBool::new(false), Mutex::new(Instant::now()));
        let began = Instant::now();
        let heard = || *last.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        let status = |l: &str| {
            heard();
            let Some((kind, what, percent, text)) = status_line(l) else { return };
            match kind {
                "dlstatus" => {
                    s.progress("download", percent, text);
                    s.emit(Event::Step { token: &s.token, phase: "download", package: "", percent, text });
                }
                "pmstatus" => {
                    s.job(|j| j.touched = true);
                    s.progress("install", percent, text);
                    let package = Some(pk::base(what)).filter(|p| safety::check_package(p).is_ok()).unwrap_or("");
                    s.emit(Event::Step { token: &s.token, phase: "install", package, percent, text });
                }
                "pmerror" => s.output(&format!("error: {text}")),
                _ => {}
            }
        };
        let ran = std::thread::scope(|scope| {
            scope.spawn(|| read_status(from, &done, &status));
            let mut watch = |line: Option<&str>| {
                if let Some(l) = line.filter(|l| !l.is_empty()) {
                    heard();
                    tail.push(l.to_string());
                    if tail.len() > 400 {
                        tail.remove(0);
                    }
                    if refresh && said.len() < 2000 {
                        said.push(l.to_string());
                    }
                    s.output(l);
                } else if line.is_none() {
                    let quiet = last.lock().unwrap_or_else(PoisonError::into_inner).elapsed() >= QUIET;
                    if quiet {
                        heard();
                        let phase = s.job(|j| j.phase.clone()).filter(|p| p == "download").unwrap_or("install".into());
                        let text = format!(
                            "Still working: a package is downloading or setting up ({} min so far)",
                            began.elapsed().as_secs() / 60
                        );
                        s.emit(Event::Progress { token: &s.token, phase: &phase, percent: 0.0, text: &text });
                    }
                }
                s.cancelled()
            };
            let io = Io {
                fds: &[to.as_raw_fd()], watch: Some(&mut watch), env: &env, package_job: true, ..Io::default()
            };
            let ran = self.apt.runner.run_io(Tool::AptGet, &words, io);
            done.store(true, Ordering::Release);
            ran
        });
        let o = ran.map_err(HelperError::failed)?;
        let text = match o.code {
            Some(0) => "Finished".to_string(),
            Some(n) => format!("Ended with code {n}"),
            None => "Stopped".into(),
        };
        s.progress("done", 100.0, &text);
        Ok(Outcome { said, ..s.outcome(o.code, tail, "") })
    }

    /// Read the package lists again. `Some` = it was cancelled; an error = there is nothing to go on with.
    fn refresh(&self, s: &Slot<'_>, why: &str) -> Result<Option<Outcome>> {
        s.progress("check", 0.0, why);
        let o = self.execute(s, &Change::refresh())?;
        if o.cancelled {
            return Ok(Some(o));
        }
        if !o.ok {
            if o.rc.is_none() || self.apt.lists_empty() || !pk::partial_refresh_ok(&o.said) {
                return Err(HelperError::failed(format!(
                    "the package lists could not be updated ({})", o.tail.last().map(String::as_str).unwrap_or("no reason given")
                )));
            }
            s.output(PARTIAL);
        }
        s.again();
        Ok(None)
    }

    /// Simulate and check: refused, changed since the user looked, or fine.
    fn plan(&self, s: &Slot<'_>, c: &Change) -> Result<Plan> {
        s.progress("check", 0.0, "Checking what will change");
        let p = self.apt.simulate(c)?;
        p.check(c)?;
        Ok(p)
    }

    fn tool(&self, s: &Slot<'_>, tool: Tool, words: &[&str]) -> Result<(Option<i32>, Vec<String>)> {
        s.progress("install", 50.0, words.first().copied().unwrap_or(""));
        let o = self.apt.runner.run(tool, words).map_err(HelperError::failed)?;
        let lines: Vec<String> = o.stdout.lines().chain(o.stderr.lines()).map(str::to_string).collect();
        lines.iter().rev().take(50).rev().for_each(|l| s.output(l));
        Ok((o.code, lines))
    }

    fn add_i386(&self, s: &Slot<'_>) -> Result<(Option<Outcome>, bool)> {
        let fail = |e: String| HelperError::failed(format!("32-bit packages could not be switched on: {e}"));
        let o = self.apt.runner.run(Tool::Dpkg, &["--print-foreign-architectures"]).map_err(fail)?;
        if !o.ok {
            return Err(fail(o.why()));
        }
        if o.stdout.lines().any(|l| l.trim() == "i386") {
            return Ok((None, false));
        }
        s.progress("check", 0.0, "Enabling 32-bit (i386) package support");
        let o = self.apt.runner.run(Tool::Dpkg, &["--add-architecture", "i386"]).map_err(fail)?;
        if !o.ok {
            return Err(fail(o.why()));
        }
        match self.refresh(s, "Refreshing package catalog...") {
            Ok(None) => Ok((None, true)),
            Ok(Some(o)) => {
                let _ = self.apt.runner.run(Tool::Dpkg, &["--remove-architecture", "i386"]);
                Ok((Some(o), false))
            }
            Err(e) => {
                let _ = self.apt.runner.run(Tool::Dpkg, &["--remove-architecture", "i386"]);
                Err(e)
            }
        }
    }

    /// Switch parts of the distribution's archive on and read the lists again; the sources come back when
    /// that fails.
    fn add_components(&self, s: &Slot<'_>, want: &[String]) -> Result<(Option<Outcome>, Option<store::Applied>)> {
        let files = self.apt.with_components(want);
        if files.is_empty() && !want.iter().all(|c| self.apt.components().contains(c)) {
            return Err(HelperError::failed("the distribution's archive was not found in the package sources"));
        }
        if !files.is_empty() {
            let paths: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
            store::backup(&self.apt.state, "sources", &paths)?;
        }
        let done = store::apply(&files)?;
        match self.refresh(s, "Reading the package lists") {
            Ok(None) => Ok((None, (!files.is_empty()).then_some(done))),
            Ok(Some(o)) => match done.rollback()[..] {
                [] => Ok((Some(o), None)),
                ref bad => Err(HelperError::failed(format!("the package sources are not all back: {}", bad.join("; ")))),
            },
            Err(e) => Err(store::undo(&done, e.message)),
        }
    }

    fn keep_sets(&self) -> usize {
        self.auto_settings()["keep_sets"].as_u64().unwrap_or(3) as usize
    }

    fn finish_set(&self, s: &Slot<'_>, set: Option<Value>, o: &mut Outcome) -> Result<()> {
        let Some(mut set) = set else { return Ok(()) };
        let id = set["id"].as_str().unwrap_or("").to_string();
        if !o.ok && !s.job(|j| j.touched).unwrap_or(true) {
            self.apt.delete_set(&id);
            return Ok(());
        }
        set["rc"] = json!(o.rc);
        set["state"] = json!(if o.rc == Some(0) { "installed" } else { "failed" });
        o.more.insert("set".into(), json!(id));
        // The packages are changed already: a record that cannot be written is said, not an error.
        if let Err(e) = self.apt.write_set(&set) {
            o.note = e.message;
        }
        self.apt.prune(self.keep_sets(), &id);
        Ok(())
    }

    fn run(&self, c: &Caller, r: Request) -> Result<Value> {
        let mut s = self.claim("Run", &r.token, c.uid, &r.change.op)?;
        if s.cancelled() {
            return Ok(s.nothing_ran().json());
        }
        let mut staged = Staged(None);
        let mut change = r.change.clone();
        let mut deb = None;
        if let Some((path, sha)) = &r.deb {
            s.progress("check", 0.0, "Checking the package file");
            let dir = self.apt.state.join("staging");
            let f = asuser::stage(&self.cfg.root, path, c.uid, sha, &dir, pk::MAX_DEB).map_err(HelperError::invalid)?;
            staged.0 = Some(f.clone());
            change.files = vec![f.to_str().unwrap_or("").into()];
            deb = self.apt.deb_fields(&f).map(|x| x.0);
            if deb.is_none() {
                return invalid("this file is not a valid package");
            }
        }
        if change.op == "refresh" {
            let mut o = self.execute(&s, &change)?;
            if !o.ok && !o.cancelled && o.rc.is_some() && !self.apt.lists_empty() && pk::partial_refresh_ok(&o.said) {
                s.output(PARTIAL);
                o.ok = true;
                o.more.extend([("partial".to_string(), json!(true)), ("warning".to_string(), json!(PARTIAL))]);
            }
            return Ok(o.json());
        }
        let mut fresh = false;
        let mut sources_applied: Option<store::Applied> = None;
        let mut i386_added = false;
        let rollback_pre = |sources: &Option<store::Applied>, i386: bool| {
            if i386 {
                let _ = self.apt.runner.run(Tool::Dpkg, &["--remove-architecture", "i386"]);
            }
            if let Some(done) = sources {
                let _ = done.rollback();
            }
        };
        if !r.components.is_empty() {
            let (out, applied) = self.add_components(&s, &r.components)?;
            if let Some(o) = out {
                return Ok(o.json());
            }
            sources_applied = applied;
            fresh = true;
        }
        if self.apt.needs_i386(&change, deb.as_deref()) {
            match self.add_i386(&s) {
                Ok((Some(o), _)) => {
                    rollback_pre(&sources_applied, false);
                    return Ok(o.json());
                }
                Ok((None, added)) => i386_added = added,
                Err(e) => {
                    rollback_pre(&sources_applied, false);
                    return Err(e);
                }
            }
        }
        let pre = (|| -> Result<std::result::Result<(Plan, Option<Value>), Outcome>> {
            let takes_away = ["remove", "purge", "autoremove"].contains(&change.op.as_str());
            if !takes_away && change.op != "deb" && !fresh && self.apt.lists_empty() {
                if let Some(o) = self.refresh(&s, "Refreshing package catalog...")? {
                    return Ok(Err(o));
                }
                fresh = true;
            }
            s.progress("check", 0.0, "Checking what will change");
            let mut plan = self.apt.simulate(&change)?;
            if !takes_away && !fresh && plan.missing_candidate() {
                if let Some(o) = self.refresh(&s, "Refreshing package catalog...")? {
                    return Ok(Err(o));
                }
                plan = self.apt.simulate(&change)?;
            }
            plan.check(&change)?;
            self.guard_kernels(&plan, &change, r.kernel_override.as_deref())?;
            s.kernel_override = r.kernel_override.clone();
            let mut set = None;
            if SET_OPS.contains(&change.op.as_str()) {
                s.progress("check", 0.0, "Keeping the old versions for Undo");
                let show = |p: f64, t: &str| s.progress("check", p, t);
                let inst = self.apt.installed()?;
                set = self.apt.prepare_set(&plan, &inst, &change, c.uid, &r.note, &show)?;
            }
            Ok(Ok((plan, set)))
        })();
        let (plan, set) = match pre {
            Ok(Ok(pair)) => pair,
            Ok(Err(o)) => {
                rollback_pre(&sources_applied, i386_added);
                return Ok(o.json());
            }
            Err(e) => {
                rollback_pre(&sources_applied, i386_added);
                return Err(e);
            }
        };
        let new_kernels = kernels::new_kernels(&plan);
        let mut pre_pruned = None;
        if new_kernels > 0 {
            match self.boot_room(&mut s, new_kernels) {
                Ok(p) => pre_pruned = p,
                Err(e) => {
                    set.as_ref().and_then(|v| v["id"].as_str()).map(|id| self.apt.delete_set(id));
                    rollback_pre(&sources_applied, i386_added);
                    return Err(e);
                }
            }
        }
        // Parallel download of the packages (verified against the signed index) before the real run.
        let mut prefetched = None;
        if crate::fetch::OPS.contains(&change.op.as_str()) && !s.cancelled() {
            let game = crate::restore_modes::gamemode_on(&self.cfg);
            if let Some(fs) = crate::fetch::Settings::from(&self.auto_settings(), r.download.as_ref(), game) {
                match self.prefetch(&s, &change, &plan, &fs) {
                    Ok(Some(rep)) if rep.cancelled => {
                        set.as_ref().and_then(|v| v["id"].as_str()).map(|id| self.apt.delete_set(id));
                        rollback_pre(&sources_applied, i386_added);
                        let note = if pre_pruned.is_some() {
                            "cancelled while downloading; the update itself changed nothing (old kernels were removed before, to make room in /boot)"
                        } else {
                            "cancelled while downloading; nothing was changed"
                        };
                        let mut o = s.outcome(None, vec![], note);
                        o.cancelled = true;
                        o.phase = "download".into();
                        o.more.insert("prefetch".into(), rep.json());
                        if let Some(p) = pre_pruned.take() {
                            o.more.insert("pre_prune".into(), p);
                        }
                        return Ok(o.json());
                    }
                    Ok(Some(rep)) => {
                        change.no_download = rep.complete && !rep.verified.is_empty();
                        prefetched = Some(rep.json());
                    }
                    Ok(None) => {}
                    Err(e) => {
                        set.as_ref().and_then(|v| v["id"].as_str()).map(|id| self.apt.delete_set(id));
                        rollback_pre(&sources_applied, i386_added);
                        return Err(with_pre_prune(e, pre_pruned.as_ref()));
                    }
                }
            }
        }
        let (kind, text) = pk::restore_label(&change, &plan, r.note.split(" (from ").next().unwrap_or(""));
        s.label = Some((r.restore_type.clone().or(kind.map(str::to_string)), text, r.restore_skip));
        let dropped = set.as_ref().and_then(|v| v["id"].as_str().map(str::to_string));
        if change.no_download && self.index_moved(&change) {
            // The package lists changed since the download (a refresh in between): apt fetches what
            // it now wants itself instead of failing on --no-download.
            s.output("The package lists changed since the download; apt downloads the rest itself.");
            change.no_download = false;
        }
        let mut fonts = None;
        let mut ran = (|| {
            let installs_fonts = plan.install.iter().chain(&plan.reinstall).chain(&plan.upgrade)
                .chain(&plan.downgrade).any(|p| pk::base(&p.name) == "ttf-mscorefonts-installer");
            if r.mscorefonts_accepted && installs_fonts && !s.cancelled() {
                fonts = corefonts::stage(&s)?;
            }
            if s.cancelled() {
                return Ok(s.nothing_ran());
            }
            self.ask_questions(&s, c, r.debconf && fonts.is_none())?;
            self.execute(&s, &change)
        })();
        if change.no_download && ran.as_ref().is_ok_and(|o| !o.ok && !o.cancelled && !s.job(|j| j.touched).unwrap_or(true)) {
            // apt stopped before dpkg ran (it wanted a file it could not take from the cache).
            s.output("apt needs other files than were downloaded; trying again with apt's own download.");
            change.no_download = false;
            ran = self.execute(&s, &change);
        }
        let mut o = match ran {
            Ok(o) => o,
            Err(e) => {
                // The package manager was not started.
                dropped.map(|id| self.apt.delete_set(&id));
                rollback_pre(&sources_applied, i386_added);
                return Err(with_pre_prune(e, pre_pruned.as_ref()));
            }
        };
        let fonts_staged = fonts.is_some();
        drop(fonts);
        self.finish_set(&s, set, &mut o)?;
        self.after_questions(&s, &plan, &mut o)?;
        if o.ok && !o.cancelled {
            self.fetch_package_data(&s, &plan, &mut o, fonts_staged);
        }
        if let Some(e) = r.expect.as_ref().filter(|_| o.ok) {
            self.expect(&mut o, e);
        }
        if let Some(p) = pre_pruned {
            o.more.insert("pre_prune".into(), p);
        }
        if let Some(p) = prefetched {
            o.more.insert("prefetch".into(), p);
        }
        // After an update that brought a kernel: old ones go (never turns a good update into a failure).
        if o.ok && !o.cancelled && new_kernels > 0 && self.auto_settings()["prune_kernels"] != false {
            let p = self.prune(&mut s, None).unwrap_or_else(|e| json!({"ok": false, "why": e.message}));
            o.more.insert("prune".into(), p);
        }
        drop(staged);
        Ok(o.json())
    }

    // --- parallel download

    /// `apt-get --print-uris` of the real run lists a file again: the index moved since the download.
    fn index_moved(&self, c: &Change) -> bool {
        let Ok(words) = pk::print_uris_command(c) else { return true };
        let w: Vec<&str> = words.iter().map(String::as_str).collect();
        match self.apt.runner.run_io(Tool::AptGet, &w, crate::runner::Io { env: pk::APT_ENV, ..Default::default() }) {
            Ok(o) if o.ok => o.stdout.lines().any(|l| !l.trim().is_empty()),
            _ => true,
        }
    }

    /// `Ok(None)` = nothing fetched here (no network files, or the list did not match the plan: apt
    /// fetches as always). `Err` only when apt's archives lock is busy.
    fn prefetch(&self, s: &Slot<'_>, c: &Change, plan: &Plan, fs: &crate::fetch::Settings) -> Result<Option<crate::fetch::Report>> {
        s.progress("prefetch", 0.0, "Preparing the download");
        let m = match crate::fetch::manifest(&self.cfg, &self.apt.runner, c, plan) {
            Ok(m) if m.items.is_empty() => return Ok(None),
            Ok(m) => m,
            Err(why) => {
                s.output(&format!("Parallel download skipped ({why}); apt downloads the packages itself."));
                return Ok(None);
            }
        };
        let token = s.token.clone();
        let transfer = |t: &str| {
            s.job(|j| j.transfer = Some(t.to_string()));
            s.emit(Event::Transfer { token: &token, data: t });
            let v: Value = serde_json::from_str(t).unwrap_or(Value::Null);
            let (done, total) = (v["done"].as_u64().unwrap_or(0), v["total"].as_u64().unwrap_or(1).max(1));
            let mb = |b: u64| b as f64 / 1e6;
            let text = format!(
                "Downloading {} of {} · {:.1} of {:.1} MB · {:.1} MB/s",
                v["files_done"], v["files_total"], mb(done), mb(total), mb(v["rate"].as_u64().unwrap_or(0))
            );
            s.progress("download", 100.0 * done as f64 / total as f64, &text);
        };
        let output = |l: &str| s.output(l);
        let cancelled = || s.cancelled();
        let hooks = crate::fetch::Hooks { transfer: &transfer, output: &output, cancelled: &cancelled };
        let rep = crate::fetch::prefetch(&self.cfg, &self.apt.runner, &token, &m, fs, &hooks)?;
        if !rep.rejected.is_empty() {
            let who = Caller { sender: String::new(), uid: 0, pid: std::process::id() };
            let log = crate::polkit::AuditLog::new(&self.apt.state);
            let _ = log.write("fetch.rejected", &who, "Run", CHANGE, &json!({"files": rep.rejected}), "checksum does not match the signed index");
        }
        s.progress("verify", 100.0, &format!("{} files checked against the signed index", rep.verified.len()));
        Ok(Some(rep))
    }

    // --- kernels

    fn kernels(&self) -> Kernels {
        Kernels::new(&self.cfg, self.apt.runner.clone())
    }

    fn policy(&self) -> Policy {
        Policy::from_settings(&self.auto_settings())
    }

    /// No plan may remove a package of a protected kernel (B8.4), autoremove included.
    fn guard_kernels(&self, plan: &Plan, c: &Change, override_abi: Option<&str>) -> Result<()> {
        let mut removes: Vec<String> = plan.remove.iter().map(|i| i.name.clone()).collect();
        removes.extend(c.drop.iter().cloned());
        self.kernels().guard(&removes, override_abi)
    }

    /// Room in /boot for the kernels a plan installs (B7): prune first when allowed, else refuse before
    /// anything is downloaded. `Some` = the result of a pre-prune.
    fn boot_room(&self, s: &mut Slot<'_>, new_kernels: usize) -> Result<Option<Value>> {
        let k = self.kernels();
        let Ok(f) = k.facts() else { return Ok(None) };
        let need = kernels::boot_need(&f.kernels, new_kernels);
        let measure = || self.boot_free_override.or(kernels::boot_free(&self.cfg).0);
        let Some(free) = measure() else { return Ok(None) };
        if free >= need {
            return Ok(None);
        }
        let mb = |b: u64| b / (1 << 20);
        let short = |free: u64| {
            let plan = k.plan(self.policy()).value;
            HelperError::new(
                Kind::NoSpace,
                json!({
                    "text": format!("/boot needs {} MB for the new kernel; {} MB free. Remove old kernels first.", mb(need), mb(free)),
                    "kernel_plan": plan,
                })
                .to_string(),
            )
        };
        if self.auto_settings()["prune_kernels"] == false {
            return Err(short(free));
        }
        s.progress("prune", 0.0, "Making room in /boot: removing old kernels");
        let done = self.prune(s, None)?;
        s.again();
        match measure() {
            Some(now) if now >= need => Ok(Some(done)),
            Some(now) => Err(short(now)),
            None => Ok(Some(done)),
        }
    }

    /// Remove old kernels inside the job slot. `expect` = (plan_id, packages, residue) the user saw:
    /// the plan is made again and must be the same.
    fn prune(&self, s: &mut Slot<'_>, expect: Option<(&str, &BTreeSet<String>, bool)>) -> Result<Value> {
        let k = self.kernels();
        let kp = k.plan(self.policy());
        if kp.refused {
            let why = kp.value["refuse"]["text"].as_str().unwrap_or("old kernels cannot be removed now").to_string();
            return Err(HelperError::new(Kind::Refused, why));
        }
        let residue = match expect {
            Some((id, packages, residue)) => {
                let same: BTreeSet<String> = kp.packages.iter().cloned().collect();
                if kp.value["plan_id"].as_str() != Some(id) || &same != packages {
                    return Err(HelperError::new(
                        Kind::PlanChanged,
                        json!({"text": "the kernels changed since you looked", "plan": kp.value}).to_string(),
                    ));
                }
                residue
            }
            None => true,
        };
        let mut list: Vec<String> = kp.packages.clone();
        if residue {
            list.extend(kp.residue.iter().cloned());
        }
        if list.is_empty() {
            return Ok(json!({"ok": true, "removed": [], "freed_live": 0, "boot_freed": 0, "held_by_points": 0}));
        }
        let before = kernels::boot_free(&self.cfg).0;
        let names: Vec<String> = kp.value["kernels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["keep"] == false && r["packages"].as_array().is_some_and(|p| !p.is_empty()))
            .filter_map(|r| r["abi"].as_str().map(str::to_string))
            .collect();
        s.label = Some((None, format!("Remove old kernels: {}", names.join(", ")).chars().take(200).collect(), false));
        s.again();
        let c = Change::new("purge", list.clone(), Accept { remove: list.clone(), downgrade: vec![] });
        let plan = self.plan(s, &c)?;
        if !plan.install.is_empty() || !plan.upgrade.is_empty() || !plan.downgrade.is_empty() {
            return Err(HelperError::failed("removing the old kernels would change other packages too; nothing was removed"));
        }
        s.output(&format!("Removing old kernels: {}", names.join(", ")));
        let o = self.execute(s, &c)?;
        // Afterwards: nothing of the list is left, and the running kernel is still there.
        let inst = self.apt.installed().unwrap_or_default();
        let left: Vec<&String> = kp.packages.iter().filter(|p| inst.contains_key(*p)).collect();
        let running = kp.value["running"].as_str().unwrap_or("");
        let boot_ok = self.cfg.path(&format!("/boot/vmlinuz-{running}")).is_file() || running.is_empty();
        let mut note = String::new();
        if o.ok && (!left.is_empty() || !boot_ok) {
            note = format!(
                "Check the boot files: {}{}",
                if left.is_empty() { String::new() } else { format!("still installed: {} ", left.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")) },
                if boot_ok { "" } else { "the running kernel's image is missing in /boot" }
            );
        }
        let freed: u64 = kp.value["bytes"].as_u64().unwrap_or(0);
        let held: u64 = kp.value["kernels"].as_array().into_iter().flatten().filter_map(|r| r["held_by_points"].as_u64()).sum();
        let boot_freed = match (before, kernels::boot_free(&self.cfg).0) {
            (Some(a), Some(b)) => b.saturating_sub(a),
            _ => 0,
        };
        if o.ok {
            kernels::log_pruned(&self.cfg, &list, freed, expect.is_none());
        }
        let kept: Vec<Value> = kp.value["kernels"].as_array().into_iter().flatten().filter(|r| r["keep"] == true).map(|r| r["abi"].clone()).collect();
        Ok(json!({
            "ok": o.ok, "rc": o.rc, "removed": if o.ok { json!(list) } else { json!([]) }, "kernels": names,
            "freed_live": if o.ok { freed } else { 0 }, "boot_freed": boot_freed, "held_by_points": held, "kept": kept,
            "undo": kp.value["undo"], "note": note, "tail": o.tail[o.tail.len().saturating_sub(20)..],
        }))
    }

    fn prune_kernels(&self, c: &Caller, token: &str, plan_id: &str, packages: &BTreeSet<String>, residue: bool) -> Result<Value> {
        let mut s = self.claim("PruneKernels", token, c.uid, "prune-kernels")?;
        if s.cancelled() {
            return Ok(s.nothing_ran().json());
        }
        let mut v = self.prune(&mut s, Some((plan_id, packages, residue)))?;
        v["op"] = json!("prune-kernels");
        v["phase"] = json!("done");
        v["cancelled"] = json!(false);
        s.progress("done", 100.0, "Finished");
        Ok(v)
    }

    fn get_job(&self, uid: u32) -> Value {
        let jobs = self.jobs();
        let Some(j) = jobs.running.as_ref() else { return json!({}) };
        let transfer = j.transfer.as_deref().and_then(|t| serde_json::from_str::<Value>(t).ok());
        let can_cancel = j.uid == uid || uid == 0;
        json!({
            "token": if can_cancel { j.token.clone() } else { brief(&j.token) }, "can_cancel": can_cancel,
            "op": j.method, "phase": j.phase, "status": can_cancel.then_some(&j.status),
            "percent": j.percent, "started": j.started,
            "transfer": transfer,
        })
    }

    /// Let packages ask the caller while they are set up.
    fn ask_questions(&self, s: &Slot<'_>, c: &Caller, on: bool) -> Result<()> {
        let Some(bus) = self.the_bus().filter(|_| on) else { return Ok(()) };
        let (token, sender_ask, sender_here, b) = (s.token.clone(), c.sender.clone(), c.sender.clone(), bus.clone());
        let ask = move |qid: &str, questions: &str| {
            let text = "A package asks a question: waiting for your answer";
            b.emit(&INFO, Event::Progress { token: &token, phase: "install", percent: 0.0, text });
            b.emit(&INFO, Event::Question {
                destination: (!sender_ask.is_empty()).then_some(sender_ask.as_str()),
                token: &token,
                qid,
                questions,
            });
        };
        let here = move || bus.has_name(&sender_here);
        let dir = self.cfg.path("/run/nfua-install");
        let q = Debconf::start(&dir, &s.token, self.ask_wait, Box::new(ask), Box::new(here))
            .map_err(|e| HelperError::failed(format!("the packages' questions cannot be shown: {e}")))?;
        s.job(|j| j.questions = Some(q));
        Ok(())
    }

    /// A licence that was not accepted is never a finished install: what this job added goes again.
    fn after_questions(&self, s: &Slot<'_>, plan: &Plan, o: &mut Outcome) -> Result<()> {
        let Some(q) = s.job(|j| j.questions.take()).flatten() else { return Ok(()) };
        q.stop();
        let asked = q.asked();
        let list: Vec<Value> = asked
            .iter()
            .map(|a| {
                let answer = if a.kind == "password" { "" } else { a.answer.as_str() };
                json!({"name": a.name, "type": a.kind, "licence": a.licence, "answer": answer, "answered": a.answered})
            })
            .collect();
        o.more.insert("questions".into(), json!(list));
        let declined: Vec<&str> =
            asked.iter().filter(|a| a.licence && a.answer != "true").map(|a| a.name.as_str()).collect();
        if declined.is_empty() {
            return Ok(());
        }
        o.ok = false;
        let cleaned = self.remove_new(s, plan).unwrap_or_default();
        let inst = self.apt.installed().unwrap_or_default();
        let broken: BTreeSet<&str> = plan
            .upgrade
            .iter()
            .chain(&plan.downgrade)
            .map(|i| i.name.as_str())
            .filter(|n| inst.get(*n).is_some_and(|i| i.status != "installed"))
            .collect();
        o.note = format!("The licence was not accepted ({}), so the package could not be set up.", declined.join(", "));
        if !cleaned.is_empty() {
            o.note += &format!(" What this install had added was removed again ({}).", cleaned.join(", "));
        }
        if !broken.is_empty() {
            let list: Vec<&str> = broken.iter().copied().collect();
            o.note += &format!(" Not set up now: {} (install it again and accept, or remove it).", list.join(", "));
        }
        o.more.extend([
            ("declined".to_string(), json!(declined)), ("cleaned".to_string(), json!(cleaned)),
            ("broken".to_string(), json!(broken)),
        ]);
        Ok(())
    }

    /// Remove the packages this job added, and nothing else.
    fn remove_new(&self, s: &Slot<'_>, plan: &Plan) -> Result<Vec<String>> {
        let inst = self.apt.installed()?;
        let new: Vec<String> = plan.install.iter().map(|i| i.name.clone()).filter(|n| inst.contains_key(n)).collect();
        if new.is_empty() {
            return Ok(new);
        }
        let c = Change::new("remove", new.clone(), Accept { remove: new.clone(), downgrade: vec![] });
        self.apt.simulate(&c)?.check(&c)?;
        s.again();
        let o = self.execute(s, &c)?;
        Ok(if o.ok { new } else { vec![] })
    }

    /// Some packages (a font pack from its publisher) only leave a descriptor while they are set up; the
    /// data itself comes from the system's package data downloader. Run it once the install finished,
    /// and rebuild the font cache when fonts arrived. Offline is not an error: the downloader keeps the
    /// request and tries again later.
    fn fetch_package_data(&self, s: &Slot<'_>, plan: &Plan, o: &mut Outcome, staged: bool) {
        if !self.data_downloads {
            return;
        }
        let names = plan.install.iter().chain(&plan.upgrade).chain(&plan.reinstall).map(|i| i.name.as_str());
        let hooks = data_hooks(&self.cfg, names.filter(|n| !staged || pk::base(n) != "ttf-mscorefonts-installer"));
        if hooks.is_empty() || !self.cfg.path(Tool::PackageData.path()).is_file() {
            return;
        }
        let before = font_files(&self.cfg.path(FONT_DIR));
        s.again();
        s.progress("install", 90.0, &format!("Downloading the data {} needs", hooks.join(", ")));
        let started = Instant::now();
        let mut watch = |line: Option<&str>| {
            if let Some(l) = line {
                s.output(l);
            }
            s.cancelled() || started.elapsed() >= Duration::from_secs(900)
        };
        let io = Io { download_job: true, watch: Some(&mut watch), ..Io::default() };
        let ran = self.apt.runner.run_io(Tool::PackageData, &[], io);
        if s.cancelled() {
            o.ok = false;
            o.cancelled = true;
            return;
        }
        let ok = ran.as_ref().is_ok_and(|r| r.ok);
        match &ran {
            Ok(r) => {
                let lines: Vec<&str> = r.stdout.lines().chain(r.stderr.lines()).collect();
                lines.iter().rev().take(20).rev().for_each(|l| s.output(l));
            }
            Err(e) => s.output(e),
        }
        let fonts = font_files(&self.cfg.path(FONT_DIR)).saturating_sub(before);
        let mut cache = None;
        if fonts > 0 && self.cfg.path(Tool::FcCache.path()).is_file() {
            s.progress("install", 95.0, "Updating the font cache");
            cache = Some(self.apt.runner.run(Tool::FcCache, &["-f"]).is_ok_and(|r| r.ok));
        }
        o.more.insert("data_downloads".into(), json!({"packages": hooks, "ok": ok, "fonts": fonts, "font_cache": cache}));
        if !ok {
            let text = format!(
                "The package was set up, but the data it downloads ({}) could not be fetched now; it is tried again later.",
                hooks.join(", ")
            );
            o.note = if o.note.is_empty() { text } else { format!("{} {text}", o.note) };
        }
    }

    /// Files the job had to leave behind (data a package downloads while it is set up).
    fn expect(&self, o: &mut Outcome, e: &Expect) {
        let found = safety::list(&self.cfg.path(&e.folder))
            .iter()
            .filter_map(|p| p.file_name())
            .filter(|n| pk::glob_match(e.glob.as_bytes(), n.as_encoded_bytes()))
            .count() as u64;
        o.more.insert("expect".into(), json!({"folder": e.folder, "found": found, "min": e.min}));
        if found < e.min {
            o.ok = false;
            o.more.insert("expect_failed".into(), json!(true));
            o.note = format!(
                "The package was set up, but its files did not arrive ({found} of at least {} in {}): its download failed.",
                e.min, e.folder
            );
        }
    }

    // --- Undo

    fn set_to_undo(&self, id: &str) -> Result<(Value, Change)> {
        let set = self.apt.read_set(id).ok_or_else(|| HelperError::invalid("no such update set"))?;
        let (files, drop) = self.apt.undo_parts(&set, &self.apt.installed()?)?;
        Ok((set, Change { files, drop, ..Change::new("undo", vec![], Accept::default()) }))
    }

    fn undo(&self, c: &Caller, token: &str, id: &str, accept: Accept) -> Result<Value> {
        let mut s = self.claim("Undo", token, c.uid, "undo")?;
        if s.cancelled() {
            return Ok(s.nothing_ran().json());
        }
        // Again under the slot: packages may have changed while the password was typed.
        let (mut set, mut change) = self.set_to_undo(id)?;
        change.accept = accept;
        if change.files.is_empty() && change.drop.is_empty() {
            return invalid("there is nothing to undo");
        }
        let plan = self.plan(&s, &change)?;
        self.guard_kernels(&plan, &change, None)?;
        let (d, t) = store::local_time(set["time"].as_f64().unwrap_or(0.0) as u64);
        s.label = Some((None, format!("Undo of the update of {d} {}", &t[..5]), false));
        let mut o = self.execute(&s, &change)?;
        o.more.insert("set".into(), json!(id));
        if o.ok {
            set["state"] = json!("undone");
            set["undone"] = json!(store::unix_now_f64());
            self.apt.write_set(&set)?;
        }
        Ok(o.json())
    }

    // --- Clean

    /// Every list must be part of what this helper itself would offer.
    fn check_clean(&self, c: &pk::Clean) -> Result<BTreeMap<String, Installed>> {
        let inst = self.apt.installed()?;
        if !c.kernels.is_empty() {
            let kp = self.kernels().plan(self.policy());
            if kp.refused {
                return invalid(kp.value["refuse"]["text"].as_str().unwrap_or("old kernels cannot be removed now").to_string());
            }
            let may: BTreeSet<&String> = kp.packages.iter().chain(&kp.residue).collect();
            if let Some(k) = c.kernels.iter().find(|k| !may.contains(k)) {
                return invalid(format!("{k} is not an old kernel package here (the running kernel and the kernels kept to start from stay)"));
            }
        }
        Ok(inst)
    }

    fn clean(&self, caller: &Caller, token: &str, c: &pk::Clean) -> Result<Value> {
        let mut s = self.claim("Clean", token, caller.uid, "clean")?;
        if s.cancelled() {
            return Ok(s.nothing_ran().json());
        }
        let inst = self.check_clean(c)?;
        let mut purge = None;
        if !c.kernels.is_empty() {
            // Before anything is deleted: a refused plan leaves everything as it was.
            let p = Change::new("purge", c.kernels.clone(), Accept { remove: c.kernels.clone(), downgrade: vec![] });
            let plan = self.plan(&s, &p)?;
            if !plan.install.is_empty() || !plan.upgrade.is_empty() || !plan.downgrade.is_empty() {
                return Err(HelperError::failed("removing the old kernels would change other packages too; nothing was removed"));
            }
            purge = Some(p);
        }
        let sets: u64 = c.sets.iter().map(|i| self.apt.delete_set(i)).sum();
        let old = self.apt.old_cache(&inst);
        let (known, skipped): (Vec<&String>, Vec<&String>) = c.cache.iter().partition(|f| old.contains_key(*f));
        let cache: u64 = known.iter().filter(|f| self.apt.delete_cached(f)).map(|f| old[f.as_str()]).sum();
        let mut o = Outcome { ok: true, rc: Some(0), phase: "done".into(), op: s.op.clone(), ..Outcome::default() };
        let mut kernel = 0;
        if let Some(p) = purge {
            s.label = Some((None, "Remove old kernels".into(), false));
            o = self.execute(&s, &p)?;
            if o.ok {
                kernel = c.kernels.iter().filter_map(|k| inst.get(k)).map(|i| i.bytes).sum();
            }
        }
        o.more.extend([
            ("freed".to_string(), json!({"kernel": kernel, "cache": cache, "set": sets})),
            ("bytes".to_string(), json!(kernel + cache + sets)), ("skipped_cache".to_string(), json!(skipped)),
        ]);
        Ok(o.json())
    }

    // --- Language

    /// The C library's spelling of a UTF-8 locale it can make.
    fn locale_name(&self, name: &str) -> Result<String> {
        let (plain, modifier) = name.split_once('@').map_or((name, String::new()), |(a, b)| (a, format!("@{b}")));
        let plain = plain.strip_suffix(".UTF-8").or_else(|| plain.strip_suffix(".utf8")).unwrap_or(plain);
        let short = format!("{plain}{modifier}");
        // Some locales are UTF-8 without saying so in their name.
        locale::check_name(&self.cfg, &short).or_else(|e| {
            let list = std::fs::read(self.cfg.path("/usr/share/i18n/SUPPORTED")).unwrap_or_default();
            let plain_word = short.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_' || b == b'@');
            let there = String::from_utf8_lossy(&list).lines().any(|l| l.split_whitespace().eq([short.as_str(), "UTF-8"]));
            if plain_word && there { Ok(short.clone()) } else { Err(e) }
        })
    }

    /// Where a locale is in use. Files that cannot be read count as "in use".
    fn locale_use(&self, name: &str) -> Result<Option<String>> {
        let mut files = vec![self.cfg.path("/etc/default/locale")];
        files.extend(safety::list(&self.cfg.path("/var/lib/AccountsService/users")));
        for f in files {
            let shown = f.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
            let text = read_optional(&f).map_err(|e| HelperError::failed(format!("{shown} could not be read: {e}")))?;
            for (k, v) in text.unwrap_or_default().lines().filter_map(|l| l.trim().split_once('=')) {
                let key = k.trim();
                let counts = key.starts_with("LC_") || ["LANG", "LANGUAGE", "Language", "FormatsLocale"].contains(&key);
                let hit = v.trim().trim_matches('"').split([':', ' ']).any(|x| self.locale_name(x).is_ok_and(|n| n == name));
                if counts && hit {
                    return Ok(Some(format!("{key} in {shown}")));
                }
            }
        }
        Ok(None)
    }

    fn check_language(&self, add: bool, name: &str, packages: &[String]) -> Result<()> {
        if add {
            return Ok(());
        }
        pk::check_critical(packages.iter().map(String::as_str))?;
        if let Some(place) = self.locale_use(name)? {
            return invalid(format!("{name} is in use ({place}); it is never removed"));
        }
        let listed = safety::list(&self.cfg.path("/var/lib/locales/supported.d")).into_iter().any(|f| {
            std::fs::read_to_string(f).is_ok_and(|t| t.lines().any(|l| l.split_whitespace().next() == Some(name)))
        });
        if listed && packages.is_empty() {
            return invalid(format!("{name} comes with a language pack and would come back; remove it with its packages"));
        }
        Ok(())
    }

    fn language(&self, c: &Caller, token: &str, add: bool, name: &str, packages: Vec<String>, accept: Accept) -> Result<Value> {
        let op = if add { "language-add" } else { "language-remove" };
        let mut s = self.claim("Language", token, c.uid, op)?;
        if s.cancelled() {
            return Ok(s.nothing_ran().json());
        }
        self.check_language(add, name, &packages)?;
        let mut o = Outcome { ok: true, rc: Some(0), op: op.into(), phase: "done".into(), ..Outcome::default() };
        if !packages.is_empty() {
            let change = Change::new(if add { "install" } else { "remove" }, packages, accept);
            let plan = self.plan(&s, &change)?;
            self.guard_kernels(&plan, &change, None)?;
            s.label = Some((None, format!("Language: {} {name}", if add { "add" } else { "remove" }), false));
            o = self.execute(&s, &change)?;
        }
        o.more.insert("locale".into(), json!(name));
        if o.ok {
            let (rc, said) = locale::one_at_a_time(&self.cfg, || {
                if add { self.tool(&s, Tool::LocaleGen, &[name]) } else { self.drop_locale(&s, name) }
            })?;
            o.ok = rc == Some(0);
            o.rc = rc;
            o.tail.extend(said);
        }
        s.progress("done", 100.0, if o.ok { "Finished" } else { "It did not work" });
        Ok(o.json())
    }

    fn drop_locale(&self, s: &Slot<'_>, name: &str) -> Result<(Option<i32>, Vec<String>)> {
        let file = self.cfg.path(LOCALE_GEN);
        let fail = |e: std::io::Error| HelperError::failed(format!("{LOCALE_GEN}: {e}"));
        let old = read_optional(&file).map_err(fail)?.unwrap_or_default();
        let new: String = old
            .split_inclusive('\n')
            .map(|l| if l.split_whitespace().next() == Some(name) { format!("# {l}") } else { l.into() })
            .collect();
        if new != old {
            store::write_atomic(&file, new.as_bytes(), 0o644).map_err(fail)?;
        }
        let archive = name.replace(".UTF-8", ".utf8");
        if let Ok(d) = crate::dirfd::Dir::open_below(&self.cfg.root, LOCALES) {
            if d.stat_at(archive.as_ref()).is_ok_and(|st| crate::dirfd::is_dir(&st)) {
                let left = d.remove_tree(archive.as_ref());
                return Ok((Some(i32::from(!left.is_empty())), vec![format!("removed {LOCALES}/{archive}")]));
            }
        }
        self.tool(s, Tool::LocaleDef, &["--delete-from-archive", &archive])
    }

    // --- SetAuto

    fn auto_defaults() -> Value {
        json!({
            "enabled": false, "schedule": "daily", "day": 0, "time": "03:30", "what": "security", "mode": "notify",
            "keep_sets": 3, "parallel_downloads": true, "download_workers": 4, "download_per_host": 4,
            "download_limit_kbps": 0, "download_game_mode": "single", "prune_kernels": true, "keep_nfua": 2,
            "keep_generic": 1, "keep_total": 2,
        })
    }

    fn auto_settings(&self) -> Value {
        let mut v = Self::auto_defaults();
        let saved = std::fs::read(self.cfg.path(AUTO_CONF)).ok().and_then(|t| serde_json::from_slice::<Value>(&t).ok());
        if let Some(Value::Object(m)) = saved {
            for (k, x) in m {
                // One broken value does not take the others with it.
                let one = Map::from_iter([(k.clone(), x.clone())]);
                if check_auto(&v, &one).is_ok() {
                    v[k] = x;
                }
            }
        }
        v
    }

    fn set_auto(&self, change: &Map<String, Value>) -> Result<Value> {
        let _one = self.auto.lock().unwrap_or_else(PoisonError::into_inner);
        let timer = ["/etc/systemd/system", "/usr/lib/systemd/system"]
            .iter()
            .any(|d| self.cfg.path(&format!("{d}/{AUTO_TIMER}")).is_file());
        if !timer {
            return Err(HelperError::failed(format!("the timer {AUTO_TIMER} is not installed")));
        }
        let prev = self.auto_settings();
        let prev_on = prev["enabled"] == true;
        let mut change = change.clone();
        // Kernel pins live in their own file (the pruner reads them).
        if let Some(pins) = change.remove("kernel_pins") {
            let list: Vec<String> = pins
                .as_array()
                .filter(|a| a.len() <= 32)
                .ok_or_else(|| HelperError::invalid("kernel_pins is a list of kernel versions"))?
                .iter()
                .map(|p| p.as_str().filter(|a| a.len() <= 64 && a.bytes().all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))).map(str::to_string))
                .collect::<Option<Vec<String>>>()
                .ok_or_else(|| HelperError::invalid("kernel_pins is a list of kernel versions"))?;
            crate::points::write_json(&self.cfg.path(kernels::PINS), &json!({"pins": list}), 0o644)?;
            if change.is_empty() {
                return Ok(json!({"ok": true, "rc": 0, "op": "auto", "settings": self.auto_settings(), "kernel_pins": list,
                                 "cancelled": false, "phase": "done", "tail": [], "note": ""}));
            }
        }
        let change = &change;
        let now = check_auto(&prev, change)?;
        let on = now["enabled"] == true;
        let (conf, dropin) = (self.cfg.path(AUTO_CONF), self.cfg.path(AUTO_DROPIN));
        for f in [&conf, &dropin] {
            store::ensure_dir(f.parent().unwrap_or(Path::new("/")), 0o755).map_err(|e| HelperError::failed(e.to_string()))?;
        }
        let done = store::apply(&[
            store::Change::write(conf, serde_json::to_string_pretty(&now).unwrap_or_default() + "\n"),
            store::Change::write(dropin, dropin_text(&now)),
        ])?;
        let rc_of = |o: std::result::Result<crate::runner::Output, String>| {
            o.map_or(1, |o| if o.ok { 0 } else { o.code.unwrap_or(1) })
        };
        let reload_rc = rc_of(self.apt.runner.run(Tool::Systemctl, &["daemon-reload"]));
        let (worst, restore_timer) = if reload_rc != 0 {
            // Stop immediately when daemon-reload fails; do not toggle the timer against stale config.
            (reload_rc, false)
        } else {
            let toggle_rc = rc_of(self.apt.runner.run(
                Tool::Systemctl,
                &[if on { "enable" } else { "disable" }, "--now", AUTO_TIMER],
            ));
            (toggle_rc, toggle_rc != 0)
        };
        let mut note = "";
        if worst != 0 {
            note = "the timer could not be changed; the old settings are back";
            let bad = done.rollback();
            let _ = self.apt.runner.run(Tool::Systemctl, &["daemon-reload"]);
            if restore_timer {
                let _ = self.apt.runner.run(
                    Tool::Systemctl,
                    &[if prev_on { "enable" } else { "disable" }, "--now", AUTO_TIMER],
                );
            }
            if !bad.is_empty() {
                return Err(HelperError::failed(format!("the timer could not be changed, and the old settings are not all back: {}", bad.join("; "))));
            }
        }
        Ok(json!({
            "ok": worst == 0, "rc": worst, "op": "auto", "settings": self.auto_settings(), "enabled": on && worst == 0,
            "cancelled": false, "phase": "done", "tail": [], "note": note,
        }))
    }
}

/// Removes the staged package file, whatever happens.
struct Staged(Option<PathBuf>);

impl Drop for Staged {
    fn drop(&mut self) {
        if let Some(f) = &self.0 {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// `now` with `change` on top, every key and value checked.
fn check_auto(now: &Value, change: &Map<String, Value>) -> Result<Value> {
    let mut v = now.clone();
    for (k, x) in change {
        let text = x.as_str().unwrap_or("");
        let within = |lo, hi| x.as_u64().is_some_and(|n| (lo..=hi).contains(&n));
        let ok = match k.as_str() {
            "enabled" => x.is_boolean(),
            "schedule" => ["daily", "weekly"].contains(&text),
            "day" => within(0, 6),
            "what" => ["security", "all"].contains(&text),
            "mode" => ["notify", "install"].contains(&text),
            "keep_sets" => within(1, 20),
            "parallel_downloads" | "prune_kernels" => x.is_boolean(),
            "download_workers" | "download_per_host" => within(1, 8),
            "download_limit_kbps" => within(0, 10_000_000),
            "download_game_mode" => ["single", "pause", "full"].contains(&text),
            "keep_nfua" | "keep_generic" => within(1, 5),
            "keep_total" => within(2, 10),
            "kernel_pins" => x.is_array(),
            "time" => text.len() == 5 && text.split_once(':').is_some_and(|(h, m)| {
                let n = |s: &str, max| s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u32>().is_ok_and(|n| n < max);
                n(h, 24) && n(m, 60)
            }),
            _ => return invalid(format!("unknown setting {:?}", brief(k))),
        };
        if !ok {
            return invalid(format!("the value of {k} is not allowed"));
        }
        v[k] = x.clone();
    }
    Ok(v)
}

fn dropin_text(v: &Value) -> String {
    let day = DAYS.get(v["day"].as_u64().unwrap_or(0) as usize).copied().unwrap_or("Mon");
    let day = if v["schedule"] == "weekly" { format!("{day} ") } else { String::new() };
    format!(
        "# Written by App Installer's helper (Settings > Update); the schedule of automatic updates.\n\
         [Timer]\nOnCalendar=\nOnCalendar={day}*-*-* {}:00\n",
        v["time"].as_str().unwrap_or("03:30")
    )
}

/// The real system, not a test root.
fn cfg_is_live(cfg: &Config) -> bool {
    cfg.root == Path::new("/")
}

/// The packages among `names` that left a data download descriptor.
fn data_hooks<'a>(cfg: &Config, names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let dir = cfg.path(DATA_HOOKS);
    let mut v: Vec<String> = names
        .into_iter()
        .map(pk::base)
        .filter(|n| safety::check_package(n).is_ok() && dir.join(n).is_file())
        .map(str::to_string)
        .collect();
    v.sort();
    v.dedup();
    v
}

/// How many font files lie below `dir` (a few levels deep, links not followed).
fn font_files(dir: &Path) -> u64 {
    fn walk(dir: &Path, depth: u32) -> u64 {
        let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
        rd.flatten()
            .map(|e| match e.file_type() {
                Ok(t) if t.is_dir() && depth < 4 => walk(&e.path(), depth + 1),
                Ok(t) if t.is_file() => {
                    let n = e.file_name().to_string_lossy().to_ascii_lowercase();
                    u64::from([".ttf", ".otf", ".ttc"].iter().any(|x| n.ends_with(x)))
                }
                _ => 0,
            })
            .sum()
    }
    walk(dir, 0)
}

fn check_answers(text: &str) -> Option<Answers> {
    if text.len() > 1 << 20 {
        return None;
    }
    let m: HashMap<String, String> = serde_json::from_str(text).ok()?;
    (m.len() <= 50 && m.values().all(|v| v.len() <= 4096 && !v.contains(['\n', '\r']))).then_some(m)
}

impl Service for Install {
    fn info(&self) -> &'static Info {
        &INFO
    }

    /// A second job answers `Busy` at once; `Cancel` and `Answer` must get through while one runs.
    fn locks_itself(&self) -> bool {
        true
    }

    fn connect(&self, bus: Arc<dyn Bus>) {
        *self.bus.lock().unwrap_or_else(PoisonError::into_inner) = Some(bus);
    }

    fn asking(&self, method: &str, request: &Value, caller: &Caller, open: bool) {
        let Some(token) = request["token"].as_str().filter(|_| JOBS.contains(&method)) else { return };
        let mut jobs = self.jobs();
        if !open {
            let at = jobs.waiting.iter().position(|j| j.token == token && j.uid == caller.uid && j.method == method);
            at.map(|i| jobs.waiting.remove(i));
            return;
        }
        jobs.waiting.push(Job {
            token: token.into(), uid: caller.uid, method: method.into(), cancelled: false, phase: "authorize".into(),
            status: String::new(), percent: 0.0, started: 0.0, transfer: None, touched: false, questions: None,
        });
        drop(jobs);
        self.emit(Event::Progress { token, phase: "authorize", percent: 0.0, text: "Waiting for permission" });
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        // No password for nothing.
        if JOBS.contains(&method) && self.jobs().running.is_some() {
            return busy();
        }
        let text = |v: Value| Reply::Text(v.to_string());
        Ok(match method {
            "GetInfo" => Prepared::new(Access::Probe(None), json!({}), move |_| {
                Ok(text(json!({
                    "version": SERVICE_VERSION, "operations": pk::OPS,
                    "methods": ["Run", "Undo", "Clean", "SetAuto", "Language", "KernelPlan", "PruneKernels", "GetJob"],
                    "busy": self.jobs().running.is_some(), "features": FEATURES,
                })))
            }),
            "GetJob" => Prepared::new(Access::Open, json!({}), move |c| Ok(text(self.get_job(c.uid)))),
            "KernelPlan" => {
                let (raw,): (String,) = args(body)?;
                let v: Value = if raw.trim().is_empty() { json!({}) } else { serde_json::from_str(&raw).map_err(|_| HelperError::invalid("request must be a JSON object"))? };
                let Some(m) = v.as_object() else { return invalid("request must be a JSON object") };
                let mut over = self.auto_settings();
                for (k, x) in m {
                    let ok = match k.as_str() {
                        "keep_nfua" | "keep_generic" => x.as_u64().is_some_and(|n| (1..=5).contains(&n)),
                        "keep_total" => x.as_u64().is_some_and(|n| (2..=10).contains(&n)),
                        "token" => true,
                        _ => false,
                    };
                    if !ok {
                        return invalid(format!("KernelPlan takes keep_nfua, keep_generic, keep_total ({})", brief(k)));
                    }
                    over[k] = x.clone();
                }
                Prepared::new(Access::Open, json!({}), move |_| {
                    self.plan_limit.check("KernelPlan")?;
                    Ok(text(self.kernels().plan(Policy::from_settings(&over)).value))
                })
            }
            "PruneKernels" => {
                let (m, token) = pk::object(&args::<(String,)>(body)?.0, &["plan_id", "packages", "residue"])?;
                let plan_id = m.get("plan_id").and_then(Value::as_str).filter(|i| i.len() == 64 && i.bytes().all(|b| b.is_ascii_hexdigit()));
                let plan_id = plan_id.ok_or_else(|| HelperError::invalid("plan_id is the id of the plan the user saw"))?.to_string();
                let packages: BTreeSet<String> = pk::check_names(m.get("packages"), "packages")?.into_iter().collect();
                if packages.iter().any(|p| !p.starts_with("linux-")) {
                    return invalid("only linux-* packages are removed as old kernels");
                }
                let residue = match m.get("residue") {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    _ => return invalid("residue is true or false"),
                };
                let log = json!({"token": token, "plan_id": plan_id, "packages": packages, "residue": residue});
                Prepared::new(Access::Change(KERNELS), log, move |c| {
                    self.prune_kernels(c, &token, &plan_id, &packages, residue).map(text)
                })
            }
            "Run" => {
                let r = pk::check_request(&args::<(String,)>(body)?.0)?;
                let action = if r.change.op == "refresh" { REFRESH } else { CHANGE };
                let log = json!({
                    "token": r.token, "op": r.change.op, "packages": r.change.packages, "remove": r.change.drop,
                    "accept": {"remove": r.change.accept.remove, "downgrade": r.change.accept.downgrade},
                    "deb": r.deb.as_ref().map(|d| &d.0), "sha256": r.deb.as_ref().map(|d| &d.1),
                    "components": r.components,
                });
                Prepared::new(Access::Change(action), log, move |c| self.run(c, r).map(text))
            }
            "Undo" => {
                let (m, token) = pk::object(&args::<(String,)>(body)?.0, &["set", "accept"])?;
                let id = m.get("set").and_then(Value::as_str).filter(|s| crate::points::is_id(s));
                let id = id.ok_or_else(|| HelperError::invalid("not an update set id"))?.to_string();
                let accept = pk::check_accept(m.get("accept"))?;
                Prepared::new(Access::Change(CHANGE), json!({"token": token, "set": id}), move |c| {
                    self.undo(c, &token, &id, accept).map(text)
                })
            }
            "Clean" => {
                let (token, clean) = pk::check_clean(&args::<(String,)>(body)?.0)?;
                let log = json!({"token": token, "kernels": clean.kernels, "cache": clean.cache.len(), "sets": clean.sets});
                Prepared::new(Access::Change(CHANGE), log, move |c| self.clean(c, &token, &clean).map(text))
            }
            "Language" => {
                let (m, token) = pk::object(&args::<(String,)>(body)?.0, &["op", "locale", "packages", "accept"])?;
                let add = match m.get("op").and_then(Value::as_str) {
                    Some("add") => true,
                    Some("remove") => false,
                    _ => return invalid("a language is added or removed"),
                };
                let name = self.locale_name(m.get("locale").and_then(Value::as_str).unwrap_or(""))?;
                let packages = pk::check_names(m.get("packages"), "packages")?;
                let accept = pk::check_accept(m.get("accept"))?;
                if !add {
                    pk::check_critical(packages.iter().map(String::as_str))?;
                }
                let log = json!({"token": token, "add": add, "locale": name, "packages": packages});
                Prepared::new(Access::Change(CHANGE), log, move |c| {
                    self.language(c, &token, add, &name, packages, accept).map(text)
                })
            }
            "SetAuto" => {
                let (m, _) = pk::object(&args::<(String,)>(body)?.0, &["settings"])?;
                let Some(Value::Object(settings)) = m.get("settings").cloned() else {
                    return invalid("an automatic-updates request holds token and settings only");
                };
                check_auto(&Self::auto_defaults(), &settings)?;
                Prepared::new(Access::Change(AUTO), json!({"settings": settings}), move |_| {
                    self.set_auto(&settings).map(text)
                })
            }
            "Cancel" => {
                let (token,): (String,) = args(body)?;
                Prepared::new(Access::Stop, json!({"token": brief(&token)}), move |c| {
                    Ok(Reply::Bool(self.cancel(&token, c.uid)))
                })
            }
            "Answer" => {
                let (token, qid, answers): (String, String, String) = args(body)?;
                let answers = check_answers(&answers);
                // Only which questions were answered: an answer may be a secret.
                let names: Vec<String> = answers.iter().flatten().map(|a| brief(a.0)).collect();
                let log = json!({"token": brief(&token), "qid": brief(&qid), "questions": names});
                Prepared::new(Access::Stop, log, move |c| {
                    Ok(Reply::Bool(answers.is_some_and(|a| self.answer(&token, &qid, a, c.uid))))
                })
            }
            _ => return Err(not_supported(method)),
        })
    }
}

#[cfg(test)]
#[path = "install_kernel_tests.rs"]
mod kernel_tests;

#[cfg(test)]
#[path = "install_fetch_tests.rs"]
mod fetch_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256_hex;
    use crate::runner::Output;
    use crate::testing::{fail, ok, refusals, snapshot, temp_root, Bench, MockBus, MockRunner, TempRoot};
    use std::sync::atomic::AtomicU32;

    const T: &str = "0123456789abcdef";
    /// The user who runs the tests: files are opened with the caller's rights.
    const ME: &str = ":1.7";

    fn root(tag: &str) -> TempRoot {
        let r = temp_root(tag);
        r.write("/var/lib/apt/lists/x_Packages", "");
        r.write("/proc/sys/kernel/osrelease", "7.0.0-9-generic\n");
        r
    }

    fn file_says(path: &str) -> std::result::Result<Output, String> {
        let name = Path::new(path).file_name().unwrap().to_str().unwrap();
        match pk::cache_name(name) {
            Some((p, v)) => ok(&format!("Package: {p}\nVersion: {v}\nArchitecture: amd64\n")),
            None => ok("Package: local1\nVersion: 1.0\nArchitecture: amd64\n"),
        }
    }

    /// A package manager with `plan` as its simulation; `real` answers the real run.
    fn system(
        plan: &'static str,
        real: impl Fn(&[&str]) -> std::result::Result<Output, String> + Send + Sync + 'static,
    ) -> Arc<MockRunner> {
        MockRunner::new(move |t, a| match (t, a) {
            (Tool::AptGet, ["-s", ..]) => ok(plan),
            (Tool::AptGet, ["--print-uris", ..]) => ok(""),
            (Tool::AptGet, _) => real(a),
            (Tool::DpkgQuery, _) => ok("up1\tamd64\t1.0\tinstalled\t10\nold1\tall\t0.9\tinstalled\t10\nlocal1\tamd64\t1.0\tinstalled\t1\n"),
            (Tool::DpkgDeb, [_, f, ..]) => file_says(f),
            (Tool::AptCache, _) => ok(""),
            (Tool::Systemctl, _) => ok(""),
            _ => fail("not expected"),
        })
    }

    /// Write to the status pipe of a running call, like the package manager does.
    fn say(a: &[&str], text: &str) {
        let fd: i32 = a.iter().find_map(|w| w.strip_prefix("APT::Status-Fd=")).unwrap().parse().unwrap();
        // SAFETY: `fd` is open and the buffer is valid for its length.
        assert_eq!(unsafe { libc::write(fd, text.as_ptr().cast(), text.len()) }, text.len() as isize);
    }

    struct Rig {
        b: Bench,
        svc: Arc<Install>,
        bus: Arc<MockBus>,
        run: Arc<MockRunner>,
    }

    fn rig(r: &TempRoot, run: Arc<MockRunner>) -> Rig {
        let svc = Arc::new(Install::new(r.config(), run.clone()));
        let bus = MockBus::new(true);
        svc.connect(bus.clone());
        Rig { b: Bench::new(&r.config(), svc.clone()), svc, bus, run }
    }

    /// A rig that fetches package data like on the real system (the runner is still the mock).
    fn rig_live(r: &TempRoot, run: Arc<MockRunner>) -> Rig {
        let mut svc = Install::new(r.config(), run.clone());
        svc.data_downloads = true;
        let svc = Arc::new(svc);
        let bus = MockBus::new(true);
        svc.connect(bus.clone());
        Rig { b: Bench::new(&r.config(), svc.clone()), svc, bus, run }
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
        fn kind(&self, method: &str, v: Value) -> String {
            self.go(method, v).unwrap_err().0
        }
        fn real_runs(&self) -> Vec<String> {
            self.run
                .lines()
                .into_iter()
                .filter(|l| l.starts_with("AptGet") && !l.starts_with("AptGet -s") && !l.starts_with("AptGet --print-uris"))
                .collect()
        }
    }

    #[test]
    fn an_update_keeps_the_old_version_and_undo_brings_it_back() {
        let r = root("in-undo");
        r.write("/var/cache/apt/archives/up1_1.0_amd64.deb", "old file");
        r.write("/var/cache/apt/archives/other1_1.0_amd64.deb", "x");
        let updated = Arc::new(AtomicBool::new(false));
        let u = updated.clone();
        let run = MockRunner::new(move |t, a| match (t, a) {
            (Tool::AptGet, ["-s", ..]) if u.load(Ordering::Relaxed) => {
                ok("The following packages will be DOWNGRADED:\n  up1\nInst up1 [2.0] (1.0 x [amd64])\n")
            }
            (Tool::AptGet, ["-s", ..]) => ok("Inst up1 [1.0] (2.0 x [amd64])\n"),
            (Tool::AptGet, ["--print-uris", ..]) => ok(""),
            (Tool::AptGet, _) => {
                say(a, "dlstatus:1:50.5:Getting it\npmstatus:up1:amd64:20:Unpacking\n");
                u.store(true, Ordering::Relaxed);
                ok("Reading\nSetting up up1\n")
            }
            (Tool::DpkgQuery, _) => ok(&format!("up1\tamd64\t{}\tinstalled\t10\n", if u.load(Ordering::Relaxed) { "2.0" } else { "1.0" })),
            (Tool::DpkgDeb, [_, f, ..]) => file_says(f),
            _ => fail("?"),
        });
        let g = rig(&r, run);
        let v = g.go("Run", json!({"op": "update", "packages": ["up1"], "note": "why"})).unwrap();
        assert_eq!((&v["ok"], &v["rc"], &v["phase"]), (&json!(true), &json!(0), &json!("done")));
        let id = v["set"].as_str().unwrap().to_string();
        let dir = format!("/var/lib/nfua-install/rollback/{id}");
        assert_eq!(r.read(&format!("{dir}/up1_1.0_amd64.deb")), "old file");
        assert!(g.real_runs()[0].contains("--no-remove install --only-upgrade up1"));
        let seen = g.bus.seen.lock().unwrap().join("|");
        for part in ["authorize 0", "step download  50.5", "step install up1 20", "output Setting up up1", "done 100"] {
            assert!(seen.contains(part), "{part}: {seen}");
        }
        assert!(g.run.env.lock().unwrap().contains(&"NFUA_RESTORE_DESCRIPTION=why".to_string()));
        assert!(g.b.auth.asked.lock().unwrap().iter().all(|a| a.0 == CHANGE));

        // The downgrade must be accepted, and the kept file must still be the same one.
        assert_eq!(g.kind("Undo", json!({"set": id})), "PlanChanged");
        r.write(&format!("{dir}/up1_1.0_amd64.deb"), "other file");
        assert_eq!(g.kind("Undo", json!({"set": id, "accept": {"downgrade": ["up1"]}})), "Failed");
        r.write(&format!("{dir}/up1_1.0_amd64.deb"), "old file");
        assert_eq!(g.real_runs().len(), 1);
        assert_eq!(g.go("Undo", json!({"set": id, "accept": {"downgrade": ["up1"]}})).unwrap()["ok"], true);
        assert!(g.real_runs()[1].ends_with(&format!("--allow-downgrades install {}", r.path(&dir).join("up1_1.0_amd64.deb").display())));
        assert!(r.read(&format!("{dir}/set.json")).contains("\"undone\""));
        assert_eq!(g.kind("Undo", json!({"set": id})), "Invalid");
        assert_eq!(g.kind("Undo", json!({"set": "../../x"})), "Invalid");
    }

    #[test]
    fn a_package_file_is_installed_only_from_the_checked_copy() {
        let r = root("in-deb");
        r.write("/home/u/local.deb", "package");
        let sha = sha256_hex(b"package");
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let s = seen.clone();
        let g = rig(&r, system("Inst local1 (1.0 x [amd64])\n", move |a| {
            s.lock().unwrap().push(std::fs::read_to_string(a[a.len() - 1]).unwrap());
            ok("")
        }));
        let v = g.go("Run", json!({"op": "deb", "deb": "/home/u/local.deb", "sha256": sha})).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(*seen.lock().unwrap(), ["package"]);
        let run = &g.real_runs()[0];
        assert!(run.ends_with(&format!("/var/lib/nfua-install/staging/{sha}.deb")) && !run.contains("/home/u"));
        assert_eq!(std::fs::read_dir(r.path("/var/lib/nfua-install/staging")).unwrap().count(), 0);
    }

    #[test]
    fn a_changed_linked_or_foreign_package_file_is_refused() {
        let r = root("in-debbad");
        r.write("/home/u/local.deb", "package");
        r.link("/home/u/link.deb", "local.deb");
        r.link("/home/v", "u");
        let g = rig(&r, system("Inst local1 (1.0 x [amd64])\n", |_| ok("")));
        let ask = |path: &str, sha: String| json!({"op": "deb", "deb": path, "sha256": sha});
        let good = sha256_hex(b"package");
        let (kind, why) = g.go("Run", ask("/home/u/local.deb", sha256_hex(b"something else"))).unwrap_err();
        assert!(kind == "Invalid" && why.contains("checksum"), "{why}");
        for p in ["/home/u/link.deb", "/home/v/local.deb"] {
            let (kind, why) = g.go("Run", ask(p, good.clone())).unwrap_err();
            assert!(kind == "Invalid" && why.contains("link"), "{why}");
        }
        assert_eq!(g.kind("Run", ask("/home/u/none.deb", good.clone())), "Invalid");
        // A caller whose rights this helper cannot take on (the tests do not run as root).
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let mut v = ask("/home/u/local.deb", good);
            v["token"] = json!(T);
            // SAFETY: `getuid` has no preconditions.
            let other = if unsafe { libc::getuid() } == 1001 { ":1.5" } else { ":1.6" };
            assert!(g.b.call_as(other, "Run", &(v.to_string(),)).is_err());
        }
        assert!(g.run.lines().is_empty(), "{:?}", g.run.lines());
        assert_eq!(std::fs::read_dir(r.path("/var/lib/nfua-install/staging")).unwrap().count(), 0);
        assert!(g.svc.jobs().running.is_none() && g.svc.jobs().waiting.is_empty());
    }

    #[test]
    fn a_file_that_is_no_package_is_refused() {
        let r = root("in-debno");
        r.write("/home/u/local.deb", "x");
        let g = rig(&r, MockRunner::new(|_, _| fail("not a package")));
        assert_eq!(g.kind("Run", json!({"op": "deb", "deb": "/home/u/local.deb", "sha256": sha256_hex(b"x")})), "Invalid");
        assert!(g.real_runs().is_empty());
    }

    #[test]
    fn nothing_runs_when_the_plan_is_not_what_was_accepted() {
        let r = root("in-plan");
        let g = rig(&r, system("Inst new1 (1 x [all])\nRemv old1 [0.9]\n", |_| ok("")));
        let (kind, text) = g.go("Run", json!({"op": "install", "packages": ["new1"]})).unwrap_err();
        assert_eq!(kind, "PlanChanged");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["unaccepted"]["remove"], json!(["old1"]));
        assert!(g.real_runs().is_empty() && !r.path("/var/lib/nfua-install/rollback").exists());
        let v = g.go("Run", json!({"op": "install", "packages": ["new1"], "accept": {"remove": ["old1"]}})).unwrap();
        assert_eq!(v["ok"], true);
        assert!(!g.real_runs()[0].contains("--no-remove"));
        // A critical package in the plan is refused whatever was accepted.
        let g = rig(&r, system("Remv old1 [1]\nRemv xfwm4 [1]\n", |_| ok("")));
        assert_eq!(g.kind("Run", json!({"op": "remove", "packages": ["old1"]})), "Invalid");
        assert!(g.real_runs().is_empty());
    }

    #[test]
    fn operations_map_to_fixed_commands_and_actions() {
        let r = root("in-ops");
        for (v, end, action) in [
            (json!({"op": "refresh"}), " update", REFRESH),
            (json!({"op": "remove", "packages": ["old1"]}), " remove old1", CHANGE),
            (json!({"op": "purge", "packages": ["old1"]}), " purge old1", CHANGE),
            (json!({"op": "update-all"}), " --no-remove upgrade --with-new-pkgs", CHANGE),
            (json!({"op": "full-upgrade"}), " --no-remove full-upgrade", CHANGE),
            (json!({"op": "reinstall", "packages": ["up1"]}), " install --reinstall up1", CHANGE),
            (json!({"op": "change", "packages": ["new1"], "remove": ["old1"]}), " install new1 old1-", CHANGE),
            (json!({"op": "autoremove"}), " autoremove", CHANGE),
        ] {
            let g = rig(&r, system("", |_| ok("")));
            assert_eq!(g.go("Run", v.clone()).unwrap()["ok"], true, "{v}");
            assert!(g.real_runs()[0].ends_with(end), "{v}: {:?}", g.real_runs());
            assert_eq!(*g.b.auth.asked.lock().unwrap(), [(action.to_string(), true)]);
        }
    }

    #[test]
    fn unverified_fonts_never_reach_debconf_or_dpkg() {
        let r = root("in-fonts");
        let run = system("Inst ttf-mscorefonts-installer (3.8 x [all])\n", |_| panic!("unexpected install"));
        let g = rig(&r, run);
        let mut req = json!({"op":"install", "packages":["other"], "debconf":true, "mscorefonts_accepted":true});
        assert_eq!(g.kind("Run", req.clone()), "Invalid");
        req["packages"] = json!(["ttf-mscorefonts-installer"]);
        assert_eq!(g.kind("Run", req), "Failed");
        let calls = g.run.lines();
        assert!(calls.iter().any(|l| l.starts_with("AptGet -s --no-install-recommends")));
        assert!(calls.iter().any(|l| l.starts_with("Curl ") && l.contains("pilotfiber")));
        assert!(!calls.iter().any(|l| l.starts_with("DebconfSetSelections")));
        assert!(!r.path(&format!("/run/nfua-install/fonts-{T}")).exists());
        assert_eq!(g.svc.get_job(0), json!({}));
    }

    #[test]
    fn cancel_interrupts_download_and_install_and_releases_the_slot() {
        for (status, touched) in [("dlstatus:1:10:x\n", false), ("pmstatus:new1:10:x\n", true)] {
            let r = root("in-cancel");
            let me: Arc<Mutex<Option<Arc<Install>>>> = Arc::default();
            let m = me.clone();
            let g = rig(&r, system("Inst new1 (1 x [all])\n", move |a| {
                let svc = m.lock().unwrap().clone().unwrap();
                say(a, status);
                let want = if touched { "install" } else { "download" };
                while svc.jobs().running.as_ref().unwrap().phase != want {
                    std::thread::sleep(Duration::from_millis(2));
                }
                let uid = svc.jobs().running.as_ref().unwrap().uid;
                assert_eq!(svc.get_job(uid)["can_cancel"], true);
                assert_eq!(svc.get_job(uid + 1)["can_cancel"], false);
                assert!(!svc.cancel(T, uid + 1) && !svc.cancel("other", uid));
                assert!(svc.cancel(T, uid));
                // A second job is refused at once, without a password prompt.
                assert!(svc.claim("Run", "x", 1, "install").is_err());
                ok("line\n")
            }));
            *me.lock().unwrap() = Some(g.svc.clone());
            let v = g.go("Run", json!({"op": "install", "packages": ["new1"]})).unwrap();
            assert_eq!((&v["cancelled"], &v["ok"]), (&json!(true), &json!(false)));
            // No exit code: the program itself was stopped, not only the result marked.
            assert_eq!(v["rc"], Value::Null);
            let sets = std::fs::read_dir(r.path("/var/lib/nfua-install/rollback")).unwrap().count();
            assert_eq!(sets, usize::from(touched));
            assert_eq!(g.svc.get_job(0), json!({}));
            *me.lock().unwrap() = None;
        }
    }

    #[test]
    fn cancelled_at_the_prompt_never_starts_and_the_timer_lock_is_respected() {
        let r = root("in-wait");
        let g = rig(&r, system("", |_| ok("")));
        let c = crate::testing::caller(5);
        g.svc.asking("Run", &json!({"token": T}), &c, true);
        assert!(g.svc.cancel(T, c.uid));
        let v = g.svc.run(&c, Request { token: T.into(), change: Change::refresh(), ..Request::default() }).unwrap();
        assert_eq!((&v["cancelled"], &v["rc"]), (&json!(true), &Value::Null));
        let held = store::lock(&r.path("/var/lib/nfua-install/job.lock"), Duration::ZERO).unwrap().unwrap();
        assert_eq!(g.kind("Run", json!({"op": "refresh"})), "Busy");
        drop(held);
        assert!(g.run.lines().is_empty());
        assert_eq!(g.go("Run", json!({"op": "refresh"})).unwrap()["ok"], true);
    }

    #[test]
    fn a_declined_licence_removes_what_the_job_added() {
        let r = root("in-licence");
        let calls = Arc::new(AtomicU32::new(0));
        let n = calls.clone();
        let path = r.path("/run/nfua-install/q-0123456789abcdef.sock");
        let run = MockRunner::new(move |t, a| match (t, a) {
            (Tool::AptGet, ["-s", "remove", ..]) => ok("Remv local1 [1.0]\n"),
            (Tool::AptGet, ["-s", ..]) => ok("Inst local1 (1.0 x [amd64])\n"),
            (Tool::AptGet, ["--print-uris", ..]) => ok(""),
            (Tool::AptGet, _) if n.fetch_add(1, Ordering::Relaxed) == 0 => {
                assert_eq!(crate::debconf::tests::talk(&path), "0 false");
                ok("")
            }
            (Tool::AptGet, _) => ok(""),
            (Tool::DpkgQuery, _) => ok("local1\tamd64\t1.0\tinstalled\t1\n"),
            _ => fail("?"),
        });
        let g = rig(&r, run);
        // The caller's program is gone, so nobody can answer.
        g.bus.here.store(false, Ordering::Relaxed);
        let v = g.go("Run", json!({"op": "install", "packages": ["local1"], "debconf": true})).unwrap();
        assert_eq!((&v["ok"], &v["declined"], &v["cleaned"]), (&json!(false), &json!(["x/accept-eula"]), &json!(["local1"])));
        assert!(g.real_runs()[1].ends_with(" remove local1"));
        assert!(g.bus.seen.lock().unwrap().iter().any(|l| l.contains("question 1 [{")));
        assert!(g.run.env.lock().unwrap().contains(&"DEBIAN_FRONTEND=passthrough".to_string()));
        assert!(!r.path("/run/nfua-install/q-0123456789abcdef.sock").exists());
        // No job: an answer goes nowhere.
        let done = g.b.call_as(ME, "Answer", &(T, "1", "{}")).unwrap();
        assert_eq!(done.reply, Reply::Bool(false));
        assert!(check_answers(r#"{"a": "b"}"#).is_some() && check_answers(r#"{"a": "b\nc"}"#).is_none() && check_answers("[]").is_none());
    }

    /// What the font package's set-up says through the passthrough frontend: first its licence note
    /// (the whole text), then the yes / no licence question; returns what it reads back.
    fn talk_licence_note_then_question(path: &Path) -> String {
        use std::io::{BufRead, BufReader, Write};
        let s = std::os::unix::net::UnixStream::connect(path).unwrap();
        let (mut out, mut from) = (s.try_clone().unwrap(), BufReader::new(s));
        let note = "msttcorefonts/present-mscorefonts-eula";
        let q = "msttcorefonts/accepted-mscorefonts-eula";
        let long: String = (1..=60).map(|i| format!("{i}. Licence paragraph number {i}, read it.\\n\\n")).collect();
        let lines = [
            "CAPB backup".to_string(),
            "TITLE Configuring fonts".to_string(),
            format!("DATA {note} type note"),
            format!("DATA {note} description EXAMPLE FONTS END-USER LICENSE AGREEMENT"),
            format!("DATA {note} extended_description {long}The end."),
            format!("INPUT critical {note}"),
            "GO".to_string(),
            format!("DATA {q} type boolean"),
            format!("DATA {q} description Do you accept the EULA license terms?"),
            format!("DATA {q} extended_description In order to install this package, you must accept."),
            format!("SET {q} false"),
            format!("INPUT critical {q}"),
            "GO".to_string(),
            format!("GET {q}"),
            "STOP".to_string(),
        ];
        let mut got = String::new();
        let mut last = String::new();
        for l in lines {
            out.write_all(format!("{l}\n").as_bytes()).unwrap();
            last.clear();
            from.read_line(&mut last).unwrap();
            assert!(last.starts_with('0'), "{l}: {last}");
            if l.starts_with("GET") {
                got = last.trim().to_string();
            }
        }
        got
    }

    #[test]
    fn the_font_licence_note_and_question_reach_the_user_and_an_accept_sets_it_up() {
        let r = root("in-eula");
        let path = r.path("/run/nfua-install/q-0123456789abcdef.sock");
        let heard = Arc::new(Mutex::new(String::new()));
        let h = heard.clone();
        let run = MockRunner::new(move |t, a| match (t, a) {
            (Tool::AptGet, ["-s", ..]) => ok("Inst ttf-mscorefonts-installer (3.8 x [all])\n"),
            (Tool::AptGet, ["--print-uris", ..]) => ok(""),
            (Tool::AptGet, _) => {
                *h.lock().unwrap() = talk_licence_note_then_question(&path);
                ok("")
            }
            (Tool::DpkgQuery, _) => ok("ttf-mscorefonts-installer\tall\t3.8\tinstalled\t1\n"),
            _ => fail("?"),
        });
        let g = rig(&r, run);
        let wait_for = |what: &str| {
            let end = Instant::now() + Duration::from_secs(20);
            while !g.bus.seen.lock().unwrap().iter().any(|l| l.contains(what)) {
                assert!(Instant::now() < end, "never saw {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
            g.bus.seen.lock().unwrap().iter().find(|l| l.contains(what)).cloned().unwrap()
        };
        let v = std::thread::scope(|sc| {
            let job = sc.spawn(|| {
                g.go("Run", json!({"op": "install", "packages": ["ttf-mscorefonts-installer"], "debconf": true}))
            });
            // 1: the note carries the whole licence text; it is not a yes / no question.
            let first = wait_for("question 1 [");
            let list: Value = serde_json::from_str(&first[first.find('[').unwrap()..]).unwrap();
            assert_eq!(list[0]["type"], json!("note"));
            assert_eq!(list[0]["licence"], json!(false));
            let ext = list[0]["extended"].as_str().unwrap();
            assert!(ext.starts_with("1. Licence paragraph") && ext.ends_with("The end.") && ext.contains("\n\n60."), "{ext:.80}");
            assert_eq!(g.b.call_as(ME, "Answer", &(T, "1", "{}")).unwrap().reply, Reply::Bool(true));
            // 2: the licence question; the user accepted it.
            let second = wait_for("question 2 [");
            assert!(second.contains("\"licence\":true"), "{second}");
            let yes = r#"{"msttcorefonts/accepted-mscorefonts-eula": "true"}"#;
            assert_eq!(g.b.call_as(ME, "Answer", &(T, "2", yes)).unwrap().reply, Reply::Bool(true));
            job.join().unwrap()
        })
        .unwrap();
        assert_eq!(*heard.lock().unwrap(), "0 true", "the package reads the acceptance back");
        assert_eq!(v["ok"], json!(true), "{v}");
        assert!(v.get("declined").is_none(), "{v}");
        let qs = v["questions"].as_array().unwrap();
        assert_eq!(qs.len(), 2);
        assert_eq!((&qs[1]["answer"], &qs[1]["answered"], &qs[1]["licence"]), (&json!("true"), &json!(true), &json!(true)));
        assert_eq!(qs[0]["answered"], json!(false), "the note keeps its default");
        assert!(!r.path("/run/nfua-install/q-0123456789abcdef.sock").exists());
    }

    #[test]
    fn package_data_is_fetched_after_an_install_only_on_the_real_system() {
        let r = root("in-data");
        r.write("/usr/share/package-data-downloads/local1", "Url: data\n");
        r.write("/usr/lib/update-notifier/package-data-downloader", "");
        r.write("/usr/bin/fc-cache", "");
        let font = r.path("/usr/share/fonts/truetype/pack/a.ttf");
        let calls = Arc::new(AtomicU32::new(0));
        let n = calls.clone();
        let run = MockRunner::new(move |t, a| match (t, a) {
            (Tool::AptGet, ["-s", "remove", ..]) => ok("Remv local1 [1.0]\n"),
            (Tool::AptGet, ["-s", ..]) => ok("Inst local1 (1.0 x [amd64])\n"),
            (Tool::AptGet, _) => ok(""),
            (Tool::DpkgQuery, _) => ok("local1\tamd64\t1.0\tinstalled\t1\n"),
            // The first fetch brings a font, the second finds no network.
            (Tool::PackageData, []) if n.fetch_add(1, Ordering::Relaxed) == 0 => {
                std::fs::create_dir_all(font.parent().unwrap()).unwrap();
                std::fs::write(&font, "").unwrap();
                ok("fetched\n")
            }
            (Tool::PackageData, []) => fail("no network"),
            (Tool::FcCache, ["-f"]) => ok(""),
            _ => fail("?"),
        });
        let install = json!({"op": "install", "packages": ["local1"]});
        // Below a test root the downloader never runs.
        let g = rig(&r, run.clone());
        assert!(!g.svc.data_downloads && !cfg_is_live(&r.config()) && cfg_is_live(&Config::default()));
        let v = g.go("Run", install.clone()).unwrap();
        assert!(v["ok"] == true && v["data_downloads"].is_null());
        assert!(!run.lines().iter().any(|l| l.starts_with("PackageData") || l.starts_with("FcCache")));
        // As on the real system: the data comes, and the font cache is rebuilt.
        let g = rig_live(&r, run.clone());
        let v = g.go("Run", install.clone()).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["data_downloads"], json!({"packages": ["local1"], "ok": true, "fonts": 1, "font_cache": true}));
        assert!(run.lines().iter().any(|l| l == "FcCache -f"));
        // Offline: the install still counts, the note says what is missing, no cache rebuild.
        let before = run.lines().iter().filter(|l| l.starts_with("FcCache")).count();
        let v = g.go("Run", install).unwrap();
        assert_eq!((&v["ok"], &v["data_downloads"]["ok"], &v["data_downloads"]["font_cache"]), (&json!(true), &json!(false), &Value::Null));
        assert!(v["note"].as_str().unwrap().contains("tried again later"));
        assert_eq!(run.lines().iter().filter(|l| l.starts_with("FcCache")).count(), before);
        // Only packages that left a descriptor count; removals never fetch anything.
        assert_eq!(data_hooks(&r.config(), ["local1:amd64", "other", "../local1", "local1"]), vec!["local1".to_string()]);
        let runs = run.lines().iter().filter(|l| l.starts_with("PackageData")).count();
        let v = g.go("Run", json!({"op": "remove", "packages": ["local1"], "accept": {"remove": ["local1"]}})).unwrap();
        assert!(v["ok"] == true && v["data_downloads"].is_null());
        assert_eq!(run.lines().iter().filter(|l| l.starts_with("PackageData")).count(), runs);
    }

    #[test]
    fn components_come_back_when_the_lists_cannot_be_read() {
        let r = root("in-comp");
        let host = include_str!("../../data/distribution.txt").lines().find_map(|l| l.strip_prefix("archive ")).unwrap();
        let text = format!("Types: deb\nURIs: http://{host}/d\nSuites: x\nComponents: main\n");
        let file = "/etc/apt/sources.list.d/own.sources";
        r.write(file, &text);
        let ask = json!({"op": "install", "packages": ["new1"], "components": ["universe"]});
        let g = rig(&r, system("Inst new1 (1 x [all])\n", |_| fail("E: broken")));
        assert_eq!(g.kind("Run", ask.clone()), "Failed");
        assert_eq!(r.read(file), text);
        let g = rig(&r, system("Inst new1 (1 x [all])\n", |_| ok("")));
        assert_eq!(g.go("Run", ask).unwrap()["ok"], true);
        assert_eq!(r.read(file), text.replace("main", "main universe"));
        assert!(g.real_runs()[0].ends_with(" update") && g.real_runs()[1].ends_with(" install new1"));
    }

    #[test]
    fn clean_removes_only_what_it_offers() {
        let r = root("in-clean");
        for f in ["up1_1.0_amd64.deb", "up1_0.5_amd64.deb", "gone1_1_all.deb"] {
            r.write(&format!("/var/cache/apt/archives/{f}"), "1234");
        }
        r.write("/var/lib/nfua-install/rollback/20260101-000000/set.json", "{\"id\": \"20260101-000000\"}");
        let g = rig(&r, system("", |_| ok("")));
        let v = g.go("Clean", json!({"cache": ["up1_1.0_amd64.deb", "gone1_1_all.deb"], "sets": ["20260101-000000"]})).unwrap();
        assert_eq!((&v["freed"]["cache"], &v["skipped_cache"]), (&json!(4), &json!(["up1_1.0_amd64.deb"])));
        assert!(r.path("/var/cache/apt/archives/up1_1.0_amd64.deb").exists() && !r.path("/var/cache/apt/archives/gone1_1_all.deb").exists());
        assert!(!r.path("/var/lib/nfua-install/rollback/20260101-000000").exists());
        assert_eq!(g.kind("Clean", json!({"kernels": ["linux-image-7.0.0-9-generic"]})), "Invalid");
        assert!(g.real_runs().is_empty());
    }

    #[test]
    fn languages_are_added_and_removed_but_never_the_one_in_use() {
        let r = root("in-lang");
        r.write("/usr/share/i18n/SUPPORTED", "de_DE.UTF-8 UTF-8\nuk_UA.UTF-8 UTF-8\nen_AG UTF-8\n");
        r.write("/etc/default/locale", "LANG=uk_UA.UTF-8\n");
        r.write(LOCALE_GEN, "# x\nde_DE.UTF-8 UTF-8\nuk_UA.UTF-8 UTF-8\n");
        let run = MockRunner::new(|t, _| if matches!(t, Tool::LocaleGen | Tool::LocaleDef) { ok("done") } else { fail("?") });
        let g = rig(&r, run);
        assert_eq!(g.go("Language", json!({"op": "add", "locale": "de_DE.utf8"})).unwrap()["locale"], "de_DE.UTF-8");
        assert_eq!(g.go("Language", json!({"op": "add", "locale": "en_AG"})).unwrap()["ok"], true);
        assert_eq!(g.go("Language", json!({"op": "remove", "locale": "de_DE.UTF-8"})).unwrap()["ok"], true);
        assert_eq!(r.read(LOCALE_GEN), "# x\n# de_DE.UTF-8 UTF-8\nuk_UA.UTF-8 UTF-8\n");
        assert_eq!(g.run.lines(), ["LocaleGen de_DE.UTF-8", "LocaleGen en_AG", "LocaleDef --delete-from-archive de_DE.utf8"]);
        for (op, l) in [("remove", "uk_UA.UTF-8"), ("remove", "C.UTF-8"), ("add", "xx_XX"), ("add", "--help"), ("add", "../x"), ("other", "de_DE")] {
            assert_eq!(g.kind("Language", json!({"op": op, "locale": l})), "Invalid", "{op} {l}");
        }
        assert_eq!(g.run.lines().len(), 3);
    }

    #[test]
    fn automatic_updates_write_their_settings_and_switch_the_timer() {
        let r = root("in-auto");
        let g = rig(&r, system("", |_| ok("")));
        let want = json!({"settings": {"enabled": true, "schedule": "weekly", "day": 2, "time": "04:15"}});
        assert_eq!(g.kind("SetAuto", want.clone()), "Failed");
        r.write(&format!("/usr/lib/systemd/system/{AUTO_TIMER}"), "");
        let v = g.go("SetAuto", want).unwrap();
        assert_eq!((&v["ok"], &v["settings"]["keep_sets"]), (&json!(true), &json!(3)));
        assert!(r.read(AUTO_DROPIN).ends_with("OnCalendar=\nOnCalendar=Wed *-*-* 04:15:00\n"));
        assert_eq!(g.run.lines(), ["Systemctl daemon-reload", "Systemctl enable --now nfua-update.timer"]);
        assert_eq!(g.b.auth.asked.lock().unwrap()[0].0, AUTO);
        for s in [json!({"time": "4:15"}), json!({"time": "24:00"}), json!({"time": "04:15\nX=1"}), json!({"day": 7}), json!({"enabled": "yes"}), json!({"x": 1}), json!({"keep_sets": 0})] {
            assert_eq!(g.kind("SetAuto", json!({"settings": s})), "Invalid", "{s}");
        }
        // A timer that cannot be switched: the settings come back.
        let before = snapshot(&r.path("/etc"));
        let g = rig(&r, MockRunner::new(|_, _| fail("no")));
        assert_eq!(g.go("SetAuto", json!({"settings": {"enabled": false}})).unwrap()["ok"], false);
        assert_eq!(before, snapshot(&r.path("/etc")));
    }

    #[test]
    fn info_and_the_method_that_is_not_there() {
        let r = root("in-info");
        let g = rig(&r, system("", |_| ok("")));
        let v = g.b.json("GetInfo", &());
        assert_eq!((&v["busy"], v["operations"].as_array().unwrap().len()), (&json!(false), 11));
        assert!(!v["methods"].to_string().contains("Resolve"));
        assert_eq!(g.kind("InstallResolve", json!({})), "NotSupported");
        assert!(g.b.auth.asked.lock().unwrap().is_empty());
        assert_eq!(status_line("pmstatus:a:i386:12.5:b: c"), Some(("pmstatus", "a:i386", 12.5, "b: c")));
        assert_eq!(status_line("nothing"), None);
    }

    #[test]
    fn refused_callers_change_nothing() {
        for (answer, gate, kind) in refusals() {
            let r = root("in-deny");
            r.write("/home/u/local.deb", "package");
            r.write("/usr/share/i18n/SUPPORTED", "de_DE.UTF-8 UTF-8\n");
            r.write("/var/cache/apt/archives/gone1_1_all.deb", "x");
            r.write(&format!("/usr/lib/systemd/system/{AUTO_TIMER}"), "");
            let run = system("", |_| ok(""));
            let svc = Arc::new(Install::new(r.config(), run.clone()));
            let g = Rig { b: Bench::with(&r.config(), svc.clone(), answer, gate), svc, bus: MockBus::new(true), run };
            for (m, v) in [
                ("Run", json!({"op": "install", "packages": ["new1"]})),
                ("Run", json!({"op": "refresh"})),
                ("Run", json!({"op": "deb", "deb": "/home/u/local.deb", "sha256": sha256_hex(b"package")})),
                ("Clean", json!({"cache": ["gone1_1_all.deb"]})),
                ("Language", json!({"op": "add", "locale": "de_DE"})),
                ("SetAuto", json!({"settings": {"enabled": true}})),
            ] {
                assert_eq!(g.kind(m, v), kind, "{m}");
            }
            assert!(g.run.lines().iter().all(|l| l.starts_with("DpkgQuery")), "{:?}", g.run.lines());
            assert!(g.svc.jobs().waiting.is_empty() && !r.path("/var/lib/nfua-install/staging").exists());
            assert!(r.path("/var/cache/apt/archives/gone1_1_all.deb").exists() && !r.path("/etc").exists());
        }
    }
}
