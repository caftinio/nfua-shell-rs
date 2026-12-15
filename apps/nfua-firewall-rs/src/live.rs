//! App Guard in the window: status, app rules, live connections and blocked attempts.
//!
//! Zero cost while nobody looks: the live view polls once a second only while the Advanced
//! window is mapped, not obscured, on the Live or Blocked node and not paused (`LiveClock`, one
//! `timerfd` in the main `poll(2)` set). Ten seconds after leaving the view the session closes;
//! after that the window makes no wakeups at all. Polls run on one worker thread that keeps its
//! own bus connection, because helperd ties a session to the caller's unique bus name.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::model::{FwClient, ServiceError};

/// Blocked events kept in memory (never on disk).
pub const MAX_EVENTS: usize = 2000;
/// Seconds after leaving the view before the session closes.
pub const CLOSE_AFTER_SECS: u64 = 10;
/// Seconds between restarts of a session that failed (no helper, refused).
pub const RETRY_SECS: u64 = 5;
/// Seconds the Undo bar stays after a change.
pub const UNDO_SECS: u64 = 10;

pub fn mock_live() -> bool {
    crate::model::fw_env("MOCK_LIVE").is_some()
}

// ---------------------------------------------------------------------------
// Data from helperd
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PendingGen {
    pub generation: u64,
    pub previous: u64,
    pub deadline: u64,
}

/// `GetAppGuard`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppGuardStatus {
    pub enabled: bool,
    pub firewall_enabled: bool,
    pub loaded: bool,
    pub kernel: String,
    pub lockdown: String,
    pub hooks: Vec<String>,
    pub generation: u64,
    pub mode: String,
    pub hardened: bool,
    pub attrib: bool,
    pub fail: String,
    pub udp_bytes: bool,
    pub reverse_dns: bool,
    pub alerts: bool,
    pub error: String,
    pub stats: BTreeMap<String, u64>,
    pub pending: Option<PendingGen>,
    pub waiting: Vec<String>,
    pub apps: usize,
}

impl AppGuardStatus {
    /// App rules exist but the kernel does not enforce them.
    pub fn not_enforced(&self) -> bool {
        !self.error.is_empty()
    }
}

/// `ListAppRules`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppRuleRow {
    pub id: String,
    pub name: String,
    pub group: String,
    pub program: String,
    #[serde(rename = "match")]
    pub matcher: String,
    pub action: String,
    pub enabled: bool,
    pub host_rules: bool,
    pub protocol: String,
    pub remote_addresses: Vec<String>,
    pub remote_ports: String,
    pub loopback: bool,
    pub alert: bool,
    pub pin: bool,
    pub display: String,
    pub health: String,
    pub enforced: bool,
    pub app_id: u32,
    pub blocked: u64,
    pub last_ns: u64,
    pub critical: bool,
}

/// One socket of `MonitorPoll`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct LiveConn {
    pub key: String,
    pub cookie: u64,
    pub start: u64,
    pub pid: u32,
    pub uid: u32,
    pub proto: String,
    pub family: u8,
    pub local: String,
    pub lport: u16,
    pub remote: String,
    pub rport: u16,
    pub state: String,
    pub sent: Option<u64>,
    pub recv: Option<u64>,
    pub up_rate: Option<u64>,
    pub down_rate: Option<u64>,
    pub path: String,
    pub comm: String,
    pub deleted: bool,
    pub replaced: bool,
    pub verdict: String,
    pub app_id: u32,
    pub exact: bool,
}

impl LiveConn {
    pub fn is_loopback(&self) -> bool {
        self.remote.starts_with("127.") || self.remote == "::1" || self.local.starts_with("127.") && self.rport == 0
    }

    /// The name the user knows the program by.
    pub fn display(&self) -> String {
        let base = self.path.rsplit('/').next().unwrap_or("");
        let base = if base.is_empty() { self.comm.as_str() } else { base };
        let mut c = base.chars();
        match c.next() {
            Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
            None => format!("pid {}", self.pid),
        }
    }
}

/// One denial of `MonitorPoll`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct BlockedEvent {
    pub ts_ns: u64,
    pub pid: u32,
    pub uid: u32,
    pub app_id: u32,
    pub app: String,
    pub comm: String,
    pub remote: String,
    pub rport: u16,
    pub proto: String,
    pub hook: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppHit {
    pub app_id: u32,
    pub name: String,
    pub blocked: u64,
    pub last_ns: u64,
}

/// What one poll brings.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct MonitorDelta {
    pub seq: u64,
    pub full: bool,
    pub upsert: Vec<LiveConn>,
    pub gone: Vec<String>,
    pub hosts: HashMap<String, String>,
    pub events: Vec<BlockedEvent>,
    pub hits: Vec<AppHit>,
}

// ---------------------------------------------------------------------------
// Demo data (NFUA_FIREWALL_MOCK_LIVE): screenshots and tests without a helper
// ---------------------------------------------------------------------------

pub fn demo_status_json() -> String {
    json!({
        "enabled": true, "firewall_enabled": true, "loaded": true, "kernel": "7.3.8-nfua2",
        "lockdown": "none", "hooks": ["exec_check", "exec", "fork", "sock_create", "connect4", "connect6", "sendmsg4", "sendmsg6"],
        "generation": 41, "mode": "allow", "hardened": true, "fail": "lockdown", "error": "",
        "stats": {"deny_connect": 12, "deny_create": 2}, "apps": 3,
    })
    .to_string()
}

pub fn demo_rules_json() -> String {
    json!([
        {"id": "r1", "name": "App: Telemetry-agent", "group": "App Network Access", "program": "/opt/vendor/telemetry-agent",
         "match": "exe", "action": "deny", "enabled": true, "display": "Telemetry-agent", "health": "ok",
         "enforced": true, "app_id": 11, "blocked": 128, "last_ns": 0},
        {"id": "r2", "name": "App: Browser", "group": "App Network Access", "program": "/usr/lib/browser/browser",
         "match": "exe", "action": "allow", "enabled": true, "display": "Browser", "health": "replaced",
         "enforced": true, "app_id": 12},
        {"id": "r3", "name": "Game: block 27015/udp", "group": "App Network Access", "program": "/opt/game/game",
         "match": "exe+children", "action": "deny", "enabled": true, "host_rules": true, "protocol": "udp",
         "remote_ports": "27015", "display": "Game", "health": "ok", "enforced": true, "app_id": 13, "blocked": 3},
        {"id": "r4", "name": "App: Old-tool", "group": "App Network Access", "program": "/opt/old/tool",
         "match": "exe", "action": "deny", "enabled": true, "display": "Old-tool", "health": "missing", "enforced": false}
    ])
    .to_string()
}

/// A full first poll with a mix of apps, states and verdicts.
pub fn demo_mock_live() -> MonitorDelta {
    let conn = |key: &str, pid: u32, proto: &str, remote: &str, rport: u16, path: &str, verdict: &str, sent: u64| LiveConn {
        key: key.into(),
        cookie: pid as u64 * 7 + rport as u64,
        start: 1000 + pid as u64,
        pid,
        uid: 1000,
        proto: proto.into(),
        family: if remote.contains(':') { 6 } else { 4 },
        local: if remote.contains(':') { "2001:db8::10".into() } else { "198.51.100.10".into() },
        lport: 40000 + (pid % 1000) as u16,
        remote: remote.into(),
        rport,
        state: if proto == "TCP" { "Established".into() } else { "Connected".into() },
        sent: (proto == "TCP").then_some(sent),
        recv: (proto == "TCP").then_some(sent * 9),
        up_rate: (proto == "TCP").then_some(sent / 40),
        down_rate: (proto == "TCP").then_some(sent / 5),
        path: path.into(),
        comm: path.rsplit('/').next().unwrap_or("").chars().take(15).collect(),
        deleted: path.ends_with("old-launcher"),
        replaced: path.ends_with("browser"),
        verdict: verdict.into(),
        app_id: 0,
        exact: true,
    };
    let upsert = vec![
        conn("a1", 4120, "TCP", "93.184.216.34", 443, "/usr/lib/browser/browser", "allow", 48_213),
        conn("a2", 4120, "TCP", "2001:db8::443", 443, "/usr/lib/browser/browser", "allow", 9_120),
        conn("a3", 4120, "UDP", "8.8.8.8", 443, "/usr/lib/browser/browser", "allow", 0),
        conn("a4", 5230, "UDP", "203.0.113.77", 27016, "/opt/game/game", "rules", 0),
        conn("a5", 5230, "TCP", "203.0.113.5", 443, "/opt/game/game", "rules", 2_048),
        conn("a6", 6001, "TCP", "198.51.100.20", 22, "/usr/bin/ssh", "default", 120_000),
        conn("a7", 6402, "TCP", "198.51.100.9", 80, "/opt/old/old-launcher", "default", 640),
    ];
    let hosts: HashMap<String, String> = [
        ("93.184.216.34", "www.example.com"),
        ("2001:db8::443", "cdn.example.net"),
        ("203.0.113.5", "login.game.example"),
        ("8.8.8.8", "dns.google"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    let ev = |pid: u32, app: &str, remote: &str, rport: u16, proto: &str, hook: &str, reason: &str| BlockedEvent {
        ts_ns: 0,
        pid,
        uid: 1000,
        app_id: 11,
        app: app.into(),
        comm: app.rsplit('/').next().unwrap_or("").chars().take(15).collect(),
        remote: remote.into(),
        rport,
        proto: proto.into(),
        hook: hook.into(),
        reason: reason.into(),
    };
    MonitorDelta {
        seq: 1,
        full: true,
        upsert,
        gone: Vec::new(),
        hosts,
        events: vec![
            ev(7001, "/opt/vendor/telemetry-agent", "198.51.100.200", 443, "TCP", "connect", "app"),
            ev(7001, "/opt/vendor/telemetry-agent", "198.51.100.201", 443, "UDP", "send", "app"),
            ev(5230, "/opt/game/game", "203.0.113.9", 27015, "UDP", "send", "rule"),
        ],
        hits: vec![AppHit { app_id: 11, name: "/opt/vendor/telemetry-agent".into(), blocked: 128, last_ns: 0 }],
    }
}

// ---------------------------------------------------------------------------
// The session (one bus connection for its whole life)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiveOpts {
    pub reverse_dns: bool,
    pub include_loopback: bool,
}

pub struct MonitorConn {
    conn: Option<zbus::blocking::Connection>,
    token: String,
    mock_polls: u64,
}

impl MonitorConn {
    pub fn open(client: &FwClient, opts: LiveOpts) -> Result<Self, ServiceError> {
        if mock_live() {
            return Ok(Self { conn: None, token: "mock".into(), mock_polls: 0 });
        }
        let conn = client.open_connection()?;
        let o = json!({"reverse_dns": opts.reverse_dns, "include_loopback": opts.include_loopback});
        let map = crate::model::guard_options(&o);
        let token: String = conn
            .call_method(Some(crate::model::BUS_NAME), crate::model::OBJ_PATH, Some(crate::model::IFACE_NAME), "MonitorOpen", &(map,))
            .map_err(|e| ServiceError::new("Bus", e.to_string()))?
            .body()
            .deserialize()
            .map_err(|e| ServiceError::new("Bus", e.to_string()))?;
        Ok(Self { conn: Some(conn), token, mock_polls: 0 })
    }

    pub fn poll(&mut self, since: u64) -> Result<MonitorDelta, ServiceError> {
        let Some(conn) = self.conn.as_ref() else {
            self.mock_polls += 1;
            if self.mock_polls == 1 || since == 0 {
                return Ok(demo_mock_live());
            }
            return Ok(MonitorDelta { seq: self.mock_polls, ..MonitorDelta::default() });
        };
        let text: String = conn
            .call_method(
                Some(crate::model::BUS_NAME),
                crate::model::OBJ_PATH,
                Some(crate::model::IFACE_NAME),
                "MonitorPoll",
                &(self.token.as_str(), since),
            )
            .map_err(|e| ServiceError::new("Bus", e.to_string()))?
            .body()
            .deserialize()
            .map_err(|e| ServiceError::new("Bus", e.to_string()))?;
        serde_json::from_str(&text).map_err(|e| ServiceError::new("Failed", e.to_string()))
    }

    pub fn close(self) {
        if let Some(conn) = self.conn.as_ref() {
            let _ = conn.call_method(
                Some(crate::model::BUS_NAME),
                crate::model::OBJ_PATH,
                Some(crate::model::IFACE_NAME),
                "MonitorClose",
                &(self.token.as_str(),),
            );
        }
    }
}

/// What the worker reports back.
#[derive(Debug)]
pub enum LiveMsg {
    Delta(MonitorDelta),
    Failed(String),
    Closed,
}

/// What a worker reply did to the window state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveOutcome {
    /// From a session that is no longer the open one: dropped untouched.
    Stale,
    Applied,
    Failed,
    Closed,
}

/// What a finished change does to the Undo bar. Applied only once the helper accepted the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndoBar {
    Keep,
    /// The change can be undone: show the bar with the change's title.
    Show,
    /// The change was the undo itself.
    Clear,
}

enum Cmd {
    Poll(u64),
    Close,
}

/// One worker thread per open session. Open, every poll and close go over the one bus
/// connection the thread owns, so helperd sees the same unique sender for the whole session.
pub struct MonitorWorker {
    tx: Sender<Cmd>,
    busy: bool,
    /// Tags every reply of this worker; replies of older workers are dropped.
    pub session: u64,
}

impl MonitorWorker {
    pub fn start(client: FwClient, opts: LiveOpts, session: u64, report: Box<dyn Fn(LiveMsg) + Send>) -> Self {
        let (tx, rx): (Sender<Cmd>, Receiver<Cmd>) = channel();
        thread::spawn(move || {
            let mut session = match MonitorConn::open(&client, opts) {
                Ok(s) => s,
                Err(e) => {
                    report(LiveMsg::Failed(e.message));
                    return;
                }
            };
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    Cmd::Poll(since) => match session.poll(since) {
                        Ok(d) => report(LiveMsg::Delta(d)),
                        Err(e) => {
                            report(LiveMsg::Failed(e.message));
                            return;
                        }
                    },
                    Cmd::Close => break,
                }
            }
            session.close();
            report(LiveMsg::Closed);
        });
        Self { tx, busy: false, session }
    }

    /// Ask for the next delta unless one is still on its way.
    pub fn poll(&mut self, since: u64) -> bool {
        if self.busy {
            return false;
        }
        self.busy = self.tx.send(Cmd::Poll(since)).is_ok();
        self.busy
    }

    pub fn done(&mut self) {
        self.busy = false;
    }

    pub fn close(self) {
        let _ = self.tx.send(Cmd::Close);
    }
}

// ---------------------------------------------------------------------------
// The timer: armed only while the live view is really on screen
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockMode {
    Off,
    /// 1 Hz polls.
    Live,
    /// One shot: close the session.
    Closing,
}

pub struct LiveClock {
    fd: i32,
    pub mode: ClockMode,
}

impl LiveClock {
    pub fn new() -> Self {
        // SAFETY: plain syscall; a failure leaves fd = -1 and the clock inert.
        let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC) };
        Self { fd, mode: ClockMode::Off }
    }

    pub fn fd(&self) -> Option<i32> {
        (self.fd >= 0 && self.mode != ClockMode::Off).then_some(self.fd)
    }

    fn arm(&mut self, first_ms: u64, interval_ms: u64) {
        if self.fd < 0 {
            return;
        }
        let ts = |ms: u64| libc::timespec { tv_sec: (ms / 1000) as libc::time_t, tv_nsec: ((ms % 1000) * 1_000_000) as libc::c_long };
        let spec = libc::itimerspec { it_interval: ts(interval_ms), it_value: ts(first_ms) };
        // SAFETY: valid timerfd and spec.
        unsafe { libc::timerfd_settime(self.fd, 0, &spec, std::ptr::null_mut()) };
    }

    /// Go to `mode`; re-arming the same mode keeps the running period.
    pub fn set(&mut self, mode: ClockMode) {
        if mode == self.mode {
            return;
        }
        self.mode = mode;
        match mode {
            ClockMode::Off => self.arm(0, 0),
            ClockMode::Live => self.arm(1000, 1000),
            ClockMode::Closing => self.arm(CLOSE_AFTER_SECS * 1000, 0),
        }
    }

    /// Consume expirations; true when the timer fired.
    pub fn fired(&mut self) -> bool {
        if self.fd < 0 {
            return false;
        }
        let mut n: u64 = 0;
        // SAFETY: reading 8 bytes from a non-blocking timerfd.
        let r = unsafe { libc::read(self.fd, (&mut n as *mut u64).cast(), 8) };
        r == 8 && n > 0
    }
}

impl Drop for LiveClock {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: closing our own fd once.
            unsafe { libc::close(self.fd) };
        }
    }
}

impl Default for LiveClock {
    fn default() -> Self {
        Self::new()
    }
}

/// The 1 Hz repaint of the countdown bars on a guard view the live clock does not tick for
/// (App Network Access, or Live while paused).
pub fn wanted_countdown(viewable: bool, guard_node: bool, countdown: bool, live_clock: ClockMode) -> bool {
    viewable && guard_node && countdown && live_clock != ClockMode::Live
}

/// What the clock should do for the current window state.
pub fn wanted_clock(mapped: bool, obscured: bool, live_node: bool, paused: bool, session_open: bool) -> ClockMode {
    if mapped && !obscured && live_node && !paused {
        ClockMode::Live
    } else if session_open {
        ClockMode::Closing
    } else {
        ClockMode::Off
    }
}

// ---------------------------------------------------------------------------
// The state the views draw
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveFilter {
    All,
    Allowed,
    Blocked,
    Tcp,
    Udp,
    Mine,
}

/// One row of the live table: an app (grouped mode) or a connection.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveLine {
    App(LiveApp),
    Conn(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveApp {
    pub path: String,
    pub name: String,
    pub count: usize,
    pub sent: u64,
    pub recv: u64,
    pub up: u64,
    pub down: u64,
    pub verdict: String,
    pub expanded: bool,
    pub deleted: bool,
    pub replaced: bool,
}

pub struct LiveState {
    pub status: AppGuardStatus,
    pub rules: Vec<AppRuleRow>,
    pub conns: BTreeMap<String, LiveConn>,
    pub hosts: HashMap<String, String>,
    pub events: VecDeque<BlockedEvent>,
    pub hits: BTreeMap<u32, AppHit>,
    pub seq: u64,
    pub paused: bool,
    pub group_by_app: bool,
    pub filter: LiveFilter,
    pub hide_loopback: bool,
    pub search: String,
    pub expanded: std::collections::HashSet<String>,
    pub error: Option<String>,
    pub my_uid: u32,
    /// A change that can be undone for 10 s, and a risky one waiting for confirmation.
    pub undo_bar: Option<(String, std::time::Instant)>,
    /// A failed session is not reopened before this.
    pub retry_after: Option<std::time::Instant>,
    /// Sequence of the newest `GetAppGuard` read applied (older replies arriving late are dropped).
    pub guard_read_seq: u64,
}

impl Default for LiveState {
    fn default() -> Self {
        Self {
            status: AppGuardStatus::default(),
            rules: Vec::new(),
            conns: BTreeMap::new(),
            hosts: HashMap::new(),
            events: VecDeque::new(),
            hits: BTreeMap::new(),
            seq: 0,
            paused: false,
            group_by_app: true,
            filter: LiveFilter::All,
            hide_loopback: true,
            search: String::new(),
            expanded: Default::default(),
            error: None,
            // SAFETY: getuid cannot fail.
            my_uid: unsafe { libc::getuid() },
            undo_bar: None,
            retry_after: None,
            guard_read_seq: 0,
        }
    }
}

impl LiveState {
    pub fn apply(&mut self, d: MonitorDelta) {
        if d.full {
            self.conns.clear();
        }
        for k in &d.gone {
            self.conns.remove(k);
        }
        for c in d.upsert {
            self.conns.insert(c.key.clone(), c);
        }
        self.hosts.extend(d.hosts);
        for e in d.events {
            if self.events.len() >= MAX_EVENTS {
                self.events.pop_back();
            }
            self.events.push_front(e);
        }
        for h in d.hits {
            self.hits.insert(h.app_id, h);
        }
        self.seq = d.seq;
        self.error = None;
    }

    pub fn reset_session(&mut self) {
        self.seq = 0;
    }

    /// A reply of the worker tagged `from`, while `current` is the open session (if any).
    pub fn take_reply(&mut self, current: Option<u64>, from: u64, msg: LiveMsg) -> LiveOutcome {
        if current != Some(from) {
            return LiveOutcome::Stale;
        }
        match msg {
            LiveMsg::Delta(d) => {
                self.apply(d);
                self.retry_after = None;
                LiveOutcome::Applied
            }
            LiveMsg::Failed(e) => {
                self.error = Some(e);
                self.retry_after = Some(std::time::Instant::now() + std::time::Duration::from_secs(RETRY_SECS));
                LiveOutcome::Failed
            }
            LiveMsg::Closed => LiveOutcome::Closed,
        }
    }

    /// True when the status read numbered `seq` is newer than the last one applied.
    pub fn accept_guard_read(&mut self, seq: u64) -> bool {
        if seq < self.guard_read_seq {
            return false;
        }
        self.guard_read_seq = seq;
        true
    }

    /// The helper answered a change: the Undo bar follows only an accepted change.
    pub fn settle_undo(&mut self, effect: UndoBar, title: &str, accepted: bool) {
        if !accepted {
            return;
        }
        match effect {
            UndoBar::Keep => {}
            UndoBar::Show => self.undo_bar = Some((title.to_string(), std::time::Instant::now())),
            UndoBar::Clear => self.undo_bar = None,
        }
    }

    /// The Undo bar while it is still offered.
    pub fn undo_visible(&self) -> bool {
        self.undo_bar.as_ref().is_some_and(|(_, at)| at.elapsed().as_secs() < UNDO_SECS)
    }

    /// A bar with a countdown is on screen (confirm-or-revert or Undo).
    pub fn has_countdown(&self) -> bool {
        self.status.pending.is_some() || self.undo_visible()
    }

    fn passes(&self, c: &LiveConn) -> bool {
        if self.hide_loopback && c.is_loopback() {
            return false;
        }
        let ok = match self.filter {
            LiveFilter::All => true,
            LiveFilter::Allowed => c.verdict == "allow",
            LiveFilter::Blocked => c.verdict == "block",
            LiveFilter::Tcp => c.proto == "TCP",
            LiveFilter::Udp => c.proto == "UDP",
            LiveFilter::Mine => c.uid == self.my_uid,
        };
        if !ok {
            return false;
        }
        let q = self.search.trim().to_lowercase();
        q.is_empty()
            || c.path.to_lowercase().contains(&q)
            || c.comm.to_lowercase().contains(&q)
            || c.remote.contains(&q)
            || self.hosts.get(&c.remote).is_some_and(|h| h.to_lowercase().contains(&q))
            || c.pid.to_string() == q
    }

    /// The rows to show, sorted by `col` of the live columns.
    pub fn lines(&self, col: usize, asc: bool) -> Vec<LiveLine> {
        let mut conns: Vec<&LiveConn> = self.conns.values().filter(|c| self.passes(c)).collect();
        conns.sort_by(|a, b| {
            let o = live_cmp(a, b, col, &self.hosts);
            if asc { o } else { o.reverse() }
        });
        if !self.group_by_app {
            return conns.into_iter().map(|c| LiveLine::Conn(c.key.clone())).collect();
        }
        let mut order: Vec<String> = Vec::new();
        let mut apps: HashMap<String, (LiveApp, Vec<String>)> = HashMap::new();
        for c in conns {
            let key = if c.path.is_empty() { format!("pid:{}", c.pid) } else { c.path.clone() };
            let e = apps.entry(key.clone()).or_insert_with(|| {
                order.push(key.clone());
                (
                    LiveApp {
                        path: c.path.clone(),
                        name: c.display(),
                        verdict: c.verdict.clone(),
                        expanded: self.expanded.contains(&key),
                        ..LiveApp::default()
                    },
                    Vec::new(),
                )
            });
            e.0.count += 1;
            e.0.sent += c.sent.unwrap_or(0);
            e.0.recv += c.recv.unwrap_or(0);
            e.0.up += c.up_rate.unwrap_or(0);
            e.0.down += c.down_rate.unwrap_or(0);
            e.0.deleted |= c.deleted;
            e.0.replaced |= c.replaced;
            e.1.push(c.key.clone());
        }
        let mut out = Vec::new();
        for k in order {
            let (app, keys) = apps.remove(&k).unwrap_or_default();
            let expanded = app.expanded;
            out.push(LiveLine::App(app));
            if expanded {
                out.extend(keys.into_iter().map(LiveLine::Conn));
            }
        }
        out
    }

    /// The one-click verdict a program has now (from the rule list): allow, block or default.
    pub fn verdict_of(&self, program: &str) -> &'static str {
        match self.rules.iter().find(|r| r.program == program && !r.host_rules && r.group == "App Network Access") {
            Some(r) if r.action == "allow" => "allow",
            Some(_) => "block",
            None => "default",
        }
    }

    pub fn user_name(uid: u32) -> String {
        static NAMES: std::sync::OnceLock<HashMap<u32, String>> = std::sync::OnceLock::new();
        let names = NAMES.get_or_init(|| {
            std::fs::read_to_string("/etc/passwd")
                .unwrap_or_default()
                .lines()
                .filter_map(|l| {
                    let f: Vec<&str> = l.split(':').collect();
                    Some((f.get(2)?.parse().ok()?, f.first()?.to_string()))
                })
                .collect()
        });
        names.get(&uid).cloned().unwrap_or_else(|| uid.to_string())
    }
}

fn live_cmp(a: &LiveConn, b: &LiveConn, col: usize, hosts: &HashMap<String, String>) -> std::cmp::Ordering {
    let host = |c: &LiveConn| hosts.get(&c.remote).cloned().unwrap_or_default();
    match col {
        1 => a.verdict.cmp(&b.verdict),
        2 => a.pid.cmp(&b.pid),
        3 => a.uid.cmp(&b.uid),
        4 => a.proto.cmp(&b.proto),
        5 => a.local.cmp(&b.local).then(a.lport.cmp(&b.lport)),
        6 => a.remote.cmp(&b.remote),
        7 => host(a).cmp(&host(b)),
        8 => a.rport.cmp(&b.rport),
        9 => a.state.cmp(&b.state),
        10 => a.sent.cmp(&b.sent),
        11 => a.recv.cmp(&b.recv),
        12 => a.up_rate.cmp(&b.up_rate),
        13 => a.down_rate.cmp(&b.down_rate),
        14 => a.path.cmp(&b.path),
        _ => a.display().to_lowercase().cmp(&b.display().to_lowercase()).then(a.pid.cmp(&b.pid)),
    }
    .then_with(|| a.key.cmp(&b.key))
}

/// Bytes as the table shows them (`—` when unknown).
pub fn bytes_text(v: Option<u64>) -> String {
    match v {
        None => "\u{2014}".into(),
        Some(b) if b < 1024 => format!("{b} B"),
        Some(b) if b < 1024 * 1024 => format!("{:.1} KB", b as f64 / 1024.0),
        Some(b) if b < 1024 * 1024 * 1024 => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
        Some(b) => format!("{:.2} GB", b as f64 / (1024.0 * 1024.0 * 1024.0)),
    }
}

/// A monotonic kernel time (ns) as local wall-clock `HH:MM:SS`.
pub fn mono_to_clock(ts_ns: u64) -> String {
    if ts_ns == 0 {
        return "\u{2014}".into();
    }
    // SAFETY: valid out-parameters.
    let (mono, wall) = unsafe {
        let mut m: libc::timespec = std::mem::zeroed();
        let mut w: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut m);
        libc::clock_gettime(libc::CLOCK_REALTIME, &mut w);
        (m.tv_sec as i64 * 1_000_000_000 + m.tv_nsec as i64, w.tv_sec as i64)
    };
    let ago = (mono - ts_ns as i64).max(0) / 1_000_000_000;
    let t = (wall - ago) as libc::time_t;
    // SAFETY: localtime_r with valid pointers.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

/// Text from the helper (paths, process and host names) as it may be shown: control and
/// bidirectional-override characters become `?`, so a crafted name cannot break lines or
/// reorder what a dialog says.
pub fn printable(s: &str) -> String {
    s.chars()
        .map(|c| {
            let bidi = matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            if c.is_control() || bidi { '?' } else { c }
        })
        .collect()
}

/// A path `nfua-explorer --select` may be given: absolute, so it is never read as an option.
pub fn selectable_path(p: &str) -> bool {
    p.starts_with('/') && !p.chars().any(char::is_control)
}

/// Parse helper replies (bad JSON reads as empty: the window shows the error line instead).
pub fn parse_status(text: &str) -> AppGuardStatus {
    serde_json::from_str(text).unwrap_or_default()
}

pub fn parse_rules(text: &str) -> Vec<AppRuleRow> {
    serde_json::from_str::<Vec<AppRuleRow>>(text).unwrap_or_default()
}

/// `IdentifyProgram` warnings for the confirmation text.
pub fn identify_warnings(v: &Value, uk: bool) -> (Option<String>, Option<String>) {
    let lang = if uk { "uk" } else { "en" };
    let s = |k: &str| v[k][lang].as_str().map(str::to_string);
    (s("critical"), s("interpreter"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deltas_merge_and_keep_keys() {
        let mut st = LiveState::default();
        st.apply(demo_mock_live());
        assert_eq!(st.conns.len(), 7);
        assert_eq!(st.events.len(), 3);
        let d = MonitorDelta {
            seq: 2,
            full: false,
            gone: vec!["a7".into()],
            upsert: vec![LiveConn { key: "a8".into(), pid: 9, proto: "TCP".into(), remote: "1.1.1.1".into(), ..Default::default() }],
            ..Default::default()
        };
        st.apply(d);
        assert!(!st.conns.contains_key("a7"));
        assert!(st.conns.contains_key("a8"));
        assert_eq!(st.seq, 2);
        // A full reply replaces everything.
        st.apply(MonitorDelta { seq: 3, full: true, ..Default::default() });
        assert!(st.conns.is_empty());
    }

    #[test]
    fn grouping_filters_and_search() {
        let mut st = LiveState::default();
        st.apply(demo_mock_live());
        let lines = st.lines(0, true);
        let apps: Vec<_> = lines.iter().filter_map(|l| if let LiveLine::App(a) = l { Some(a.name.clone()) } else { None }).collect();
        assert_eq!(apps.len(), 4);
        assert!(lines.iter().all(|l| matches!(l, LiveLine::App(_))));
        st.expanded.insert("/usr/lib/browser/browser".into());
        assert_eq!(st.lines(0, true).len(), 4 + 3);
        st.group_by_app = false;
        st.filter = LiveFilter::Udp;
        assert_eq!(st.lines(0, true).len(), 2);
        st.filter = LiveFilter::All;
        st.search = "game.example".into();
        assert_eq!(st.lines(0, true).len(), 1);
        st.search.clear();
        // Sorting by remote port, descending.
        let l = st.lines(8, false);
        let first = match &l[0] { LiveLine::Conn(k) => st.conns[k].rport, _ => 0 };
        assert_eq!(first, 27016);
    }

    #[test]
    fn events_are_capped() {
        let mut st = LiveState::default();
        for i in 0..(MAX_EVENTS + 50) {
            st.apply(MonitorDelta { events: vec![BlockedEvent { pid: i as u32, ..Default::default() }], ..Default::default() });
        }
        assert_eq!(st.events.len(), MAX_EVENTS);
        assert_eq!(st.events.front().unwrap().pid as usize, MAX_EVENTS + 49);
    }

    #[test]
    fn clock_runs_only_while_watched() {
        assert_eq!(wanted_clock(true, false, true, false, true), ClockMode::Live);
        assert_eq!(wanted_clock(true, false, true, false, false), ClockMode::Live);
        assert_eq!(wanted_clock(false, false, true, false, true), ClockMode::Closing);
        assert_eq!(wanted_clock(true, true, true, false, true), ClockMode::Closing);
        assert_eq!(wanted_clock(true, false, false, false, true), ClockMode::Closing);
        assert_eq!(wanted_clock(true, false, true, true, true), ClockMode::Closing);
        assert_eq!(wanted_clock(false, false, false, false, false), ClockMode::Off);
        let mut c = LiveClock::new();
        assert!(c.fd().is_none());
        c.set(ClockMode::Live);
        assert!(c.fd().is_some());
        assert!(!c.fired());
        c.set(ClockMode::Off);
        assert!(c.fd().is_none());
    }

    #[test]
    fn replies_of_an_old_session_are_dropped() {
        let mut st = LiveState::default();
        // Session 2 is open; session 1's late failure must not touch it.
        assert_eq!(st.take_reply(Some(2), 1, LiveMsg::Failed("old".into())), LiveOutcome::Stale);
        assert!(st.error.is_none() && st.retry_after.is_none());
        // Nor may its late delta fill the new session.
        assert_eq!(st.take_reply(Some(2), 1, LiveMsg::Delta(demo_mock_live())), LiveOutcome::Stale);
        assert!(st.conns.is_empty() && st.seq == 0);
        // With no session open everything is stale.
        assert_eq!(st.take_reply(None, 2, LiveMsg::Failed("x".into())), LiveOutcome::Stale);
        // The open session's replies land.
        assert_eq!(st.take_reply(Some(2), 2, LiveMsg::Delta(demo_mock_live())), LiveOutcome::Applied);
        assert_eq!(st.conns.len(), 7);
        assert_eq!(st.take_reply(Some(2), 2, LiveMsg::Failed("gone".into())), LiveOutcome::Failed);
        assert_eq!(st.error.as_deref(), Some("gone"));
        assert!(st.retry_after.is_some());
    }

    #[test]
    fn late_status_reads_do_not_overwrite_newer_ones() {
        let mut st = LiveState::default();
        assert!(st.accept_guard_read(1));
        assert!(st.accept_guard_read(3));
        assert!(!st.accept_guard_read(2));
        assert!(st.accept_guard_read(3));
    }

    #[test]
    fn undo_bar_only_after_the_helper_accepted() {
        let mut st = LiveState::default();
        // Refused (agent gate, polkit, helper error): no bar.
        st.settle_undo(UndoBar::Show, "Blocked Game", false);
        assert!(st.undo_bar.is_none() && !st.undo_visible());
        st.settle_undo(UndoBar::Show, "Blocked Game", true);
        assert_eq!(st.undo_bar.as_ref().map(|b| b.0.as_str()), Some("Blocked Game"));
        assert!(st.undo_visible() && st.has_countdown());
        // A refused undo leaves the bar; an accepted one removes it.
        st.settle_undo(UndoBar::Clear, "Undo", false);
        assert!(st.undo_bar.is_some());
        st.settle_undo(UndoBar::Keep, "Options", true);
        assert!(st.undo_bar.is_some());
        st.settle_undo(UndoBar::Clear, "Undo", true);
        assert!(st.undo_bar.is_none());
        // An old bar stops counting down.
        st.undo_bar = Some(("x".into(), std::time::Instant::now() - std::time::Duration::from_secs(UNDO_SECS + 1)));
        assert!(!st.undo_visible() && !st.has_countdown());
        st.status.pending = Some(PendingGen { generation: 2, previous: 1, deadline: 0 });
        assert!(st.has_countdown());
    }

    #[test]
    fn countdown_ticks_where_the_live_clock_does_not() {
        // App Network Access with a bar: ticks.
        assert!(wanted_countdown(true, true, true, ClockMode::Off));
        assert!(wanted_countdown(true, true, true, ClockMode::Closing));
        // The live clock already repaints.
        assert!(!wanted_countdown(true, true, true, ClockMode::Live));
        // Not on screen, not a guard view, or nothing counting down: no wakeups.
        assert!(!wanted_countdown(false, true, true, ClockMode::Off));
        assert!(!wanted_countdown(true, false, true, ClockMode::Off));
        assert!(!wanted_countdown(true, true, false, ClockMode::Off));
    }

    #[test]
    fn shown_names_are_printable_and_selections_absolute() {
        assert_eq!(printable("/opt/a\nb\u{1b}[31m"), "/opt/a?b?[31m");
        assert_eq!(printable("evil\u{202e}gpj.exe"), "evil?gpj.exe");
        assert_eq!(printable("/usr/bin/ssh"), "/usr/bin/ssh");
        assert_eq!(printable("Програма"), "Програма");
        assert!(selectable_path("/usr/bin/ssh"));
        assert!(!selectable_path("--help"));
        assert!(!selectable_path("relative/path"));
        assert!(!selectable_path(""));
        assert!(!selectable_path("/a\nb"));
    }

    #[test]
    fn texts() {
        assert_eq!(bytes_text(None), "\u{2014}");
        assert_eq!(bytes_text(Some(512)), "512 B");
        assert_eq!(bytes_text(Some(2048)), "2.0 KB");
        assert_eq!(mono_to_clock(0), "\u{2014}");
        assert_eq!(mono_to_clock(1).len(), 8);
        let st = parse_status(&demo_status_json());
        assert!(st.loaded && st.hooks.len() == 8 && st.generation == 41);
        let rules = parse_rules(&demo_rules_json());
        assert_eq!(rules.len(), 4);
        assert_eq!(rules[2].matcher, "exe+children");
        assert_eq!(parse_rules("x"), Vec::new());
        let v = json!({"critical": {"en": "a", "uk": "б"}, "interpreter": null});
        assert_eq!(identify_warnings(&v, true), (Some("б".into()), None));
    }
}
