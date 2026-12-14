//! Change execution, strict read-only agent-session/harness gate, D-Bus interactive polkit calls,
//! yescrypt password hashing (AccountsService `SetPassword` ONLY — never `passwd`), change log,
//! and undo journal (1:1 parity with `nfua-accounts/changes.py`).

use crate::accounts::{self as A, Bus, State};
use crate::autologin as AL;
use crate::hashing;
use crate::names;
use crate::rules::{self, Verdict};
use nfua_common_rs::agent_gate;
use nfua_common_rs::paths::{self, XdgKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
#[cfg(test)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const FILES: &str = "accounts";
const HARNESS_MARKERS: &[&str] = &[
    "NFUA_COMMON_RESTART_TEST",
    "NFUA_HIDDEN_DISPLAY",
    "NFUA_HARNESS",
    "NFUA_COMMON_HIDDEN",
];

#[derive(Debug, Clone)]
pub enum ChangeError {
    Refused(String),
    Failed {
        kind: String,
        text: String,
    },
}

impl std::fmt::Display for ChangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(s) => write!(f, "{s}"),
            Self::Failed { kind, text } => write!(f, "{kind}: {text}"),
        }
    }
}

pub fn config_dir() -> PathBuf {
    paths::app_dir(XdgKind::Config, FILES)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join(FILES))
}

pub fn journal_path() -> PathBuf {
    config_dir().join("journal.json")
}

pub fn changes_log_path() -> PathBuf {
    config_dir().join("changes.log")
}

/// Agent-session or vendor-credential key, case-insensitive (hashed prefixes, see `agent_gate`).
fn is_automation_key(key: &str) -> bool {
    agent_gate::is_secret_env_key(key.to_ascii_uppercase().as_bytes())
}

fn has_automation_env_in_bytes(raw: &[u8]) -> bool {
    for entry in raw.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let key_bytes = entry.split(|&b| b == b'=').next().unwrap_or(entry);
        let value = entry.get(key_bytes.len() + 1..).unwrap_or(b"");
        if agent_gate::is_agent_env_pair(key_bytes, value) {
            return true;
        }
        if let Ok(key) = std::str::from_utf8(key_bytes) {
            if is_automation_key(key) {
                return true;
            }
        }
    }
    false
}

/// True iff `base` (`/proc/<pid>`) is the user's own `systemd --user` manager
/// (`ppid == 1`, `comm == systemd`, `cmdline == [/usr]/lib/systemd/systemd --user`).
/// PAM spawns `systemd --user` as root then drops UID (`PR_SET_DUMPABLE=0`), so its
/// `/proc/<pid>/environ` is `EACCES` for non-root children; stopping the walk cleanly
/// here prevents false-positive read-only lockouts for desktop-launched apps.
fn is_user_systemd(base: &Path) -> bool {
    let Ok(stat) = fs::read_to_string(base.join("stat")) else {
        return false;
    };
    let Some((comm_part, after)) = stat.rsplit_once(')') else {
        return false;
    };
    let comm = comm_part
        .split_once('(')
        .map(|(_, c)| c)
        .unwrap_or("");
    let ppid = after
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(0);
    if ppid != 1 || comm != "systemd" {
        return false;
    }
    let Ok(cmd) = fs::read(base.join("cmdline")) else {
        return false;
    };
    let args: Vec<&[u8]> = cmd.split(|&b| b == 0).collect();
    args.len() >= 2
        && (args[0] == b"/usr/lib/systemd/systemd" || args[0] == b"/lib/systemd/systemd")
        && args[1] == b"--user"
}

fn automation_in_tree_in(start_pid: Option<i32>, proc_root: &Path) -> bool {
    if start_pid.is_none() {
        for (k, v) in env::vars() {
            if (!v.is_empty() && is_automation_key(&k))
                || agent_gate::is_agent_env_pair(k.as_bytes(), v.as_bytes())
            {
                return true;
            }
        }
    }
    let mut pid = start_pid.unwrap_or_else(|| unsafe { libc::getppid() });
    if pid <= 0 {
        return true;
    }
    let uid = unsafe { libc::geteuid() };
    let mut seen = HashSet::new();
    while pid > 1 {
        if !seen.insert(pid) || seen.len() >= 64 {
            return true;
        }
        let base = proc_root.join(pid.to_string());
        match fs::read(base.join("environ")) {
            Ok(bytes) => {
                if has_automation_env_in_bytes(&bytes) {
                    return true;
                }
            }
            Err(_) => {
                if uid == 0 {
                    return true;
                }
                if is_user_systemd(&base) {
                    return false;
                }
                match fs::metadata(&base) {
                    Ok(md) if md.uid() == uid => return true,
                    Err(_) => return true,
                    Ok(_) => {}
                }
            }
        }
        let Ok(stat) = fs::read_to_string(base.join("stat")) else {
            return true;
        };
        let Some((_, after)) = stat.rsplit_once(')') else {
            return true;
        };
        let Some(ppid_str) = after.split_whitespace().nth(1) else {
            return true;
        };
        let Ok(ppid) = ppid_str.parse::<i32>() else {
            return true;
        };
        if ppid <= 0 {
            return true;
        }
        pid = ppid;
    }
    false
}

/// True when this process or any ancestor in `/proc` carries an agent-session variable,
/// or when the parent chain cannot be verified (fail closed).
pub fn automation_in_tree() -> bool {
    automation_in_tree_in(None, Path::new("/proc"))
}

pub fn in_harness() -> bool {
    HARNESS_MARKERS
        .iter()
        .any(|m| env::var(m).map(|v| !v.is_empty()).unwrap_or(false))
}

/// Returns `None` when a change may be sent on `bus`, else the plain-word read-only reason.
pub fn gate(bus: &mut Bus) -> Option<String> {
    if env::var("NFUA_ACCOUNTS_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some("Read-only mode ($NFUA_ACCOUNTS_READONLY): nothing is changed.".into());
    }
    if automation_in_tree() && !in_harness() {
        return Some(
            "Started from an automation session: accounts are only shown here. Start User \
             Accounts from the desktop (Start menu, Control Panel, Run box netplwiz) to change \
             them."
                .into(),
        );
    }
    if in_harness() {
        if bus.stand_in() {
            return None;
        }
        return Some(
            "Inside a test harness only the stand-in AccountsService may be changed.".into(),
        );
    }
    if !A::is_real_bus(&bus.address) {
        return Some(
            "Only the real system bus or the tests' stand-in AccountsService can be changed."
                .into(),
        );
    }
    None
}

fn timestamp_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn timestamp_compact() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

pub fn log_line(verb: &str, user: Option<&str>, result: &str, detail: &str) {
    let dir = config_dir();
    let _ = fs::create_dir_all(&dir);
    let clean = detail.replace(['\n', '\t'], " ");
    let line = if clean.is_empty() {
        format!(
            "{}\t{}\t{}\t{}\n",
            timestamp_now(),
            verb,
            user.unwrap_or("-"),
            result
        )
    } else {
        format!(
            "{}\t{}\t{}\t{}\t{}\n",
            timestamp_now(),
            verb,
            user.unwrap_or("-"),
            result,
            clean
        )
    };
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(changes_log_path())
    {
        let _ = f.write_all(line.as_bytes());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoAction {
    pub verb: String,
    pub args: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalEntry {
    pub id: u64,
    pub time: String,
    pub verb: String,
    pub user: String,
    pub before: Value,
    pub after: Value,
    pub undone: bool,
    pub undo: UndoAction,
}

pub fn read_journal() -> Vec<JournalEntry> {
    let Ok(raw) = fs::read_to_string(journal_path()) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<JournalEntry>>(&raw).unwrap_or_default()
}

fn write_journal(entries: &[JournalEntry]) {
    let dir = config_dir();
    let _ = fs::create_dir_all(&dir);
    let start = entries.len().saturating_sub(200);
    let slice = &entries[start..];
    let jp = journal_path();
    let tmp = jp.with_extension("json.tmp");
    if let Ok(text) = serde_json::to_string_pretty(slice) {
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, &jp);
        }
    }
}

#[derive(Debug, Clone)]
pub enum CallTarget {
    Manager,
    User(String),
    Helper,
}

#[derive(Debug, Clone)]
pub enum CallArgs {
    CreateUser(String, String, i32),
    DeleteUser(i64, bool),
    SetPassword(String, String),
    SetPasswordMode(i32),
    SetPasswordHint(String),
    SetIconFile(String),
    SetRealName(String),
    SetUserName(String),
    SetAccountType(i32),
    SetLocked(bool),
    SetAutomaticLogin(bool),
    SetPasswordExpirationPolicy(i64, i64, i64, i64),
    KeepFiles(String, String),
    SetMembers(String, Vec<String>, Vec<String>),
    CreateGroup(String, String),
    DeleteGroup(String),
    RenameGroup(String, String),
    SetDescription(String, String, String),
    ExpirePassword(String, bool),
}

#[derive(Debug, Clone)]
pub struct PlannedCall {
    pub target: CallTarget,
    pub method: &'static str,
    pub args: CallArgs,
    pub shown: String,
}

impl PlannedCall {
    pub fn text(&self) -> String {
        let who = match &self.target {
            CallTarget::Manager => "manager",
            CallTarget::Helper => "helper",
            CallTarget::User(n) => n.as_str(),
        };
        format!("{who} {}{}", self.method, self.shown)
    }
}

#[derive(Debug, Clone)]
pub struct ChangeResult {
    pub verb: String,
    pub user: Option<String>,
    pub calls: Vec<PlannedCall>,
    pub planned: bool,
    pub undo_id: Option<u64>,
    pub note: Option<String>,
}

impl ChangeResult {
    pub fn to_json(&self) -> Value {
        json!({
            "verb": self.verb,
            "user": self.user,
            "planned": self.planned,
            "calls": self.calls.iter().map(PlannedCall::text).collect::<Vec<_>>(),
            "undo_id": self.undo_id,
            "note": self.note,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExpiryPolicy {
    pub min: i64,
    pub max: i64,
    pub warn: i64,
    pub inactive: i64,
    pub never_expires: bool,
    pub cannot_change: bool,
    pub must_change: bool,
}

pub struct Changes {
    pub bus: Bus,
    pub plan: bool,
    expect: Option<Vec<(String, Option<i64>)>>,
}

impl Changes {
    pub fn new(bus: Bus, plan: bool) -> Self {
        Self {
            bus,
            plan,
            expect: None,
        }
    }

    pub fn set_expect(&mut self, target: Option<Vec<(String, Option<i64>)>>) {
        self.expect = target;
    }

    pub fn gate(&mut self) -> Option<String> {
        gate(&mut self.bus)
    }

    pub fn state(&mut self) -> Result<State, ChangeError> {
        if !self.plan {
            if let Some(why) = self.gate() {
                return Err(ChangeError::Refused(why));
            }
        }
        let st = A::read_state(&mut self.bus);
        if let Some(expect) = self.expect.take() {
            if let Some(why) = rules::target_problem(&st, &expect) {
                return Err(ChangeError::Refused(why));
            }
        }
        Ok(st)
    }

    fn check(&self, v: Verdict) -> Result<Verdict, ChangeError> {
        if !v.ok {
            return Err(ChangeError::Refused(
                v.reason.unwrap_or_else(|| "Operation refused.".into()),
            ));
        }
        Ok(v)
    }

    fn user<'a>(&self, st: &'a State, name: &str) -> Result<&'a A::User, ChangeError> {
        st.user(name)
            .ok_or_else(|| ChangeError::Refused(format!("There is no account called {name}.")))
    }

    fn run_calls(
        &mut self,
        verb: &str,
        user: Option<&str>,
        calls: Vec<PlannedCall>,
        undo: Option<(UndoAction, Value, Value)>,
        mut note: Option<String>,
    ) -> Result<ChangeResult, ChangeError> {
        if self.plan {
            return Ok(ChangeResult {
                verb: verb.into(),
                user: user.map(|s| s.into()),
                calls,
                planned: true,
                undo_id: None,
                note,
            });
        }
        if let Some(why) = self.gate() {
            return Err(ChangeError::Refused(why));
        }

        let mut done: Vec<String> = Vec::new();
        let mut keep_reply: Option<String> = None;

        for c in &calls {
            let (dest, path, iface): (&str, String, &str) = match &c.target {
                CallTarget::Manager => (A::ACC, A::ACC_PATH.to_string(), A::ACC),
                CallTarget::Helper => (A::HELPER_NAME, A::HELPER_PATH.to_string(), A::HELPER_IFACE),
                CallTarget::User(uname) => {
                    let p = A::find_user_path(&mut self.bus, uname).map_err(|e| {
                        ChangeError::Failed {
                            kind: "Failed".into(),
                            text: format!("AccountsService doesn't know {uname} ({e})"),
                        }
                    })?;
                    (A::ACC, p, A::USER_IFACE)
                }
            };

            let res: Result<Option<String>, String> = match &c.args {
                CallArgs::CreateUser(login, display, atype) => self
                    .bus
                    .call_with_flags::<_, zbus::zvariant::OwnedObjectPath>(
                        dest,
                        &path,
                        iface,
                        c.method,
                        &(login.as_str(), display.as_str(), *atype),
                        true,
                    )
                    .map(|_| None),
                CallArgs::DeleteUser(uid, remove_files) => self
                    .bus
                    .call_with_flags::<_, ()>(
                        dest,
                        &path,
                        iface,
                        c.method,
                        &(*uid, *remove_files),
                        true,
                    )
                    .map(|_| None),
                CallArgs::SetPassword(hash, hint) => self
                    .bus
                    .call_with_flags::<_, ()>(
                        dest,
                        &path,
                        iface,
                        c.method,
                        &(hash.as_str(), hint.as_str()),
                        true,
                    )
                    .map(|_| None),
                CallArgs::SetPasswordMode(m) => self
                    .bus
                    .call_with_flags::<_, ()>(dest, &path, iface, c.method, &(*m,), true)
                    .map(|_| None),
                CallArgs::SetPasswordHint(h) => self
                    .bus
                    .call_with_flags::<_, ()>(dest, &path, iface, c.method, &(h.as_str(),), true)
                    .map(|_| None),
                CallArgs::SetIconFile(p) => self
                    .bus
                    .call_with_flags::<_, ()>(dest, &path, iface, c.method, &(p.as_str(),), true)
                    .map(|_| None),
                CallArgs::SetRealName(n) => self
                    .bus
                    .call_with_flags::<_, ()>(dest, &path, iface, c.method, &(n.as_str(),), true)
                    .map(|_| None),
                CallArgs::SetUserName(n) => self
                    .bus
                    .call_with_flags::<_, ()>(dest, &path, iface, c.method, &(n.as_str(),), true)
                    .map(|_| None),
                CallArgs::SetAccountType(t) => self
                    .bus
                    .call_with_flags::<_, ()>(dest, &path, iface, c.method, &(*t,), true)
                    .map(|_| None),
                CallArgs::SetLocked(b) => self
                    .bus
                    .call_with_flags::<_, ()>(dest, &path, iface, c.method, &(*b,), true)
                    .map(|_| None),
                CallArgs::SetAutomaticLogin(b) => self
                    .bus
                    .call_with_flags::<_, ()>(dest, &path, iface, c.method, &(*b,), true)
                    .map(|_| None),
                CallArgs::SetPasswordExpirationPolicy(mn, mx, warn, inact) => self
                    .bus
                    .call_with_flags::<_, ()>(
                        dest,
                        &path,
                        iface,
                        c.method,
                        &(*mn, *mx, *warn, *inact),
                        true,
                    )
                    .map(|_| None),
                CallArgs::KeepFiles(login, me) => self
                    .bus
                    .call_with_flags::<_, String>(
                        dest,
                        &path,
                        iface,
                        c.method,
                        &(login.as_str(), me.as_str()),
                        true,
                    )
                    .map(Some),
                CallArgs::SetMembers(grp, add, rem) => self
                    .bus
                    .call_with_flags::<_, ()>(
                        dest,
                        &path,
                        iface,
                        c.method,
                        &(grp.as_str(), add.as_slice(), rem.as_slice()),
                        true,
                    )
                    .map(|_| None),
                CallArgs::CreateGroup(name, desc) => self
                    .bus
                    .call_with_flags::<_, ()>(
                        dest,
                        &path,
                        iface,
                        c.method,
                        &(name.as_str(), desc.as_str()),
                        true,
                    )
                    .map(|_| None),
                CallArgs::DeleteGroup(name) => self
                    .bus
                    .call_with_flags::<_, ()>(dest, &path, iface, c.method, &(name.as_str(),), true)
                    .map(|_| None),
                CallArgs::RenameGroup(old, new) => self
                    .bus
                    .call_with_flags::<_, ()>(
                        dest,
                        &path,
                        iface,
                        c.method,
                        &(old.as_str(), new.as_str()),
                        true,
                    )
                    .map(|_| None),
                CallArgs::SetDescription(kind, name, text) => self
                    .bus
                    .call_with_flags::<_, ()>(
                        dest,
                        &path,
                        iface,
                        c.method,
                        &(kind.as_str(), name.as_str(), text.as_str()),
                        true,
                    )
                    .map(|_| None),
                CallArgs::ExpirePassword(login, on) => self
                    .bus
                    .call_with_flags::<_, ()>(
                        dest,
                        &path,
                        iface,
                        c.method,
                        &(login.as_str(), *on),
                        true,
                    )
                    .map(|_| None),
            };

            match res {
                Ok(maybe_dir) => {
                    if let Some(dest_dir) = maybe_dir {
                        keep_reply = Some(dest_dir);
                    }
                    done.push(c.text());
                }
                Err(text) => {
                    let (kind, rest) = text
                        .split_once(':')
                        .map(|(k, r)| (k.trim().to_string(), r.trim().to_string()))
                        .unwrap_or_else(|| ("Failed".into(), text.clone()));
                    let mut detail_parts = done;
                    detail_parts.push(format!("{} -> {text}", c.text()));
                    log_line(verb, user, &kind, &detail_parts.join("; "));
                    return Err(ChangeError::Failed { kind, text: rest });
                }
            }
        }

        if let Some(dest_dir) = keep_reply {
            let who = user.unwrap_or("-");
            log_line("keep-files", Some(who), "ok", &format!("copied to {dest_dir}"));
            note = Some(format!("Files were copied to {dest_dir}."));
        }

        let mut undo_id = None;
        if let Some((undo_action, before, after)) = undo {
            let mut entries = read_journal();
            let id = entries.iter().map(|e| e.id).max().unwrap_or(0) + 1;
            entries.push(JournalEntry {
                id,
                time: timestamp_now(),
                verb: verb.into(),
                user: user.unwrap_or("-").into(),
                before,
                after,
                undone: false,
                undo: undo_action,
            });
            write_journal(&entries);
            undo_id = Some(id);
        }

        let summary = calls
            .iter()
            .map(PlannedCall::text)
            .collect::<Vec<_>>()
            .join("; ");
        let log_detail = match undo_id {
            Some(id) => format!("{summary} (undo {id})"),
            None => summary,
        };
        log_line(verb, user, "ok", &log_detail);

        Ok(ChangeResult {
            verb: verb.into(),
            user: user.map(|s| s.into()),
            calls,
            planned: false,
            undo_id,
            note,
        })
    }

    pub fn create(
        &mut self,
        display: &str,
        login: &str,
        account_type: i32,
        password: Option<&str>,
        hint: &str,
        picture: Option<&str>,
    ) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        let taken: Vec<String> = st
            .users
            .iter()
            .chain(st.system_users.iter())
            .map(|u| u.name.clone())
            .collect();
        let groups: Vec<String> = st.groups.iter().map(|g| g.name.clone()).collect();
        if let Some(p) = names::display_problem(display).or_else(|| names::problem(login, &taken, &groups))
        {
            return Err(ChangeError::Refused(p));
        }
        if account_type != A::STANDARD && account_type != A::ADMINISTRATOR {
            return Err(ChangeError::Refused(format!(
                "unknown account type {account_type}"
            )));
        }
        let mut calls = vec![PlannedCall {
            target: CallTarget::Manager,
            method: "CreateUser",
            args: CallArgs::CreateUser(login.into(), display.into(), account_type),
            shown: format!("({login:?}, {display:?}, {account_type})"),
        }];
        if let Some(pw) = password.filter(|p| !p.is_empty()) {
            let h = hashing::make_hash(pw).map_err(ChangeError::Refused)?;
            let desc = hashing::describe(&h);
            calls.push(PlannedCall {
                target: CallTarget::User(login.into()),
                method: "SetPassword",
                args: CallArgs::SetPassword(h, hint.into()),
                shown: format!("({desc}, hint {})", if hint.is_empty() { "none" } else { "set" }),
            });
        } else {
            calls.push(PlannedCall {
                target: CallTarget::User(login.into()),
                method: "SetPasswordMode",
                args: CallArgs::SetPasswordMode(A::MODE_NONE),
                shown: format!("({},)", A::MODE_NONE),
            });
            if !hint.is_empty() {
                calls.push(PlannedCall {
                    target: CallTarget::User(login.into()),
                    method: "SetPasswordHint",
                    args: CallArgs::SetPasswordHint(hint.into()),
                    shown: "(hint set)".into(),
                });
            }
        }
        if let Some(pic) = picture.filter(|p| !p.is_empty()) {
            calls.push(PlannedCall {
                target: CallTarget::User(login.into()),
                method: "SetIconFile",
                args: CallArgs::SetIconFile(pic.into()),
                shown: format!("({pic:?},)"),
            });
        }
        self.run_calls(
            "create",
            Some(login),
            calls,
            None,
            Some(format!("Created as {}.", A::type_name(account_type))),
        )
    }

    pub fn delete(&mut self, login: &str, files: &str) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        let u = self.user(&st, login)?.clone();
        let mock_active = env::var_os("NFUA_ACCOUNTS_MOCK_JSON")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        if !self.plan && !mock_active && A::user_has_running_processes(u.uid, st.stand_in) {
            return Err(ChangeError::Refused(format!(
                "{} still has running processes. Stop all processes for {} before deleting or moving files.",
                u.display(),
                u.display()
            )));
        }
        if files == "keep" {
            let v = self.check(rules::keep_files(&st, &u, st.helper))?;
            let me = st.me_name.clone().unwrap_or_default();
            let calls = vec![
                PlannedCall {
                    target: CallTarget::Helper,
                    method: "KeepFiles",
                    args: CallArgs::KeepFiles(login.into(), me.clone()),
                    shown: format!("({login:?}, {me:?})"),
                },
                PlannedCall {
                    target: CallTarget::Manager,
                    method: "DeleteUser",
                    args: CallArgs::DeleteUser(u.uid, true),
                    shown: format!("({}, True)", u.uid),
                },
            ];
            return self.run_calls("delete", Some(login), calls, None, v.warning);
        }
        let remove = files == "delete";
        self.check(rules::delete(&st, &u, remove))?;
        let note = if remove {
            "Files deleted.".into()
        } else {
            format!("Home folder left at {}.", u.home)
        };
        let calls = vec![PlannedCall {
            target: CallTarget::Manager,
            method: "DeleteUser",
            args: CallArgs::DeleteUser(u.uid, remove),
            shown: format!("({}, {})", u.uid, if remove { "True" } else { "False" }),
        }];
        self.run_calls("delete", Some(login), calls, None, Some(note))
    }

    pub fn set_real_name(&mut self, login: &str, display: &str) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        let u = self.user(&st, login)?.clone();
        if let Some(p) = names::display_problem(display) {
            return Err(ChangeError::Refused(p));
        }
        self.check(rules::set_real_name(&st, &u))?;
        let calls = vec![PlannedCall {
            target: CallTarget::User(login.into()),
            method: "SetRealName",
            args: CallArgs::SetRealName(display.into()),
            shown: format!("({display:?},)"),
        }];
        self.run_calls(
            "name",
            Some(login),
            calls,
            Some((
                UndoAction {
                    verb: "set_real_name".into(),
                    args: vec![json!(login), json!(u.real_name)],
                },
                json!(u.real_name),
                json!(display),
            )),
            None,
        )
    }

    pub fn set_user_name(&mut self, login: &str, new: &str) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        let u = self.user(&st, login)?.clone();
        let taken: Vec<String> = st
            .users
            .iter()
            .chain(st.system_users.iter())
            .filter(|x| x.name != login)
            .map(|x| x.name.clone())
            .collect();
        let groups: Vec<String> = st
            .groups
            .iter()
            .filter(|g| g.name != login)
            .map(|g| g.name.clone())
            .collect();
        if let Some(p) = names::problem(new, &taken, &groups) {
            return Err(ChangeError::Refused(p));
        }
        self.check(rules::rename(&st, &u))?;
        let calls = vec![PlannedCall {
            target: CallTarget::User(login.into()),
            method: "SetUserName",
            args: CallArgs::SetUserName(new.into()),
            shown: format!("({new:?},)"),
        }];
        self.run_calls(
            "rename",
            Some(login),
            calls,
            Some((
                UndoAction {
                    verb: "set_user_name".into(),
                    args: vec![json!(new), json!(login)],
                },
                json!(login),
                json!(new),
            )),
            None,
        )
    }

    pub fn set_account_type(
        &mut self,
        login: &str,
        account_type: i32,
    ) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        let u = self.user(&st, login)?.clone();
        self.check(rules::set_type(&st, &u, account_type))?;
        let before = if u.admin() {
            A::ADMINISTRATOR
        } else {
            A::STANDARD
        };
        let calls = vec![PlannedCall {
            target: CallTarget::User(login.into()),
            method: "SetAccountType",
            args: CallArgs::SetAccountType(account_type),
            shown: format!("({account_type},)"),
        }];
        self.run_calls(
            "type",
            Some(login),
            calls,
            Some((
                UndoAction {
                    verb: "set_account_type".into(),
                    args: vec![json!(login), json!(before)],
                },
                json!(A::type_name(before)),
                json!(A::type_name(account_type)),
            )),
            None,
        )
    }

    /// Own password ONLY via AccountsService `SetPassword` (yescrypt -> `chpasswd -e`, NO PAM, NEVER `passwd`!).
    pub fn set_password(
        &mut self,
        login: &str,
        password: Option<&str>,
        hint: &str,
    ) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        let u = self.user(&st, login)?.clone();
        let empty = password.map(|s| s.is_empty()).unwrap_or(true);
        self.check(rules::password(&st, &u, empty, None))?;
        let mut calls = Vec::new();
        if let Some(pw) = password.filter(|s| !s.is_empty()) {
            let h = hashing::make_hash(pw).map_err(ChangeError::Refused)?;
            let desc = hashing::describe(&h);
            calls.push(PlannedCall {
                target: CallTarget::User(login.into()),
                method: "SetPassword",
                args: CallArgs::SetPassword(h, hint.into()),
                shown: format!("({desc}, hint {})", if hint.is_empty() { "none" } else { "set" }),
            });
        } else {
            calls.push(PlannedCall {
                target: CallTarget::User(login.into()),
                method: "SetPasswordMode",
                args: CallArgs::SetPasswordMode(A::MODE_NONE),
                shown: format!("({},)", A::MODE_NONE),
            });
            if !hint.is_empty() {
                calls.push(PlannedCall {
                    target: CallTarget::User(login.into()),
                    method: "SetPasswordHint",
                    args: CallArgs::SetPasswordHint(hint.into()),
                    shown: "(hint set)".into(),
                });
            }
        }
        let note = if u.me {
            Some(rules::KEYRING_TEXT.to_string())
        } else {
            None
        };
        self.run_calls("password", Some(login), calls, None, note)
    }

    pub fn set_locked(&mut self, login: &str, locked: bool) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        let u = self.user(&st, login)?.clone();
        self.check(rules::set_locked(&st, &u, locked))?;
        let verb = if locked { "disable" } else { "enable" };
        let calls = vec![PlannedCall {
            target: CallTarget::User(login.into()),
            method: "SetLocked",
            args: CallArgs::SetLocked(locked),
            shown: format!("({},)", if locked { "True" } else { "False" }),
        }];
        self.run_calls(
            verb,
            Some(login),
            calls,
            Some((
                UndoAction {
                    verb: "set_locked".into(),
                    args: vec![json!(login), json!(u.locked)],
                },
                json!(u.locked),
                json!(locked),
            )),
            None,
        )
    }

    pub fn set_picture(&mut self, login: &str, png_path: &str) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        let u = self.user(&st, login)?.clone();
        if !png_path.is_empty() && !Path::new(png_path).is_file() {
            return Err(ChangeError::Refused(format!(
                "The picture {png_path} doesn't exist."
            )));
        }
        let backup = if !self.plan {
            backup_picture(&u)
        } else {
            None
        };
        let mut target = png_path.to_string();
        if u.me && !self.plan {
            if let Some(why) = self.gate() {
                return Err(ChangeError::Refused(why));
            }
            let face = paths::home_dir().join(".face");
            let pic_dir = config_dir().join("pictures");
            if png_path.is_empty() {
                if face.exists() {
                    let _ = fs::create_dir_all(&pic_dir);
                    let keep = pic_dir.join(format!("face-{}.png", timestamp_compact()));
                    let _ = fs::rename(&face, &keep);
                }
            } else {
                if face.exists() {
                    let _ = fs::create_dir_all(&pic_dir);
                    let keep = pic_dir.join(format!("face-{}.png", timestamp_compact()));
                    let _ = fs::copy(&face, &keep);
                }
                if atomic_copy_face(Path::new(png_path), &face).is_ok() {
                    target = face.to_string_lossy().into_owned();
                }
            }
        }
        let calls = vec![PlannedCall {
            target: CallTarget::User(login.into()),
            method: "SetIconFile",
            args: CallArgs::SetIconFile(target.clone()),
            shown: format!("({target:?},)"),
        }];
        let before = backup.unwrap_or_default();
        self.run_calls(
            "picture",
            Some(login),
            calls,
            Some((
                UndoAction {
                    verb: "set_picture".into(),
                    args: vec![json!(login), json!(before)],
                },
                json!(before),
                json!(target),
            )),
            None,
        )
    }

    pub fn get_expiry(
        &mut self,
        login: &str,
        interactive: bool,
    ) -> Result<ExpiryPolicy, ChangeError> {
        let path = A::find_user_path(&mut self.bus, login).map_err(|e| ChangeError::Failed {
            kind: "Failed".into(),
            text: e,
        })?;
        let (_expires, last_change, min, max, warn, inactive): (i64, i64, i64, i64, i64, i64) = self
            .bus
            .call_with_flags(
                A::ACC,
                &path,
                A::USER_IFACE,
                "GetPasswordExpirationPolicy",
                &(),
                interactive,
            )
            .map_err(|e| {
                let (k, r) = e
                    .split_once(':')
                    .map(|(a, b)| (a.trim().to_string(), b.trim().to_string()))
                    .unwrap_or_else(|| ("Failed".into(), e));
                ChangeError::Failed { kind: k, text: r }
            })?;
        Ok(ExpiryPolicy {
            min,
            max,
            warn,
            inactive,
            never_expires: !(0..99_999).contains(&max),
            cannot_change: min >= 99_999,
            must_change: last_change == 0,
        })
    }

    pub fn set_expiry(
        &mut self,
        login: &str,
        never_expires: Option<bool>,
        cannot_change: Option<bool>,
        current: Option<ExpiryPolicy>,
    ) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        let u = self.user(&st, login)?.clone();
        if never_expires == Some(false) {
            self.check(rules::force_change(&st, &u))?;
        }
        let cur = match current {
            Some(c) => c,
            None if self.plan => ExpiryPolicy {
                min: 0,
                max: -1,
                warn: 7,
                inactive: -1,
                ..ExpiryPolicy::default()
            },
            None => self.get_expiry(login, true)?,
        };
        let mn = match cannot_change {
            Some(true) => 99_999,
            Some(false) => 0,
            None => cur.min,
        };
        let mx = match never_expires {
            Some(true) => -1,
            Some(false) => 42,
            None => cur.max,
        };
        let warn = if cur.warn >= 0 { cur.warn } else { 7 };
        let calls = vec![PlannedCall {
            target: CallTarget::User(login.into()),
            method: "SetPasswordExpirationPolicy",
            args: CallArgs::SetPasswordExpirationPolicy(mn, mx, warn, cur.inactive),
            shown: format!("({mn}, {mx}, {warn}, {})", cur.inactive),
        }];
        self.run_calls(
            "expiry",
            Some(login),
            calls,
            Some((
                UndoAction {
                    verb: "set_expiry_raw".into(),
                    args: vec![
                        json!(login),
                        json!(cur.min),
                        json!(cur.max),
                        json!(cur.warn),
                        json!(cur.inactive),
                    ],
                },
                json!([cur.min, cur.max]),
                json!([mn, mx]),
            )),
            None,
        )
    }

    pub fn set_expiry_raw(
        &mut self,
        login: &str,
        mn: i64,
        mx: i64,
        warn: i64,
        inactive: i64,
    ) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        let u = self.user(&st, login)?.clone();
        if (0..99_999).contains(&mx) {
            self.check(rules::force_change(&st, &u))?;
        }
        let calls = vec![PlannedCall {
            target: CallTarget::User(login.into()),
            method: "SetPasswordExpirationPolicy",
            args: CallArgs::SetPasswordExpirationPolicy(mn, mx, warn, inactive),
            shown: format!("({mn}, {mx}, {warn}, {inactive})"),
        }];
        self.run_calls("expiry", Some(login), calls, None, None)
    }

    pub fn set_autologin(&mut self, login: Option<&str>) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        let eff = AL::effective();
        let before = eff.user.clone();
        let calls = if let Some(who) = login.filter(|s| !s.is_empty()) {
            let u = self.user(&st, who)?.clone();
            self.check(rules::autologin(&st, Some(&u), true))?;
            vec![PlannedCall {
                target: CallTarget::User(who.into()),
                method: "SetAutomaticLogin",
                args: CallArgs::SetAutomaticLogin(true),
                shown: "(True,)".into(),
            }]
        } else {
            if let Err(why) = AL::can_turn_off() {
                return Err(ChangeError::Refused(why));
            }
            let mut on: Vec<String> = st
                .users
                .iter()
                .filter(|u| u.autologin)
                .map(|u| u.name.clone())
                .collect();
            if !before.is_empty() && !on.contains(&before) && st.user(&before).is_some() {
                on.push(before.clone());
            }
            if on.is_empty() {
                return Ok(ChangeResult {
                    verb: "autologin".into(),
                    user: None,
                    calls: Vec::new(),
                    planned: self.plan,
                    undo_id: None,
                    note: Some("Automatic sign-in is already off.".into()),
                });
            }
            on.into_iter()
                .map(|n| PlannedCall {
                    target: CallTarget::User(n),
                    method: "SetAutomaticLogin",
                    args: CallArgs::SetAutomaticLogin(false),
                    shown: "(False,)".into(),
                })
                .collect()
        };
        let after_str = login.unwrap_or("");
        let turning_off = after_str.is_empty();
        let target_home = if turning_off {
            if !before.is_empty() {
                st.user(&before).map(|u| PathBuf::from(&u.home))
            } else {
                st.me().map(|u| PathBuf::from(&u.home))
            }
        } else {
            None
        };
        let mut res = self.run_calls(
            "autologin",
            Some(if turning_off { "-" } else { after_str }),
            calls,
            Some((
                UndoAction {
                    verb: "set_autologin".into(),
                    args: vec![if before.is_empty() {
                        Value::Null
                    } else {
                        json!(before)
                    }],
                },
                json!(before),
                json!(after_str),
            )),
            None,
        )?;
        if turning_off && !self.plan {
            let check_disk = !st.stand_in
                || env::var("NFUA_ACCOUNTS_LIGHTDM_DIR")
                    .ok()
                    .is_some_and(|s| !s.is_empty());
            if check_disk {
                let after_eff = AL::effective();
                if !after_eff.user.is_empty() {
                    let src = after_eff
                        .from
                        .as_deref()
                        .unwrap_or("/etc/lightdm/lightdm.conf");
                    return Err(ChangeError::Failed {
                        kind: "autologin_still_set".into(),
                        text: format!(
                            "Automatic sign-in is still set for {} in {src}. AccountsService did \
                             not clear it; remove the autologin-user entry there manually.",
                            after_eff.user
                        ),
                    });
                }
            }
            if target_home
                .as_deref()
                .is_some_and(AL::has_plaintext_login_keyring)
            {
                let warn = "Warning: your login keyring (~/.local/share/keyrings/login.keyring) \
                            is still stored unencrypted (plaintext). Set a keyring password in \
                            Passwords and Keys to re-encrypt saved passwords.";
                res.note = Some(match res.note {
                    Some(prev) => format!("{prev}\n{warn}"),
                    None => warn.into(),
                });
            }
        }
        Ok(res)
    }

    pub fn set_members(
        &mut self,
        group: &str,
        add: &[String],
        remove: &[String],
    ) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        for name in add {
            let u = self.user(&st, name)?;
            self.check(rules::group_member(&st, u, group, true, st.helper))?;
        }
        for name in remove {
            let u = self.user(&st, name)?;
            self.check(rules::group_member(&st, u, group, false, st.helper))?;
        }
        let calls = vec![PlannedCall {
            target: CallTarget::Helper,
            method: "SetMembers",
            args: CallArgs::SetMembers(group.into(), add.to_vec(), remove.to_vec()),
            shown: format!("({group:?}, {add:?}, {remove:?})"),
        }];
        self.run_calls(
            "members",
            Some(group),
            calls,
            Some((
                UndoAction {
                    verb: "set_members".into(),
                    args: vec![json!(group), json!(remove), json!(add)],
                },
                json!({"removed": remove}),
                json!({"added": add}),
            )),
            None,
        )
    }

    pub fn create_group(&mut self, name: &str, description: &str) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        self.check(rules::group_create(&st, st.helper))?;
        let gnames: Vec<String> = st.groups.iter().map(|g| g.name.clone()).collect();
        let unames: Vec<String> = st.users.iter().map(|u| u.name.clone()).collect();
        if let Some(p) = names::group_problem(name, &gnames, &unames) {
            return Err(ChangeError::Refused(p));
        }
        let calls = vec![PlannedCall {
            target: CallTarget::Helper,
            method: "CreateGroup",
            args: CallArgs::CreateGroup(name.into(), description.into()),
            shown: format!("({name:?}, {description:?})"),
        }];
        self.run_calls("group-create", Some(name), calls, None, None)
    }

    pub fn delete_group(&mut self, name: &str) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        self.check(rules::group_delete(&st, name, st.helper))?;
        let calls = vec![PlannedCall {
            target: CallTarget::Helper,
            method: "DeleteGroup",
            args: CallArgs::DeleteGroup(name.into()),
            shown: format!("({name:?},)"),
        }];
        self.run_calls("group-delete", Some(name), calls, None, None)
    }

    pub fn rename_group(&mut self, name: &str, new: &str) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        self.check(rules::group_rename(&st, name, st.helper))?;
        let gnames: Vec<String> = st
            .groups
            .iter()
            .filter(|g| g.name != name)
            .map(|g| g.name.clone())
            .collect();
        if let Some(p) = names::group_problem(new, &gnames, &[]) {
            return Err(ChangeError::Refused(p));
        }
        let calls = vec![PlannedCall {
            target: CallTarget::Helper,
            method: "RenameGroup",
            args: CallArgs::RenameGroup(name.into(), new.into()),
            shown: format!("({name:?}, {new:?})"),
        }];
        self.run_calls(
            "group-rename",
            Some(name),
            calls,
            Some((
                UndoAction {
                    verb: "rename_group".into(),
                    args: vec![json!(new), json!(name)],
                },
                json!(name),
                json!(new),
            )),
            None,
        )
    }

    pub fn set_description(
        &mut self,
        kind: &str,
        name: &str,
        text: &str,
    ) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        if !st.helper {
            return Err(ChangeError::Refused(format!(
                "Descriptions {}.",
                rules::HELPER_NEEDED
            )));
        }
        if text.chars().count() > 200 || text.chars().any(|c| (c as u32) < 32) {
            return Err(ChangeError::Refused(
                "A description is one line of at most 200 characters.".into(),
            ));
        }
        let calls = vec![PlannedCall {
            target: CallTarget::Helper,
            method: "SetDescription",
            args: CallArgs::SetDescription(kind.into(), name.into(), text.into()),
            shown: format!("({kind:?}, {name:?}, {text:?})"),
        }];
        self.run_calls("description", Some(name), calls, None, None)
    }

    pub fn must_change(&mut self, login: &str, on: bool) -> Result<ChangeResult, ChangeError> {
        let st = self.state()?;
        let u = self.user(&st, login)?.clone();
        self.check(rules::must_change(&st, &u, st.helper))?;
        let calls = vec![PlannedCall {
            target: CallTarget::Helper,
            method: "ExpirePassword",
            args: CallArgs::ExpirePassword(login.into(), on),
            shown: format!("({login:?}, {})", if on { "True" } else { "False" }),
        }];
        self.run_calls("must-change", Some(login), calls, None, None)
    }

    pub fn undo(&mut self, entry_id: u64) -> Result<ChangeResult, ChangeError> {
        if !self.plan {
            if let Some(why) = self.gate() {
                return Err(ChangeError::Refused(why));
            }
        }
        let entries = read_journal();
        let entry = entries
            .iter()
            .find(|e| e.id == entry_id)
            .cloned()
            .ok_or_else(|| {
                ChangeError::Refused(format!("There is no change {entry_id} (see --changes)."))
            })?;
        if entry.undone {
            return Err(ChangeError::Refused(format!(
                "Change {entry_id} was already undone."
            )));
        }
        let args = &entry.undo.args;
        let res = match entry.undo.verb.as_str() {
            "set_real_name" if args.len() == 2 => {
                self.set_real_name(args[0].as_str().unwrap_or(""), args[1].as_str().unwrap_or(""))
            }
            "set_user_name" if args.len() == 2 => {
                self.set_user_name(args[0].as_str().unwrap_or(""), args[1].as_str().unwrap_or(""))
            }
            "set_account_type" if args.len() == 2 => {
                self.set_account_type(args[0].as_str().unwrap_or(""), args[1].as_i64().unwrap_or(0) as i32)
            }
            "set_locked" if args.len() == 2 => {
                self.set_locked(args[0].as_str().unwrap_or(""), args[1].as_bool().unwrap_or(false))
            }
            "set_picture" if args.len() == 2 => {
                self.set_picture(args[0].as_str().unwrap_or(""), args[1].as_str().unwrap_or(""))
            }
            "set_expiry_raw" if args.len() == 5 => self.set_expiry_raw(
                args[0].as_str().unwrap_or(""),
                args[1].as_i64().unwrap_or(0),
                args[2].as_i64().unwrap_or(-1),
                args[3].as_i64().unwrap_or(7),
                args[4].as_i64().unwrap_or(-1),
            ),
            "set_autologin" if args.len() == 1 => self.set_autologin(args[0].as_str()),
            "set_members" if args.len() == 3 => {
                let grp = args[0].as_str().unwrap_or("");
                let add: Vec<String> = args[1]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let rem: Vec<String> = args[2]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                self.set_members(grp, &add, &rem)
            }
            "rename_group" if args.len() == 2 => {
                self.rename_group(args[0].as_str().unwrap_or(""), args[1].as_str().unwrap_or(""))
            }
            _ => {
                return Err(ChangeError::Refused(format!(
                    "Change {entry_id} can't be undone."
                )))
            }
        }?;
        if !self.plan {
            let mut latest = read_journal();
            for x in &mut latest {
                if x.id == entry_id {
                    x.undone = true;
                }
            }
            write_journal(&latest);
        }
        Ok(res)
    }
}

fn backup_picture(u: &A::User) -> Option<String> {
    if u.icon.is_empty() || !Path::new(&u.icon).is_file() {
        return None;
    }
    let dir = config_dir().join("pictures");
    fs::create_dir_all(&dir).ok()?;
    let dst = dir.join(format!("{}-{}.png", u.name, timestamp_compact()));
    fs::copy(&u.icon, &dst).ok()?;
    Some(dst.to_string_lossy().into_owned())
}

/// Atomically copy `src` to `dst` via an unpredictable `O_CREAT | O_EXCL | O_NOFOLLOW`
/// temp file in `dst`'s parent directory, never reusing a fixed `.tmp` filename.
fn atomic_copy_face(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = dst
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent dir"))?;
    let bytes = fs::read(src)?;
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);

    for attempt in 0u64..16 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nonce = nanos.wrapping_mul(6364136223846793005).wrapping_add(seq ^ attempt);
        let tmp = parent.join(format!(".face.nfua-{pid}-{nonce:016x}.tmp"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
        {
            Ok(mut f) => {
                let res = f.write_all(&bytes).and_then(|()| f.sync_all());
                drop(f);
                if let Err(e) = res {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
                if let Err(e) = fs::rename(&tmp, dst) {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate unique temp file for .face",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_automation_key_detection() {
        assert!(has_automation_env_in_bytes(b"PATH=/usr/bin\0CLAUDECODE=1\0HOME=/tmp"));
        assert!(has_automation_env_in_bytes(b"CLAUDE_SESSION=abc"));
        assert!(has_automation_env_in_bytes(b"claudecode=1"));
        assert!(has_automation_env_in_bytes(b"ANTHROPIC_CLAUDE_CODE=1"));
        assert!(has_automation_env_in_bytes(b"ANTIGRAVITY_AGENT=1"));
        assert!(has_automation_env_in_bytes(b"CODEX_SANDBOX=seccomp"));
        assert!(has_automation_env_in_bytes(b"NFUA_AGENT_READONLY=1"));
        assert!(!has_automation_env_in_bytes(b"NFUA_AGENT_READONLY=0"));
        assert!(!has_automation_env_in_bytes(b"PATH=/usr/bin\0DISPLAY=:120\0"));
    }

    #[test]
    fn test_readonly_gate_blocks_changes() {
        env::set_var("NFUA_ACCOUNTS_READONLY", "1");
        let mut bus = Bus::new(None);
        let why = gate(&mut bus);
        assert!(why.is_some());
        assert!(why.unwrap().contains("NFUA_ACCOUNTS_READONLY"));
        env::remove_var("NFUA_ACCOUNTS_READONLY");
    }

    #[test]
    fn test_automation_tree_stops_cleanly_at_user_systemd_and_fails_closed_otherwise() {
        let tmp = PathBuf::from(format!(
            "/tmp/nfua-rust-lab-accounts-gate-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let p_app = tmp.join("200");
        let p_sd = tmp.join("100");
        fs::create_dir_all(&p_app).unwrap();
        fs::create_dir_all(&p_sd).unwrap();
        fs::write(p_app.join("environ"), b"PATH=/usr/bin\0").unwrap();
        fs::write(p_app.join("stat"), "200 (nfua-accounts) S 100 100 100\n").unwrap();

        // Real systemd --user with unreadable environ stops cleanly
        fs::write(p_sd.join("stat"), "100 (systemd) S 1 100 100\n").unwrap();
        fs::write(p_sd.join("cmdline"), b"/usr/lib/systemd/systemd\0--user\0").unwrap();
        let sd_env = p_sd.join("environ");
        fs::write(&sd_env, b"PATH=/usr/bin\0").unwrap();
        fs::set_permissions(&sd_env, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(!automation_in_tree_in(Some(200), &tmp));

        // Non-systemd unreadable ancestor still fails closed
        fs::write(p_sd.join("stat"), "100 (bash) S 1 100 100\n").unwrap();
        fs::write(p_sd.join("cmdline"), b"/bin/bash\0").unwrap();
        assert!(automation_in_tree_in(Some(200), &tmp));

        // Spoofed cmdline with ppid != 1 still fails closed
        fs::write(p_sd.join("stat"), "100 (systemd) S 50 100 100\n").unwrap();
        fs::write(p_sd.join("cmdline"), b"/usr/lib/systemd/systemd\0--user\0").unwrap();
        assert!(automation_in_tree_in(Some(200), &tmp));

        let _ = fs::set_permissions(&sd_env, fs::Permissions::from_mode(0o600));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_gate_blocks_non_harness_custom_bus_in_automation() {
        let mut bus = Bus::new(Some("unix:path=/tmp/nonexistent-standin-accounts".into()));
        let why = gate(&mut bus);
        assert!(why.is_some());
    }

    #[test]
    fn test_atomic_copy_face_uses_unique_o_excl_temp_and_ignores_stale_fixed_tmp() {
        let tmp = std::env::temp_dir().join(format!("nfua-acct-face-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let src = tmp.join("src.png");
        let dst = tmp.join(".face");
        fs::write(&src, b"PNGDATA").unwrap();
        // Plant a symlink at the old predictable `.face.nfua-accounts.tmp` name: must be untouched!
        let decoy = tmp.join("decoy");
        fs::write(&decoy, b"UNTOUCHED").unwrap();
        std::os::unix::fs::symlink(&decoy, tmp.join(".face.nfua-accounts.tmp")).unwrap();

        atomic_copy_face(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"PNGDATA");
        assert_eq!(fs::read(&decoy).unwrap(), b"UNTOUCHED");
        let _ = fs::remove_dir_all(&tmp);
    }
}
