//! Native `zbus` NetworkManager client, `org.freedesktop.NetworkManager.SecretAgent` D-Bus
//! service, Secret Service keyring client, and strictly fenced mock executor for tests.

use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{compiler_fence, AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use nfua_common_rs::paths;
use zbus::blocking::connection::Builder as BusBuilder;
use zbus::blocking::Connection as BlockingConn;
use zbus::interface;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use crate::state::{
    classify_secret_kind, key_mgmt_for_security, vpn_label, DeviceKind, DeviceState, NetDevice,
    NetState, SecretKeySpec, SecretKind, SecretReply, SecretReq, SecretString, VpnProfile, WifiAp,
    AGENT_OWNED, ALLOW_INTERACTION, NOT_REQUIRED, NOT_SAVED, REQUEST_NEW,
};

pub const AGENT_PATH: &str = "/org/freedesktop/NetworkManager/SecretAgent";
pub const AGENT_IDENTIFIER: &str = "io.github.nfuaos.NetworkAgent1";
pub const TEST_AGENT_BUS_NAME: &str = "io.github.nfuaos.NetworkAgentTest";
const NM_BUS: &str = "org.freedesktop.NetworkManager";
const NM_ROOT: &str = "/org/freedesktop/NetworkManager";
const NM_SETTINGS: &str = "/org/freedesktop/NetworkManager/Settings";
const NM_AGENT_MGR: &str = "/org/freedesktop/NetworkManager/AgentManager";
const NM_IFACE: &str = "org.freedesktop.NetworkManager";
const NM_IFACE_SETTINGS: &str = "org.freedesktop.NetworkManager.Settings";
const NM_IFACE_CONN: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const NM_IFACE_DEV: &str = "org.freedesktop.NetworkManager.Device";
const NM_IFACE_WIFI: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const NM_IFACE_AP: &str = "org.freedesktop.NetworkManager.AccessPoint";
const NM_IFACE_ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const NM_IFACE_AGENT_MGR: &str = "org.freedesktop.NetworkManager.AgentManager";
const DBUS_PROPS: &str = "org.freedesktop.DBus.Properties";
const CAP_VPN_HINTS: u32 = 0x1;

// ---------------------------------------------------------------------------
// Zero-dependency async oneshot so `GetSecrets` never blocks `CancelGetSecrets`
// ---------------------------------------------------------------------------

struct OneshotState<T> {
    value: Option<T>,
    waker: Option<Waker>,
}

pub struct AsyncSender<T> {
    inner: Arc<Mutex<OneshotState<T>>>,
}

impl<T> Clone for AsyncSender<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> AsyncSender<T> {
    pub fn send(&self, val: T) {
        if let Ok(mut g) = self.inner.lock() {
            if g.value.is_none() {
                g.value = Some(val);
                if let Some(w) = g.waker.take() {
                    w.wake();
                }
            }
        }
    }
}

struct AsyncReceiver<T> {
    inner: Arc<Mutex<OneshotState<T>>>,
}

impl<T> Future for AsyncReceiver<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Ok(mut g) = self.inner.lock() {
            if let Some(v) = g.value.take() {
                return Poll::Ready(v);
            }
            g.waker = Some(cx.waker().clone());
        }
        Poll::Pending
    }
}

fn async_oneshot<T>() -> (AsyncSender<T>, AsyncReceiver<T>) {
    let inner = Arc::new(Mutex::new(OneshotState {
        value: None,
        waker: None,
    }));
    (
        AsyncSender {
            inner: Arc::clone(&inner),
        },
        AsyncReceiver { inner },
    )
}

// ---------------------------------------------------------------------------
// Keyring worker: Secret Service calls (which may raise a 120 s unlock prompt) run on ONE
// dedicated, lazily started thread instead of the system-bus executor, so a pending keyring
// prompt never stalls `CancelGetSecrets` / other `GetSecrets` calls. Jobs run in order (a
// `DeleteSecrets` followed by a lookup sees the delete). The idle worker blocks in `recv()`.
// ---------------------------------------------------------------------------

type KeyringJob = Box<dyn FnOnce() + Send + 'static>;

#[derive(Clone, Default)]
pub struct KeyringWorker {
    tx: Arc<Mutex<Option<std::sync::mpsc::Sender<KeyringJob>>>>,
}

impl KeyringWorker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue `job`; returns `false` when the worker thread can't be started.
    fn submit(&self, job: KeyringJob) -> bool {
        let Ok(mut g) = self.tx.lock() else {
            return false;
        };
        if g.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<KeyringJob>();
            let spawned = std::thread::Builder::new()
                .name("nfua-netagent-keyring".into())
                .spawn(move || {
                    for job in rx {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                });
            if spawned.is_err() {
                return false;
            }
            *g = Some(tx);
        }
        match g.as_ref() {
            Some(tx) => tx.send(job).is_ok(),
            None => false,
        }
    }

    /// Run `f` on the worker; the future resolves to `None` if it panicked or never ran.
    fn run<T, F>(&self, f: F) -> AsyncReceiver<Option<T>>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (tx, rx) = async_oneshot::<Option<T>>();
        let tx_job = tx.clone();
        let queued = self.submit(Box::new(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok();
            tx_job.send(r);
        }));
        if !queued {
            tx.send(None);
        }
        rx
    }

    /// Fire-and-forget job (store / delete).
    fn spawn<F: FnOnce() + Send + 'static>(&self, f: F) {
        let _ = self.submit(Box::new(f));
    }
}

// ---------------------------------------------------------------------------
// Shared SecretAgent queue between zbus thread and X11 UI thread
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct SecretQueue {
    pub pending: VecDeque<SecretReq>,
    pub waiters: HashMap<(String, String), AsyncSender<SecretReply>>,
    pub cancelled: Vec<(String, String)>,
    pub saved_count: u64,
    pub deleted_count: u64,
    pub answered_count: u64,
    pub registered: bool,
    pub last_error: String,
    pub wake_fd: i32,
}

/// Hard cap on simultaneously queued interactive secret prompts (prevents unbounded queue DoS).
pub const MAX_PENDING_SECRETS: usize = 16;
/// Maximum time an unanswered interactive secret prompt may stay pending before expiring.
pub const SECRET_PROMPT_TIMEOUT: Duration = Duration::from_secs(120);

/// Volatile zeroization of a mutable byte slice (prevents compiler dead-store elimination).
fn wipe_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Zeroize a `String`'s backing buffer (up to capacity) before dropping it.
fn wipe_string(s: &mut String) {
    let cap = s.capacity();
    if cap > 0 {
        let ptr = s.as_mut_ptr();
        unsafe {
            for i in 0..cap {
                std::ptr::write_volatile(ptr.add(i), 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
    }
    s.clear();
}

/// Strip ASCII/C1 control characters and Unicode bidi override/isolate characters
/// from network names (SSIDs, connection IDs) before displaying them in the UI.
pub fn sanitize_display_name(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            let u = c as u32;
            let is_ctrl = u < 0x20 || u == 0x7f || (0x80..=0x9f).contains(&u);
            let is_bidi = matches!(
                u,
                0x200e | 0x200f | 0x202a..=0x202e | 0x2066..=0x2069 | 0x061c
            );
            !is_ctrl && !is_bidi
        })
        .take(128)
        .collect()
}

struct PromptTimeoutGuard {
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for PromptTimeoutGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.done;
        if let Ok(mut d) = lock.lock() {
            *d = true;
            cvar.notify_one();
        }
    }
}

fn spawn_prompt_timeout(
    q: Arc<Mutex<SecretQueue>>,
    cp: String,
    setting_name: String,
    tx: AsyncSender<SecretReply>,
    timeout: Duration,
) -> PromptTimeoutGuard {
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let done_bg = Arc::clone(&done);
    let _ = std::thread::Builder::new()
        .name("nfua-netagent-timeout".into())
        .spawn(move || {
            let (lock, cvar) = &*done_bg;
            if let Ok(guard) = lock.lock() {
                let Ok((finished, _)) = cvar.wait_timeout_while(guard, timeout, |d| !*d) else {
                    return;
                };
                if *finished {
                    return;
                }
            }
            if let Ok(mut g) = q.lock() {
                let key = (cp.clone(), setting_name.clone());
                if g.waiters.remove(&key).is_some() {
                    g.pending
                        .retain(|r| !(r.conn_path == cp && r.setting_name == setting_name));
                    g.cancelled.push(key);
                    g.wake();
                }
            }
            tx.send(SecretReply::AgentCanceled);
        });
    PromptTimeoutGuard { done }
}

impl SecretQueue {
    pub fn wake(&self) {
        if self.wake_fd >= 0 {
            let b = [1u8];
            unsafe {
                libc::write(self.wake_fd, b.as_ptr() as *const libc::c_void, 1);
            }
        }
    }

    /// Enqueue an interactive secret request, enforcing [`MAX_PENDING_SECRETS`].
    /// Returns `false` if the queue is already full (caller should fail closed).
    pub fn enqueue_capped(&mut self, req: SecretReq, tx: AsyncSender<SecretReply>) -> bool {
        let key = (req.conn_path.clone(), req.setting_name.clone());
        let replacing = self.waiters.contains_key(&key);
        if !replacing && self.pending.len() >= MAX_PENDING_SECRETS {
            return false;
        }
        if let Some(old_tx) = self.waiters.insert(key, tx) {
            old_tx.send(SecretReply::AgentCanceled);
        }
        self.pending
            .retain(|r| !(r.conn_path == req.conn_path && r.setting_name == req.setting_name));
        self.pending.push_back(req);
        self.wake();
        true
    }

    pub fn respond(&mut self, conn_path: &str, setting_name: &str, reply: SecretReply) {
        if matches!(reply, SecretReply::Values { .. }) {
            self.answered_count += 1;
        }
        if let Some(tx) = self
            .waiters
            .remove(&(conn_path.to_string(), setting_name.to_string()))
        {
            tx.send(reply);
        }
    }
}

pub fn is_fenced(test_mode: bool, dry_run: bool) -> bool {
    test_mode
        || dry_run
        || env::var("NFUA_NET_AGENT_TEST").as_deref() == Ok("1")
        || env::var("NFUA_NET_MOCK_FIXTURE").is_ok()
        || env::var("NFUA_NET_DRYRUN").is_ok()
        || paths::in_automation()
}

// ---------------------------------------------------------------------------
// SecretAgent helpers: parsing NM connection dict (a{sa{sv}})
// ---------------------------------------------------------------------------

fn map_str<'a>(
    conn: &'a HashMap<String, HashMap<String, OwnedValue>>,
    section: &str,
    key: &str,
) -> Option<&'a str> {
    conn.get(section)
        .and_then(|m| m.get(key))
        .and_then(|v| <&str>::try_from(v).ok())
}

fn map_u32(
    conn: &HashMap<String, HashMap<String, OwnedValue>>,
    section: &str,
    key: &str,
) -> u32 {
    conn.get(section)
        .and_then(|m| m.get(key))
        .and_then(|v| {
            u32::try_from(v)
                .ok()
                .or_else(|| i32::try_from(v).ok().map(|n| n as u32))
                .or_else(|| u64::try_from(v).ok().map(|n| n as u32))
        })
        .unwrap_or(0)
}

fn map_ssid(conn: &HashMap<String, HashMap<String, OwnedValue>>) -> Option<String> {
    let val = conn.get("802-11-wireless")?.get("ssid")?;
    if let Ok(s) = <&str>::try_from(val) {
        let clean = sanitize_display_name(s);
        return (!clean.is_empty()).then_some(clean);
    }
    if let Ok(bytes) = Vec::<u8>::try_from(val.try_clone().ok()?) {
        if !bytes.is_empty() {
            let clean = sanitize_display_name(&String::from_utf8_lossy(&bytes));
            return (!clean.is_empty()).then_some(clean);
        }
    }
    None
}

fn map_vpn_data(
    conn: &HashMap<String, HashMap<String, OwnedValue>>,
) -> HashMap<String, String> {
    let Some(val) = conn.get("vpn").and_then(|m| m.get("data")) else {
        return HashMap::new();
    };
    val.try_clone()
        .ok()
        .and_then(|v| HashMap::<String, String>::try_from(v).ok())
        .unwrap_or_default()
}

fn map_vpn_secrets(
    conn: &HashMap<String, HashMap<String, OwnedValue>>,
) -> HashMap<String, String> {
    let Some(val) = conn.get("vpn").and_then(|m| m.get("secrets")) else {
        return HashMap::new();
    };
    val.try_clone()
        .ok()
        .and_then(|v| HashMap::<String, String>::try_from(v).ok())
        .unwrap_or_default()
}

const SAVE_SECRET_TABLE: &[(&str, &[(&str, &str)])] = &[
    (
        "802-11-wireless-security",
        &[
            ("psk", "psk-flags"),
            ("wep-key0", "wep-key-flags"),
            ("leap-password", "leap-password-flags"),
        ],
    ),
    (
        "802-1x",
        &[
            ("password", "password-flags"),
            ("private-key-password", "private-key-password-flags"),
            ("pin", "pin-flags"),
        ],
    ),
    ("wireguard", &[("private-key", "private-key-flags")]),
    ("gsm", &[("password", "password-flags"), ("pin", "pin-flags")]),
    ("cdma", &[("password", "password-flags")]),
    ("pppoe", &[("password", "password-flags")]),
];

/// Extract all agent-owned, persistable secrets from a NetworkManager connection dict
/// (`AGENT_OWNED` set and `NOT_SAVED` clear), matching `nfua_network/agent.py::save_secrets`.
pub fn extract_saveable_secrets(
    conn: &HashMap<String, HashMap<String, OwnedValue>>,
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if conn.contains_key("vpn") {
        let data = map_vpn_data(conn);
        let secrets = map_vpn_secrets(conn);
        let mut names: Vec<&String> = secrets.keys().collect();
        names.sort();
        for name in names {
            let val = &secrets[name];
            if val.is_empty() {
                continue;
            }
            let f = data
                .get(&format!("{name}-flags"))
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            if (f & AGENT_OWNED) != 0 && (f & NOT_SAVED) == 0 {
                out.push(("vpn".to_string(), name.clone(), val.clone()));
            }
        }
    }
    for &(setting, rows) in SAVE_SECRET_TABLE {
        if !conn.contains_key(setting) {
            continue;
        }
        for &(key, fkey) in rows {
            let Some(val) = map_str(conn, setting, key) else {
                continue;
            };
            if val.is_empty() {
                continue;
            }
            let f = map_u32(conn, setting, fkey);
            if (f & AGENT_OWNED) != 0 && (f & NOT_SAVED) == 0 {
                out.push((setting.to_string(), key.to_string(), val.to_string()));
            }
        }
    }
    out
}

/// Extract the exact list of agent-owned / not-saved keys NetworkManager is asking for
/// (1:1 parity with `nfua_network/agent.py::needed_keys`).
pub fn extract_needed_keys(
    conn: &HashMap<String, HashMap<String, OwnedValue>>,
    setting: &str,
    hints: &[String],
) -> Vec<SecretKeySpec> {
    let mut out = Vec::new();
    if setting == "vpn" {
        let data = map_vpn_data(conn);
        let mut names: Vec<String> = hints
            .iter()
            .filter(|h| !h.is_empty() && !h.starts_with("x-"))
            .cloned()
            .collect();
        if names.is_empty() {
            for k in data.keys() {
                if let Some(stem) = k.strip_suffix("-flags") {
                    if !stem.is_empty() {
                        names.push(stem.to_string());
                    }
                }
            }
            names.sort();
        }
        if names.is_empty() {
            names.push("password".to_string());
        }
        for n in names {
            let f = data
                .get(&format!("{n}-flags"))
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(AGENT_OWNED);
            if (f & NOT_REQUIRED) != 0 || (f & (AGENT_OWNED | NOT_SAVED)) == 0 {
                continue;
            }
            out.push(SecretKeySpec {
                label: vpn_label(&n),
                key: n,
                flags: f,
            });
        }
        return out;
    }

    let table: &[(&str, &str, &str)] = match setting {
        "802-11-wireless-security" => {
            let km = map_str(conn, setting, "key-mgmt").unwrap_or("wpa-psk");
            match km {
                "none" => &[("wep-key0", "wep-key-flags", "Network security key")],
                "ieee8021x" => &[("leap-password", "leap-password-flags", "Password")],
                _ => &[("psk", "psk-flags", "Network security key")],
            }
        }
        "802-1x" => &[
            ("password", "password-flags", "Password"),
            ("private-key-password", "private-key-password-flags", "Private key password"),
            ("pin", "pin-flags", "PIN"),
        ],
        "wireguard" => &[("private-key", "private-key-flags", "Private key")],
        "gsm" => &[("password", "password-flags", "Password"), ("pin", "pin-flags", "PIN")],
        "cdma" | "pppoe" => &[("password", "password-flags", "Password")],
        _ => &[("psk", "psk-flags", "Password")],
    };

    for &(key, fkey, label) in table {
        // Default to AGENT_OWNED when flags key is omitted in lightweight test requests
        let has_flag_key = conn
            .get(setting)
            .map(|m| m.contains_key(fkey))
            .unwrap_or(false);
        let f = if has_flag_key {
            map_u32(conn, setting, fkey)
        } else {
            AGENT_OWNED
        };
        if (f & NOT_REQUIRED) != 0 || (f & (AGENT_OWNED | NOT_SAVED)) == 0 {
            continue;
        }
        out.push(SecretKeySpec {
            key: key.to_string(),
            flags: f,
            label: label.to_string(),
        });
    }

    let named: Vec<&String> = hints.iter().filter(|h| !h.starts_with("x-")).collect();
    if !named.is_empty() {
        let filtered: Vec<SecretKeySpec> = out
            .iter()
            .filter(|k| named.iter().any(|h| h.as_str() == k.key))
            .cloned()
            .collect();
        if !filtered.is_empty() {
            return filtered;
        }
    }
    out
}

fn build_secret_reply_map(
    setting: &str,
    mut values: HashMap<String, SecretString>,
) -> HashMap<String, HashMap<String, OwnedValue>> {
    let mut outer = HashMap::new();
    let mut inner: HashMap<String, OwnedValue> = HashMap::new();
    if setting == "vpn" {
        let mut secs: HashMap<String, String> = HashMap::new();
        for (k, mut v) in values.drain() {
            secs.insert(k, v.take_into_string());
        }
        let borrowed: HashMap<&str, &str> = secs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let ov_res = OwnedValue::try_from(Value::from(borrowed));
        for (_, mut s) in secs.drain() {
            wipe_string(&mut s);
        }
        if let Ok(ov) = ov_res {
            inner.insert("secrets".to_string(), ov);
        }
        outer.insert("vpn".to_string(), inner);
    } else {
        for (k, mut v) in values.drain() {
            let mut plain = v.take_into_string();
            let ov_res = OwnedValue::try_from(Value::from(plain.as_str()));
            wipe_string(&mut plain);
            if let Ok(ov) = ov_res {
                inner.insert(k, ov);
            }
        }
        outer.insert(setting.to_string(), inner);
    }
    outer
}

// ---------------------------------------------------------------------------
// Secret Service (org.freedesktop.secrets) lightweight client (only on-demand)
// ---------------------------------------------------------------------------

const SECRET_BUS: &str = "org.freedesktop.secrets";
const SECRET_ROOT: &str = "/org/freedesktop/secrets";
const SECRET_DEFAULT_COLL: &str = "/org/freedesktop/secrets/aliases/default";
const SECRET_IFACE_SERVICE: &str = "org.freedesktop.Secret.Service";
const SECRET_IFACE_COLLECTION: &str = "org.freedesktop.Secret.Collection";
const SECRET_IFACE_ITEM: &str = "org.freedesktop.Secret.Item";
const SECRET_IFACE_PROMPT: &str = "org.freedesktop.Secret.Prompt";
const SECRET_IFACE_SESSION: &str = "org.freedesktop.Secret.Session";

/// RAII guard that always calls `org.freedesktop.Secret.Session.Close` on drop.
struct SecretSessionGuard<'a> {
    conn: &'a BlockingConn,
    path: OwnedObjectPath,
}

impl Drop for SecretSessionGuard<'_> {
    fn drop(&mut self) {
        let _ = self.conn.call_method(
            Some(SECRET_BUS),
            self.path.as_str(),
            Some(SECRET_IFACE_SESSION),
            "Close",
            &(),
        );
    }
}

/// Run a Secret Service `Prompt` object and wait for its `Completed(bool, v)` signal.
/// Returns `true` if the prompt succeeded (not dismissed), `false` otherwise.
fn keyring_run_prompt(conn: &BlockingConn, prompt_path: &ObjectPath<'_>) -> bool {
    if prompt_path.as_str() == "/" || prompt_path.as_str().is_empty() {
        return true;
    }
    let Ok(proxy) = zbus::blocking::Proxy::new(
        conn,
        SECRET_BUS,
        prompt_path.clone(),
        SECRET_IFACE_PROMPT,
    ) else {
        return false;
    };
    let Ok(mut sigs) = proxy.receive_signal("Completed") else {
        return false;
    };
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    std::thread::spawn(move || {
        if let Some(msg) = sigs.next() {
            let ok = msg
                .body()
                .deserialize::<(bool, OwnedValue)>()
                .map(|(dismissed, _)| !dismissed)
                .unwrap_or(false);
            let _ = tx.send(ok);
        }
    });
    if conn
        .call_method(
            Some(SECRET_BUS),
            prompt_path.clone(),
            Some(SECRET_IFACE_PROMPT),
            "Prompt",
            &("",),
        )
        .is_err()
    {
        return false;
    }
    if let Ok(ok) = rx.recv_timeout(Duration::from_secs(120)) {
        return ok;
    }
    // Timed out: dismiss the prompt so it emits `Completed(dismissed)` and the signal thread
    // above returns instead of staying blocked forever.
    let _ = conn.call_method(
        Some(SECRET_BUS),
        prompt_path.clone(),
        Some(SECRET_IFACE_PROMPT),
        "Dismiss",
        &(),
    );
    let _ = rx.recv_timeout(Duration::from_secs(2));
    false
}

/// Search Secret Service items and unlock any locked matches via `Service.Unlock` (+ `Prompt`).
fn keyring_search_unlocked(
    conn: &BlockingConn,
    attrs: &HashMap<&str, &str>,
) -> Vec<OwnedObjectPath> {
    let Ok(rep) = conn.call_method(
        Some(SECRET_BUS),
        SECRET_ROOT,
        Some(SECRET_IFACE_SERVICE),
        "SearchItems",
        &(attrs,),
    ) else {
        return Vec::new();
    };
    let Ok((mut unlocked, locked)): Result<(Vec<OwnedObjectPath>, Vec<OwnedObjectPath>), _> =
        rep.body().deserialize()
    else {
        return Vec::new();
    };
    if !locked.is_empty() {
        let locked_refs: Vec<ObjectPath<'_>> = locked.iter().map(|p| p.as_ref()).collect();
        if let Ok(urep) = conn.call_method(
            Some(SECRET_BUS),
            SECRET_ROOT,
            Some(SECRET_IFACE_SERVICE),
            "Unlock",
            &(locked_refs,),
        ) {
            if let Ok((more, prompt)) =
                urep.body().deserialize::<(Vec<OwnedObjectPath>, OwnedObjectPath)>()
            {
                if prompt.as_str() != "/" {
                    if keyring_run_prompt(conn, &prompt.as_ref()) {
                        unlocked.extend(locked);
                    } else {
                        unlocked.extend(more);
                    }
                } else {
                    unlocked.extend(more);
                }
            }
        }
    }
    unlocked
}

fn keyring_lookup(uuid: &str, setting: &str, key: &str, fenced: bool) -> Option<SecretString> {
    if fenced || uuid.is_empty() {
        return None;
    }
    let conn = BlockingConn::session().ok()?;
    let (_out, session_path): (OwnedValue, OwnedObjectPath) = conn
        .call_method(
            Some(SECRET_BUS),
            SECRET_ROOT,
            Some(SECRET_IFACE_SERVICE),
            "OpenSession",
            &("plain", Value::from("")),
        )
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    let session = SecretSessionGuard {
        conn: &conn,
        path: session_path,
    };
    let mut attrs: HashMap<&str, &str> = HashMap::new();
    attrs.insert("xdg:schema", "org.freedesktop.NetworkManager.Connection");
    attrs.insert("connection-uuid", uuid);
    attrs.insert("setting-name", setting);
    attrs.insert("setting-key", key);
    let items = keyring_search_unlocked(&conn, &attrs);
    let first = items.first()?;
    let secret_tuple: (OwnedObjectPath, Vec<u8>, Vec<u8>, String) = conn
        .call_method(
            Some(SECRET_BUS),
            first.as_str(),
            Some(SECRET_IFACE_ITEM),
            "GetSecret",
            &(session.path.as_ref(),),
        )
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    let s = match String::from_utf8(secret_tuple.2) {
        Ok(s) => s,
        Err(e) => {
            let mut raw = e.into_bytes();
            wipe_bytes(&mut raw);
            return None;
        }
    };
    Some(SecretString::from_string(s))
}

fn keyring_store(uuid: &str, setting: &str, key: &str, value: &str, label: &str, fenced: bool) {
    if fenced || uuid.is_empty() || value.is_empty() {
        return;
    }
    let Ok(conn) = BlockingConn::session() else {
        return;
    };
    let Ok(rep) = conn.call_method(
        Some(SECRET_BUS),
        SECRET_ROOT,
        Some(SECRET_IFACE_SERVICE),
        "OpenSession",
        &("plain", Value::from("")),
    ) else {
        return;
    };
    let Ok((_out, session_path)): Result<(OwnedValue, OwnedObjectPath), _> =
        rep.body().deserialize()
    else {
        return;
    };
    let session = SecretSessionGuard {
        conn: &conn,
        path: session_path,
    };
    let mut attrs: HashMap<String, String> = HashMap::new();
    attrs.insert(
        "xdg:schema".into(),
        "org.freedesktop.NetworkManager.Connection".into(),
    );
    attrs.insert("connection-uuid".into(), uuid.into());
    attrs.insert("setting-name".into(), setting.into());
    attrs.insert("setting-key".into(), key.into());

    let mut props: HashMap<&str, Value<'_>> = HashMap::new();
    props.insert("org.freedesktop.Secret.Item.Label", Value::from(label));
    props.insert(
        "org.freedesktop.Secret.Item.Attributes",
        Value::from(attrs),
    );
    let mut secret_bytes = value.as_bytes().to_vec();
    let secret = (
        session.path.as_ref(),
        Vec::<u8>::new(),
        secret_bytes.as_slice(),
        "text/plain",
    );
    let crep = conn.call_method(
        Some(SECRET_BUS),
        SECRET_DEFAULT_COLL,
        Some(SECRET_IFACE_COLLECTION),
        "CreateItem",
        &(props, secret, true),
    );
    wipe_bytes(&mut secret_bytes);
    if let Ok(crep) = crep {
        if let Ok((item, prompt)) =
            crep.body().deserialize::<(OwnedObjectPath, OwnedObjectPath)>()
        {
            if item.as_str() == "/" && prompt.as_str() != "/" {
                let _ = keyring_run_prompt(&conn, &prompt.as_ref());
            }
        }
    }
}

fn keyring_delete(uuid: &str, fenced: bool) {
    if fenced || uuid.is_empty() {
        return;
    }
    let Ok(conn) = BlockingConn::session() else {
        return;
    };
    let mut attrs: HashMap<&str, &str> = HashMap::new();
    attrs.insert("xdg:schema", "org.freedesktop.NetworkManager.Connection");
    attrs.insert("connection-uuid", uuid);
    for item in keyring_search_unlocked(&conn, &attrs) {
        if let Ok(drep) = conn.call_method(
            Some(SECRET_BUS),
            item.as_str(),
            Some(SECRET_IFACE_ITEM),
            "Delete",
            &(),
        ) {
            if let Ok(prompt) = drep.body().deserialize::<OwnedObjectPath>() {
                if prompt.as_str() != "/" {
                    let _ = keyring_run_prompt(&conn, &prompt.as_ref());
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// org.freedesktop.NetworkManager.SecretAgent D-Bus interface
// ---------------------------------------------------------------------------

pub struct NetSecretAgent {
    pub q: Arc<Mutex<SecretQueue>>,
    pub fenced: bool,
    pub keyring: KeyringWorker,
}

/// Pure fail-closed check verifying that a `SecretAgent` D-Bus caller is genuinely the
/// `org.freedesktop.NetworkManager` daemon:
/// - Production (`allow_fenced_uid = None`): requires `sender == nm_owner` AND `caller_uid == 0`.
/// - Fenced isolated test session bus (`allow_fenced_uid = Some(own_uid)`): still requires
///   `caller_uid == own_uid` (or 0) AND, whenever `org.freedesktop.NetworkManager` is owned on
///   that bus, `sender == nm_owner`.
pub fn validate_nm_sender_identity(
    sender: Option<&str>,
    nm_owner: Option<&str>,
    caller_uid: Option<u32>,
    allow_fenced_uid: Option<u32>,
) -> Result<(), &'static str> {
    let Some(snd) = sender.filter(|s| !s.is_empty()) else {
        return Err("missing D-Bus sender");
    };
    let owner = nm_owner.filter(|s| !s.is_empty());
    match allow_fenced_uid {
        None => {
            let Some(nm) = owner else {
                return Err("NetworkManager D-Bus owner unavailable");
            };
            if snd != nm {
                return Err("caller is not org.freedesktop.NetworkManager");
            }
            if caller_uid != Some(0) {
                return Err("caller UID is not root");
            }
            Ok(())
        }
        Some(own_uid) => {
            if let Some(nm) = owner {
                if snd != nm {
                    return Err("caller is not org.freedesktop.NetworkManager");
                }
            }
            if caller_uid != Some(0) && caller_uid != Some(own_uid) {
                return Err("caller UID is not authorized on fenced test bus");
            }
            Ok(())
        }
    }
}

async fn verify_nm_sender(
    conn: &zbus::Connection,
    hdr: &zbus::message::Header<'_>,
    fenced: bool,
) -> zbus::fdo::Result<()> {
    let sender = hdr.sender().map(|s| s.as_str());
    let nm_owner: Option<String> = match conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &(NM_BUS,),
        )
        .await
    {
        Ok(reply) => reply.body().deserialize::<String>().ok(),
        Err(_) => None,
    };
    let caller_uid: Option<u32> = match sender {
        Some(snd) if !snd.is_empty() => match conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixUser",
                &(snd,),
            )
            .await
        {
            Ok(reply) => reply.body().deserialize::<u32>().ok(),
            Err(_) => None,
        },
        _ => None,
    };
    let allow_own_uid = if fenced {
        Some(unsafe { libc::geteuid() })
    } else {
        None
    };
    validate_nm_sender_identity(sender, nm_owner.as_deref(), caller_uid, allow_own_uid)
        .map_err(|why| zbus::fdo::Error::AccessDenied(why.into()))
}

#[interface(name = "org.freedesktop.NetworkManager.SecretAgent")]
impl NetSecretAgent {
    #[allow(clippy::too_many_arguments)]
    async fn get_secrets(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        connection: HashMap<String, HashMap<String, OwnedValue>>,
        connection_path: ObjectPath<'_>,
        setting_name: String,
        hints: Vec<String>,
        flags: u32,
    ) -> zbus::fdo::Result<HashMap<String, HashMap<String, OwnedValue>>> {
        verify_nm_sender(conn, &hdr, self.fenced).await?;
        let keys = extract_needed_keys(&connection, &setting_name, &hints);
        if keys.is_empty() {
            return Ok(HashMap::new());
        }

        let conn_id_raw = map_str(&connection, "connection", "id").unwrap_or("Protected Network");
        let conn_id = {
            let s = sanitize_display_name(conn_id_raw);
            if s.is_empty() {
                "Protected Network".to_string()
            } else {
                s
            }
        };
        let uuid = map_str(&connection, "connection", "uuid")
            .unwrap_or("")
            .to_string();
        let conn_type = map_str(&connection, "connection", "type")
            .unwrap_or("")
            .to_string();
        let kind = classify_secret_kind(&conn_type, &setting_name);
        let display_name = if kind == SecretKind::Wifi {
            map_ssid(&connection).unwrap_or_else(|| conn_id.clone())
        } else {
            conn_id.clone()
        };
        let username = if setting_name == "vpn" {
            map_vpn_data(&connection)
                .get("username")
                .cloned()
                .unwrap_or_default()
        } else if setting_name == "802-1x" {
            map_str(&connection, "802-1x", "identity")
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        };

        // 1. Keyring lookup first unless NM asked for a brand-new password (REQUEST_NEW)
        if (flags & REQUEST_NEW) == 0 && !self.fenced {
            let wanted: Vec<String> = keys
                .iter()
                .filter(|k| (k.flags & NOT_SAVED) == 0)
                .map(|k| k.key.clone())
                .collect();
            let (lk_uuid, lk_setting) = (uuid.clone(), setting_name.clone());
            let found: HashMap<String, SecretString> = self
                .keyring
                .run(move || {
                    let mut found = HashMap::new();
                    for key in wanted {
                        if let Some(sec) = keyring_lookup(&lk_uuid, &lk_setting, &key, false) {
                            found.insert(key, sec);
                        }
                    }
                    found
                })
                .await
                .unwrap_or_default();
            if keys.iter().all(|k| found.contains_key(&k.key)) {
                if let Ok(mut g) = self.q.lock() {
                    g.answered_count += 1;
                }
                return Ok(build_secret_reply_map(&setting_name, found));
            }
        }

        if (flags & ALLOW_INTERACTION) == 0 {
            return Err(zbus::fdo::Error::Failed(
                "org.freedesktop.NetworkManager.SecretAgent.NoSecrets: interaction not allowed"
                    .into(),
            ));
        }

        let (tx, rx) = async_oneshot::<SecretReply>();
        let cp = connection_path.to_string();
        let req = SecretReq {
            conn_path: cp.clone(),
            setting_name: setting_name.clone(),
            id: conn_id.clone(),
            display_name,
            kind,
            username,
            keys: keys.clone(),
            retry: (flags & REQUEST_NEW) != 0,
        };

        let enqueued = if let Ok(mut g) = self.q.lock() {
            g.enqueue_capped(req, tx.clone())
        } else {
            false
        };
        if !enqueued {
            return Err(zbus::fdo::Error::Failed(
                "org.freedesktop.NetworkManager.SecretAgent.AgentCanceled: secret prompt queue full"
                    .into(),
            ));
        }
        let _timeout_guard = spawn_prompt_timeout(
            Arc::clone(&self.q),
            cp,
            setting_name.clone(),
            tx,
            SECRET_PROMPT_TIMEOUT,
        );

        // Await UI response without blocking zbus dispatch (so CancelGetSecrets runs immediately!)
        match rx.await {
            SecretReply::Values { values, remember } => {
                if remember && !self.fenced {
                    let to_store: Vec<(String, SecretString)> = keys
                        .iter()
                        .filter(|k| (k.flags & NOT_SAVED) == 0)
                        .filter_map(|k| values.get(&k.key).map(|v| (k.key.clone(), v.clone())))
                        .collect();
                    if !to_store.is_empty() {
                        let sn = setting_name.clone();
                        self.keyring.spawn(move || {
                            for (key, sec) in to_store {
                                let lbl = format!("Network secret for {conn_id}/{sn}/{key}");
                                keyring_store(&uuid, &sn, &key, sec.as_str(), &lbl, false);
                            }
                        });
                    }
                }
                Ok(build_secret_reply_map(&setting_name, values))
            }
            SecretReply::UserCanceled => Err(zbus::fdo::Error::Failed(
                "org.freedesktop.NetworkManager.SecretAgent.UserCanceled".into(),
            )),
            SecretReply::AgentCanceled => Err(zbus::fdo::Error::Failed(
                "org.freedesktop.NetworkManager.SecretAgent.AgentCanceled".into(),
            )),
        }
    }

    async fn cancel_get_secrets(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        connection_path: ObjectPath<'_>,
        setting_name: String,
    ) -> zbus::fdo::Result<()> {
        verify_nm_sender(conn, &hdr, self.fenced).await?;
        let cp = connection_path.to_string();
        if let Ok(mut g) = self.q.lock() {
            if let Some(tx) = g.waiters.remove(&(cp.clone(), setting_name.clone())) {
                tx.send(SecretReply::AgentCanceled);
            }
            g.cancelled.push((cp, setting_name));
            g.wake();
        }
        Ok(())
    }

    async fn save_secrets(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        connection: HashMap<String, HashMap<String, OwnedValue>>,
        _connection_path: ObjectPath<'_>,
    ) -> zbus::fdo::Result<()> {
        verify_nm_sender(conn, &hdr, self.fenced).await?;
        let uuid = map_str(&connection, "connection", "uuid").unwrap_or("").to_string();
        let cid = map_str(&connection, "connection", "id").unwrap_or("Network").to_string();
        if !self.fenced && !uuid.is_empty() {
            let to_store: Vec<(String, String, SecretString)> = extract_saveable_secrets(&connection)
                .into_iter()
                .map(|(setting, key, val)| (setting, key, SecretString::from_string(val)))
                .collect();
            if !to_store.is_empty() {
                self.keyring.spawn(move || {
                    for (setting, key, sec) in to_store {
                        let lbl = format!("Network secret for {cid}/{setting}/{key}");
                        keyring_store(&uuid, &setting, &key, sec.as_str(), &lbl, false);
                    }
                });
            }
        }
        if let Ok(mut g) = self.q.lock() {
            g.saved_count += 1;
        }
        Ok(())
    }

    async fn delete_secrets(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        connection: HashMap<String, HashMap<String, OwnedValue>>,
        _connection_path: ObjectPath<'_>,
    ) -> zbus::fdo::Result<()> {
        verify_nm_sender(conn, &hdr, self.fenced).await?;
        let uuid = map_str(&connection, "connection", "uuid").unwrap_or("").to_string();
        if !self.fenced && !uuid.is_empty() {
            self.keyring.spawn(move || keyring_delete(&uuid, false));
        }
        if let Ok(mut g) = self.q.lock() {
            g.deleted_count += 1;
        }
        Ok(())
    }
}

fn register_agent_with_nm(bus: &BlockingConn, queue: &Arc<Mutex<SecretQueue>>) -> bool {
    match bus.call_method(
        Some(NM_BUS),
        NM_AGENT_MGR,
        Some(NM_IFACE_AGENT_MGR),
        "RegisterWithCapabilities",
        &(AGENT_IDENTIFIER, CAP_VPN_HINTS),
    ) {
        Ok(_) => {
            if let Ok(mut g) = queue.lock() {
                g.registered = true;
                g.last_error.clear();
            }
            true
        }
        Err(e) => {
            if let Ok(mut g) = queue.lock() {
                g.registered = false;
                g.last_error = e.to_string();
            }
            false
        }
    }
}

/// Handle of the background SecretAgent thread (see [`spawn_agent_thread`]).
pub struct AgentThread {
    handle: std::thread::JoinHandle<()>,
    done: std::sync::mpsc::Receiver<()>,
    stop: &'static AtomicBool,
}

impl AgentThread {
    /// Ask the agent thread to unregister from NetworkManager and wait up to `wait` for it.
    pub fn shutdown(self, wait: Duration) {
        self.stop.store(true, Ordering::SeqCst);
        self.handle.thread().unpark();
        // The thread drops its sender on exit, so this returns as soon as it is done.
        let _ = self.done.recv_timeout(wait);
    }
}

/// Spawn the background `zbus` SecretAgent thread.
/// In fenced/test mode, connects ONLY to the isolated session bus (`DBUS_SESSION_BUS_ADDRESS`).
/// The idle thread is parked (zero wakeups); [`AgentThread::shutdown`] wakes it to unregister.
pub fn spawn_agent_thread(
    queue: Arc<Mutex<SecretQueue>>,
    dbus_ready: Arc<AtomicBool>,
    stop: &'static AtomicBool,
    fenced: bool,
) -> Option<AgentThread> {
    let (done_tx, done) = std::sync::mpsc::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("nfua-netagent-dbus".into())
        .spawn(move || {
            let _done_tx = done_tx;
            let builder = if fenced {
                BusBuilder::session()
            } else {
                BusBuilder::system()
            };
            let Ok(b1) = builder else {
                return;
            };
            let Ok(b2) = b1.serve_at(
                AGENT_PATH,
                NetSecretAgent {
                    q: Arc::clone(&queue),
                    fenced,
                    keyring: KeyringWorker::new(),
                },
            ) else {
                return;
            };
            let Ok(bus) = b2.build() else {
                return;
            };

            if fenced {
                let _ = bus.request_name(TEST_AGENT_BUS_NAME);
                if let Ok(mut g) = queue.lock() {
                    g.registered = true;
                }
            } else {
                register_agent_with_nm(&bus, &queue);
                // Watch org.freedesktop.DBus NameOwnerChanged for NetworkManager restarts
                // so we automatically re-call RegisterWithCapabilities when NM comes back.
                let watch_bus = bus.clone();
                let watch_q = Arc::clone(&queue);
                std::thread::spawn(move || {
                    let Ok(dbus_proxy) = zbus::blocking::Proxy::new(
                        &watch_bus,
                        "org.freedesktop.DBus",
                        "/org/freedesktop/DBus",
                        "org.freedesktop.DBus",
                    ) else {
                        return;
                    };
                    let Ok(mut sigs) =
                        dbus_proxy.receive_signal_with_args("NameOwnerChanged", &[(0, NM_BUS)])
                    else {
                        return;
                    };
                    for msg in &mut sigs {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let Ok((name, _old_owner, new_owner)) =
                            msg.body().deserialize::<(String, String, String)>()
                        else {
                            continue;
                        };
                        if name != NM_BUS {
                            continue;
                        }
                        if !new_owner.is_empty() {
                            std::thread::sleep(Duration::from_millis(500));
                            if !stop.load(Ordering::Relaxed) {
                                register_agent_with_nm(&watch_bus, &watch_q);
                            }
                        } else if let Ok(mut g) = watch_q.lock() {
                            g.registered = false;
                            for (_, tx) in g.waiters.drain() {
                                tx.send(SecretReply::AgentCanceled);
                            }
                            g.wake();
                        }
                    }
                });
            }

            dbus_ready.store(true, Ordering::Relaxed);
            // zbus serves the agent on its own executor thread; this one just waits for shutdown.
            while !stop.load(Ordering::SeqCst) {
                std::thread::park();
            }

            if !fenced {
                let _ = bus.call_method(
                    Some(NM_BUS),
                    NM_AGENT_MGR,
                    Some(NM_IFACE_AGENT_MGR),
                    "Unregister",
                    &(),
                );
            }
            if let Ok(mut g) = queue.lock() {
                for (_, tx) in g.waiters.drain() {
                    tx.send(SecretReply::AgentCanceled);
                }
                g.registered = false;
            }
        });
    spawned.ok().map(|handle| AgentThread { handle, done, stop })
}

// ---------------------------------------------------------------------------
// Native zbus NetworkManager State Reader (zero nmcli subprocesses!)
// ---------------------------------------------------------------------------

fn get_prop<T>(conn: &BlockingConn, path: &str, iface: &str, prop: &str) -> Option<T>
where
    T: TryFrom<OwnedValue>,
{
    let rep = conn
        .call_method(Some(NM_BUS), path, Some(DBUS_PROPS), "Get", &(iface, prop))
        .ok()?;
    let val: OwnedValue = rep.body().deserialize().ok()?;
    T::try_from(val).ok()
}

fn read_rfkill_airplane() -> Option<bool> {
    let dir = Path::new("/sys/class/rfkill");
    let entries = fs::read_dir(dir).ok()?;
    let mut saw_any = false;
    let mut all_soft = true;
    for ent in entries.flatten() {
        let p = ent.path();
        let kind = fs::read_to_string(p.join("type")).unwrap_or_default();
        let k = kind.trim();
        if !matches!(k, "wlan" | "bluetooth" | "wwan") {
            continue;
        }
        saw_any = true;
        let soft = fs::read_to_string(p.join("soft")).unwrap_or_default();
        if soft.trim() != "1" {
            all_soft = false;
        }
    }
    if saw_any {
        Some(all_soft)
    } else {
        None
    }
}

fn security_from_flags(flags: u32, wpa: u32, rsn: u32) -> (bool, String) {
    let km = wpa | rsn;
    if (km & (0x200 | 0x2000)) != 0 {
        (true, "WPA2-EAP".into())
    } else if (rsn & 0x400) != 0 && (km & 0x100) == 0 {
        (true, "WPA3".into())
    } else if (rsn & 0x400) != 0 && (km & 0x100) != 0 {
        (true, "WPA2 WPA3".into())
    } else if (km & 0x100) != 0 {
        (true, "WPA2".into())
    } else if (flags & 0x1) != 0 {
        (true, "WEP".into())
    } else {
        (false, String::new())
    }
}

pub fn read_live_nm_state() -> NetState {
    let mut st = NetState::default();
    let Ok(conn) = BlockingConn::system() else {
        return st;
    };

    let Some(conn_code) = get_prop::<u32>(&conn, NM_ROOT, NM_IFACE, "Connectivity") else {
        return st;
    };
    st.ok = true;
    st.connectivity = match conn_code {
        1 => "none",
        2 => "portal",
        3 => "limited",
        4 => "full",
        _ => "unknown",
    }
    .to_string();
    st.wifi_on = get_prop::<bool>(&conn, NM_ROOT, NM_IFACE, "WirelessEnabled").unwrap_or(false);
    st.wwan_on = get_prop::<bool>(&conn, NM_ROOT, NM_IFACE, "WwanEnabled").unwrap_or(false);
    st.airplane = read_rfkill_airplane().unwrap_or(!st.wifi_on && !st.wwan_on);

    // Active connections map: active_path -> (id, uuid, conn_path, state)
    let mut active_info: HashMap<String, (String, String, String, u32)> = HashMap::new();
    if let Some(actives) =
        get_prop::<Vec<OwnedObjectPath>>(&conn, NM_ROOT, NM_IFACE, "ActiveConnections")
    {
        for ap in actives {
            let ap_str = ap.as_str().to_string();
            let id = get_prop::<String>(&conn, &ap_str, NM_IFACE_ACTIVE, "Id").unwrap_or_default();
            let uuid =
                get_prop::<String>(&conn, &ap_str, NM_IFACE_ACTIVE, "Uuid").unwrap_or_default();
            let cpath = get_prop::<OwnedObjectPath>(&conn, &ap_str, NM_IFACE_ACTIVE, "Connection")
                .map(|o| o.as_str().to_string())
                .unwrap_or_default();
            let state = get_prop::<u32>(&conn, &ap_str, NM_IFACE_ACTIVE, "State").unwrap_or(0);
            active_info.insert(ap_str, (id, uuid, cpath, state));
        }
    }

    // Saved connection profiles (Wi-Fi known list + VPN/WireGuard profiles)
    // ssid -> (profile_path, uuid, autoconnect)
    let mut wifi_profiles: HashMap<String, (String, String, bool)> = HashMap::new();
    if let Ok(rep) = conn.call_method(
        Some(NM_BUS),
        NM_SETTINGS,
        Some(NM_IFACE_SETTINGS),
        "ListConnections",
        &(),
    ) {
        if let Ok(paths) = rep.body().deserialize::<Vec<OwnedObjectPath>>() {
            for p in paths {
                let p_str = p.as_str().to_string();
                let Ok(srep) = conn.call_method(
                    Some(NM_BUS),
                    p_str.as_str(),
                    Some(NM_IFACE_CONN),
                    "GetSettings",
                    &(),
                ) else {
                    continue;
                };
                let Ok(settings) =
                    srep.body()
                        .deserialize::<HashMap<String, HashMap<String, OwnedValue>>>()
                else {
                    continue;
                };
                let ctype = map_str(&settings, "connection", "type").unwrap_or("");
                let cid = map_str(&settings, "connection", "id").unwrap_or("");
                let uuid = map_str(&settings, "connection", "uuid").unwrap_or("");
                let autoconnect = settings
                    .get("connection")
                    .and_then(|m| m.get("autoconnect"))
                    .and_then(|v| bool::try_from(v).ok())
                    .unwrap_or(true);
                if ctype == "802-11-wireless" {
                    let ssid = map_ssid(&settings).unwrap_or_else(|| cid.to_string());
                    if !ssid.is_empty() {
                        st.known.insert(ssid.clone());
                        wifi_profiles
                            .entry(ssid)
                            .or_insert((p_str, uuid.to_string(), autoconnect));
                    }
                } else if matches!(ctype, "vpn" | "wireguard") && !cid.is_empty() {
                    let act = active_info.iter().find(|(_, (_, au, ac, _))| {
                        (!uuid.is_empty() && au == uuid) || ac == &p_str
                    });
                    let (active_path, active, state_s) = match act {
                        Some((ap, (_, _, _, st_code))) => (
                            ap.clone(),
                            *st_code == 2,
                            match *st_code {
                                1 => "activating",
                                2 => "activated",
                                3 => "deactivating",
                                _ => "",
                            }
                            .to_string(),
                        ),
                        None => (String::new(), false, String::new()),
                    };
                    st.vpns.push(VpnProfile {
                        name: cid.to_string(),
                        kind: ctype.to_string(),
                        uuid: uuid.to_string(),
                        path: p_str,
                        active_path,
                        active,
                        state: state_s,
                    });
                }
            }
        }
    }

    // Devices & Wi-Fi APs
    let mut best_aps: HashMap<String, WifiAp> = HashMap::new();
    if let Some(devs) = get_prop::<Vec<OwnedObjectPath>>(&conn, NM_ROOT, NM_IFACE, "Devices") {
        for dev in devs {
            let dpath = dev.as_str().to_string();
            let dtype = get_prop::<u32>(&conn, &dpath, NM_IFACE_DEV, "DeviceType").unwrap_or(0);
            let kind = match dtype {
                1 => DeviceKind::Ethernet,
                2 => DeviceKind::Wifi,
                _ => continue,
            };
            if kind == DeviceKind::Wifi {
                st.wifi_hw = true;
            }
            let iface =
                get_prop::<String>(&conn, &dpath, NM_IFACE_DEV, "Interface").unwrap_or_default();
            let state_code = get_prop::<u32>(&conn, &dpath, NM_IFACE_DEV, "State").unwrap_or(0);
            let active_conn_path =
                get_prop::<OwnedObjectPath>(&conn, &dpath, NM_IFACE_DEV, "ActiveConnection")
                    .map(|o| o.as_str().to_string())
                    .filter(|s| s != "/")
                    .unwrap_or_default();
            let conn_name = active_info
                .get(&active_conn_path)
                .map(|(id, _, _, _)| id.clone())
                .unwrap_or_default();

            st.devices.push(NetDevice {
                iface: iface.clone(),
                kind,
                state: DeviceState::from_nm_state(state_code),
                connection: conn_name,
                path: dpath.clone(),
            });

            if kind == DeviceKind::Wifi && st.wifi_on {
                let active_ap =
                    get_prop::<OwnedObjectPath>(&conn, &dpath, NM_IFACE_WIFI, "ActiveAccessPoint")
                        .map(|o| o.as_str().to_string())
                        .unwrap_or_default();
                let ap_paths = conn
                    .call_method(
                        Some(NM_BUS),
                        dpath.as_str(),
                        Some(NM_IFACE_WIFI),
                        "GetAllAccessPoints",
                        &(),
                    )
                    .ok()
                    .and_then(|r| r.body().deserialize::<Vec<OwnedObjectPath>>().ok())
                    .unwrap_or_default();
                for ap_obj in ap_paths {
                    let ap_path = ap_obj.as_str().to_string();
                    let raw_ssid =
                        get_prop::<Vec<u8>>(&conn, &ap_path, NM_IFACE_AP, "Ssid").unwrap_or_default();
                    if raw_ssid.is_empty() {
                        continue;
                    }
                    let ssid: String = String::from_utf8_lossy(&raw_ssid).chars().take(64).collect();
                    let strength =
                        get_prop::<u8>(&conn, &ap_path, NM_IFACE_AP, "Strength").unwrap_or(0);
                    let flags = get_prop::<u32>(&conn, &ap_path, NM_IFACE_AP, "Flags").unwrap_or(0);
                    let wpa =
                        get_prop::<u32>(&conn, &ap_path, NM_IFACE_AP, "WpaFlags").unwrap_or(0);
                    let rsn =
                        get_prop::<u32>(&conn, &ap_path, NM_IFACE_AP, "RsnFlags").unwrap_or(0);
                    let (secure, security) = security_from_flags(flags, wpa, rsn);
                    let active = !active_ap.is_empty() && active_ap == ap_path;
                    let (known, profile_path, ac) = match wifi_profiles.get(&ssid) {
                        Some((pp, _, a)) => (true, pp.clone(), *a),
                        None => (false, String::new(), true),
                    };
                    let cand = WifiAp {
                        ssid: ssid.clone(),
                        signal: strength.min(100),
                        secure,
                        security,
                        active,
                        known,
                        autoconnect: ac,
                        device: iface.clone(),
                        path: ap_path,
                        profile_path,
                    };
                    let replace = match best_aps.get(&ssid) {
                        None => true,
                        Some(old) => (cand.active, cand.signal) > (old.active, old.signal),
                    };
                    if replace {
                        best_aps.insert(ssid, cand);
                    }
                }
            }
        }
    }

    st.aps = best_aps.into_values().collect();
    st.sort_lists();
    st
}

// ---------------------------------------------------------------------------
// Network Actions (fenced mock executor in tests, native zbus NM on live desktop)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum NetAction {
    ConnectDevice { iface: String },
    DisconnectDevice { iface: String },
    WifiConnect { ssid: String, autoconnect: bool },
    WifiConnectNew {
        ssid: String,
        secret: Option<SecretString>,
        autoconnect: bool,
    },
    WifiSetAutoconnect { ssid: String, enabled: bool },
    WifiForget { ssid: String },
    VpnToggle { uuid: String, name: String, connect: bool },
    SetWifi { on: bool },
    SetAirplane { on: bool },
    OpenSettings { page: String },
}

fn log_dryrun(line: &str) {
    if let Ok(path) = env::var("NFUA_NET_DRYRUN") {
        if !path.is_empty() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
}

/// Apply `action` safely. When `fenced` is true, updates `state` in memory and NEVER touches
/// live NetworkManager or real system radios.
pub fn execute_action(state: &mut NetState, action: NetAction, fenced: bool) {
    state.error.clear();
    match action {
        NetAction::ConnectDevice { iface } => {
            let tag = format!("connect {iface}");
            state.last_action = Some(tag.clone());
            if fenced {
                log_dryrun(&tag);
                if let Some(d) = state.devices.iter_mut().find(|d| d.iface == iface) {
                    d.state = DeviceState::Connected;
                }
                return;
            }
            if let Some(dev) = state.devices.iter().find(|d| d.iface == iface) {
                if let Ok(conn) = BlockingConn::system() {
                    let root = ObjectPath::from_static_str_unchecked("/");
                    if let Ok(dp) = ObjectPath::try_from(dev.path.as_str()) {
                        if let Err(e) = conn.call_method(
                            Some(NM_BUS),
                            NM_ROOT,
                            Some(NM_IFACE),
                            "ActivateConnection",
                            &(root.clone(), dp, root),
                        ) {
                            state.error = crate::state::humanize_error(&e.to_string());
                        }
                    }
                }
            }
        }
        NetAction::DisconnectDevice { iface } => {
            let tag = format!("disconnect {iface}");
            state.last_action = Some(tag.clone());
            if fenced {
                log_dryrun(&tag);
                if let Some(d) = state.devices.iter_mut().find(|d| d.iface == iface) {
                    d.state = DeviceState::Disconnected;
                }
                for ap in &mut state.aps {
                    if ap.device == iface {
                        ap.active = false;
                    }
                }
                return;
            }
            if let Some(dev) = state.devices.iter().find(|d| d.iface == iface) {
                if let Ok(conn) = BlockingConn::system() {
                    if let Err(e) = conn.call_method(
                        Some(NM_BUS),
                        dev.path.as_str(),
                        Some(NM_IFACE_DEV),
                        "Disconnect",
                        &(),
                    ) {
                        state.error = crate::state::humanize_error(&e.to_string());
                    }
                }
            }
        }
        NetAction::WifiConnect { ssid, autoconnect } => {
            let tag = format!("wifi-connect {ssid} autoconnect={autoconnect}");
            state.last_action = Some(tag.clone());
            if fenced {
                log_dryrun(&tag);
                for ap in &mut state.aps {
                    ap.active = ap.ssid == ssid;
                    if ap.ssid == ssid {
                        ap.known = true;
                        ap.autoconnect = autoconnect;
                    }
                }
                state.known.insert(ssid.clone());
                if let Some(d) = state.devices.iter_mut().find(|d| d.kind == DeviceKind::Wifi) {
                    d.state = DeviceState::Connected;
                    d.connection = ssid;
                }
                state.sort_lists();
                return;
            }
            if let Some(ap) = state.aps.iter().find(|a| a.ssid == ssid) {
                if let Some(dev) = state.devices.iter().find(|d| d.iface == ap.device) {
                    let cp = ObjectPath::try_from(if ap.profile_path.is_empty() {
                        "/"
                    } else {
                        ap.profile_path.as_str()
                    });
                    let dp = ObjectPath::try_from(dev.path.as_str());
                    let ap_p = ObjectPath::try_from(ap.path.as_str());
                    let (Ok(cp), Ok(dp), Ok(ap_p)) = (cp, dp, ap_p) else {
                        state.error = "Can't connect to this network.".into();
                        return;
                    };
                    if let Ok(conn) = BlockingConn::system() {
                        if let Err(e) = conn.call_method(
                            Some(NM_BUS),
                            NM_ROOT,
                            Some(NM_IFACE),
                            "ActivateConnection",
                            &(cp, dp, ap_p),
                        ) {
                            state.error = crate::state::humanize_error(&e.to_string());
                        }
                    }
                }
            }
        }
        NetAction::WifiConnectNew {
            ssid,
            mut secret,
            autoconnect,
        } => {
            let has_sec = secret.as_ref().is_some_and(|s| !s.is_empty());
            let tag = format!(
                "wifi-connect-new {ssid} autoconnect={autoconnect}{}",
                if has_sec { " (password given)" } else { "" }
            );
            state.last_action = Some(tag.clone());
            if fenced {
                log_dryrun(&tag);
                // Zeroize secret immediately (NEVER stored or logged!)
                if let Some(ref mut s) = secret {
                    s.clear();
                }
                for ap in &mut state.aps {
                    ap.active = ap.ssid == ssid;
                    if ap.ssid == ssid {
                        ap.known = true;
                        ap.autoconnect = autoconnect;
                    }
                }
                state.known.insert(ssid.clone());
                if let Some(d) = state.devices.iter_mut().find(|d| d.kind == DeviceKind::Wifi) {
                    d.state = DeviceState::Connected;
                    d.connection = ssid;
                }
                state.sort_lists();
                return;
            }
            let ap_info = state
                .aps
                .iter()
                .find(|a| a.ssid == ssid)
                .map(|a| (a.device.clone(), a.path.clone(), a.security.clone()));
            if let Some((dev_iface, ap_path, security)) = ap_info {
                if let Some(dev) = state.devices.iter().find(|d| d.iface == dev_iface) {
                    if let Ok(conn) = BlockingConn::system() {
                        let mut settings: HashMap<&str, HashMap<&str, Value<'_>>> = HashMap::new();
                        let mut csec: HashMap<&str, Value<'_>> = HashMap::new();
                        csec.insert("autoconnect", Value::from(autoconnect));
                        settings.insert("connection", csec);

                        // Extract plaintext only for the D-Bus call, then wipe immediately
                        let plain = secret.as_mut().map(|s| s.take_into_string());
                        if let Some(ref psk) = plain {
                            if !psk.is_empty() {
                                let mut wsec: HashMap<&str, Value<'_>> = HashMap::new();
                                wsec.insert(
                                    "key-mgmt",
                                    Value::from(key_mgmt_for_security(&security)),
                                );
                                wsec.insert("psk", Value::from(psk.as_str()));
                                wsec.insert("psk-flags", Value::from(0u32));
                                settings.insert("802-11-wireless-security", wsec);
                            }
                        }
                        match (
                            ObjectPath::try_from(dev.path.as_str()),
                            ObjectPath::try_from(ap_path.as_str()),
                        ) {
                            (Ok(dp), Ok(ap_p)) => {
                                if let Err(e) = conn.call_method(
                                    Some(NM_BUS),
                                    NM_ROOT,
                                    Some(NM_IFACE),
                                    "AddAndActivateConnection",
                                    &(settings, dp, ap_p),
                                ) {
                                    state.error = crate::state::humanize_error(&e.to_string());
                                }
                            }
                            _ => state.error = "Can't connect to this network.".into(),
                        }
                        // Zeroize temporary plain string
                        if let Some(mut p) = plain {
                            unsafe {
                                for b in p.as_bytes_mut() {
                                    std::ptr::write_volatile(b, 0);
                                }
                            }
                            std::sync::atomic::compiler_fence(Ordering::SeqCst);
                        }
                    }
                }
            }
        }
        NetAction::WifiSetAutoconnect { ssid, enabled } => {
            let tag = format!("wifi-autoconnect {ssid} {enabled}");
            state.last_action = Some(tag.clone());
            if let Some(ap) = state.aps.iter_mut().find(|a| a.ssid == ssid) {
                ap.autoconnect = enabled;
            }
            if fenced {
                log_dryrun(&tag);
                return;
            }
            if let Some(ap) = state.aps.iter().find(|a| a.ssid == ssid && !a.profile_path.is_empty())
            {
                if let Ok(conn) = BlockingConn::system() {
                    if let Ok(rep) = conn.call_method(
                        Some(NM_BUS),
                        ap.profile_path.as_str(),
                        Some(NM_IFACE_CONN),
                        "GetSettings",
                        &(),
                    ) {
                        if let Ok(mut settings) = rep
                            .body()
                            .deserialize::<HashMap<String, HashMap<String, OwnedValue>>>()
                        {
                            if let Ok(ov) = OwnedValue::try_from(Value::from(enabled)) {
                                settings
                                    .entry("connection".into())
                                    .or_default()
                                    .insert("autoconnect".into(), ov);
                                let empty_args: HashMap<&str, Value<'_>> = HashMap::new();
                                let _ = conn.call_method(
                                    Some(NM_BUS),
                                    ap.profile_path.as_str(),
                                    Some(NM_IFACE_CONN),
                                    "Update2",
                                    &(settings, 1u32, empty_args),
                                );
                            }
                        }
                    }
                }
            }
        }
        NetAction::WifiForget { ssid } => {
            let tag = format!("wifi-forget {ssid}");
            state.last_action = Some(tag.clone());
            let profile_path = state
                .aps
                .iter()
                .find(|a| a.ssid == ssid)
                .map(|a| a.profile_path.clone())
                .unwrap_or_default();
            state.known.remove(&ssid);
            for ap in &mut state.aps {
                if ap.ssid == ssid {
                    ap.known = false;
                    ap.active = false;
                    ap.autoconnect = false;
                    ap.profile_path.clear();
                }
            }
            if fenced {
                log_dryrun(&tag);
                return;
            }
            if !profile_path.is_empty() && profile_path != "/" {
                if let Ok(conn) = BlockingConn::system() {
                    if let Err(e) = conn.call_method(
                        Some(NM_BUS),
                        profile_path.as_str(),
                        Some(NM_IFACE_CONN),
                        "Delete",
                        &(),
                    ) {
                        state.error = crate::state::humanize_error(&e.to_string());
                    }
                }
            }
        }
        NetAction::VpnToggle { uuid, name, connect } => {
            let tag = format!("{} {}", if connect { "vpn-up" } else { "vpn-down" }, name);
            state.last_action = Some(tag.clone());
            if fenced {
                log_dryrun(&tag);
                if let Some(v) = state
                    .vpns
                    .iter_mut()
                    .find(|v| (!uuid.is_empty() && v.uuid == uuid) || v.name == name)
                {
                    v.active = connect;
                    v.state = if connect { "activated" } else { "" }.into();
                }
                state.sort_lists();
                return;
            }
            if let Some(v) = state
                .vpns
                .iter()
                .find(|v| (!uuid.is_empty() && v.uuid == uuid) || v.name == name)
            {
                if let Ok(conn) = BlockingConn::system() {
                    if connect {
                        let root = ObjectPath::from_static_str_unchecked("/");
                        if let Ok(cp) = ObjectPath::try_from(v.path.as_str()) {
                            if let Err(e) = conn.call_method(
                                Some(NM_BUS),
                                NM_ROOT,
                                Some(NM_IFACE),
                                "ActivateConnection",
                                &(cp, root.clone(), root),
                            ) {
                                state.error = crate::state::humanize_error(&e.to_string());
                            }
                        }
                    } else if !v.active_path.is_empty() {
                        if let Ok(ap) = ObjectPath::try_from(v.active_path.as_str()) {
                            if let Err(e) = conn.call_method(
                                Some(NM_BUS),
                                NM_ROOT,
                                Some(NM_IFACE),
                                "DeactivateConnection",
                                &(ap,),
                            ) {
                                state.error = crate::state::humanize_error(&e.to_string());
                            }
                        }
                    }
                }
            }
        }
        NetAction::SetWifi { on } => {
            let tag = format!("wifi {}", if on { "on" } else { "off" });
            state.last_action = Some(tag.clone());
            if fenced {
                log_dryrun(&tag);
                state.wifi_on = on;
                if !on {
                    for ap in &mut state.aps {
                        ap.active = false;
                    }
                    for d in &mut state.devices {
                        if d.kind == DeviceKind::Wifi {
                            d.state = DeviceState::Unavailable;
                        }
                    }
                } else {
                    state.airplane = false;
                    for d in &mut state.devices {
                        if d.kind == DeviceKind::Wifi {
                            d.state = DeviceState::Disconnected;
                        }
                    }
                }
                return;
            }
            if let Ok(conn) = BlockingConn::system() {
                if let Err(e) = conn.call_method(
                    Some(NM_BUS),
                    NM_ROOT,
                    Some(DBUS_PROPS),
                    "Set",
                    &(NM_IFACE, "WirelessEnabled", Value::from(on)),
                ) {
                    state.error = crate::state::humanize_error(&e.to_string());
                } else {
                    state.wifi_on = on;
                }
            }
        }
        NetAction::SetAirplane { on } => {
            let tag = format!("airplane {}", if on { "on" } else { "off" });
            state.last_action = Some(tag.clone());
            if fenced {
                log_dryrun(&tag);
                state.airplane = on;
                if on {
                    state.wifi_on = false;
                    for ap in &mut state.aps {
                        ap.active = false;
                    }
                    for d in &mut state.devices {
                        if d.kind == DeviceKind::Wifi {
                            d.state = DeviceState::Unavailable;
                        }
                    }
                } else {
                    state.wifi_on = true;
                    for d in &mut state.devices {
                        if d.kind == DeviceKind::Wifi {
                            d.state = DeviceState::Disconnected;
                        }
                    }
                }
                return;
            }
            if let Ok(conn) = BlockingConn::system() {
                let _ = conn.call_method(
                    Some(NM_BUS),
                    NM_ROOT,
                    Some(DBUS_PROPS),
                    "Set",
                    &(NM_IFACE, "WirelessEnabled", Value::from(!on)),
                );
                let _ = conn.call_method(
                    Some(NM_BUS),
                    NM_ROOT,
                    Some(DBUS_PROPS),
                    "Set",
                    &(NM_IFACE, "WwanEnabled", Value::from(!on)),
                );
                state.airplane = on;
                state.wifi_on = !on;
            }
        }
        NetAction::OpenSettings { page } => {
            let tag = format!("open-settings {page}");
            state.last_action = Some(tag.clone());
            if fenced {
                log_dryrun(&tag);
                return;
            }
            let mut cmd = std::process::Command::new("nfua-network");
            cmd.args(["--page", &page]);
            let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_needed_keys_wifi_and_vpn() {
        let mut conn: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
        let mut wsec = HashMap::new();
        wsec.insert(
            "key-mgmt".into(),
            OwnedValue::try_from(Value::from("wpa-psk")).unwrap(),
        );
        wsec.insert(
            "psk-flags".into(),
            OwnedValue::try_from(Value::from(AGENT_OWNED)).unwrap(),
        );
        conn.insert("802-11-wireless-security".into(), wsec);

        let keys = extract_needed_keys(&conn, "802-11-wireless-security", &[]);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].key, "psk");
        assert_eq!(keys[0].label, "Network security key");

        let mut vconn: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
        let mut vdata: HashMap<String, String> = HashMap::new();
        vdata.insert("password-flags".into(), "1".into());
        let mut vpn_sec = HashMap::new();
        vpn_sec.insert(
            "data".into(),
            OwnedValue::try_from(Value::from(vdata)).unwrap(),
        );
        vconn.insert("vpn".into(), vpn_sec);
        let vkeys = extract_needed_keys(&vconn, "vpn", &["password".into()]);
        assert_eq!(vkeys.len(), 1);
        assert_eq!(vkeys[0].key, "password");
        assert_eq!(vkeys[0].label, "Password");
    }

    #[test]
    fn test_keyring_worker_runs_in_order_and_survives_panics() {
        let w = KeyringWorker::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        for i in 0..5 {
            let l = Arc::clone(&log);
            w.spawn(move || l.lock().unwrap().push(i));
        }
        let boom = w.run(|| -> u32 { panic!("keyring job panicked") });
        let ok = w.run(|| 42u32);
        let wait = |rx: AsyncReceiver<Option<u32>>| {
            // Poll the oneshot synchronously (the worker sends from its own thread)
            for _ in 0..500 {
                if let Ok(mut g) = rx.inner.lock() {
                    if let Some(v) = g.value.take() {
                        return v;
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            panic!("keyring worker never answered");
        };
        assert_eq!(wait(boom), None);
        assert_eq!(wait(ok), Some(42));
        assert_eq!(*log.lock().unwrap(), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn test_malformed_connection_dicts_never_panic() {
        // Empty dict: Wi-Fi falls back to the PSK spec; VPN asks for "password".
        let empty: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
        let k = extract_needed_keys(&empty, "802-11-wireless-security", &[]);
        assert_eq!(k.len(), 1);
        assert_eq!(k[0].key, "psk");
        let v = extract_needed_keys(&empty, "vpn", &["x-vpn-message:hello".into(), String::new()]);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].key, "password");
        assert!(extract_saveable_secrets(&empty).is_empty());
        assert_eq!(map_ssid(&empty), None);

        // Wrong value types everywhere: string flags, numeric key-mgmt, u32 ssid, garbage vpn data
        let mut conn: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
        let mut wsec = HashMap::new();
        wsec.insert("key-mgmt".into(), OwnedValue::from(7u32));
        wsec.insert(
            "psk-flags".into(),
            OwnedValue::try_from(Value::from("not-a-number")).unwrap(),
        );
        wsec.insert("psk".into(), OwnedValue::from(5u32));
        conn.insert("802-11-wireless-security".into(), wsec);
        let mut wifi = HashMap::new();
        wifi.insert("ssid".into(), OwnedValue::from(99u32));
        conn.insert("802-11-wireless".into(), wifi);
        let mut vpn = HashMap::new();
        vpn.insert("data".into(), OwnedValue::from(1u32));
        vpn.insert("secrets".into(), OwnedValue::try_from(Value::from("x")).unwrap());
        conn.insert("vpn".into(), vpn);
        // Unreadable flags read as 0 (system-owned) -> nothing for the agent to ask or save
        assert!(extract_needed_keys(&conn, "802-11-wireless-security", &[]).is_empty());
        assert!(extract_saveable_secrets(&conn).is_empty());
        assert_eq!(map_ssid(&conn), None);
        assert_eq!(map_u32(&conn, "802-11-wireless-security", "psk-flags"), 0);
        // Unknown setting names still get a sane default spec
        assert_eq!(extract_needed_keys(&conn, "no-such-setting", &[])[0].key, "psk");
    }

    #[test]
    fn test_ssid_invalid_utf8_bytes_are_lossy_not_fatal() {
        let mut conn: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
        let mut wifi = HashMap::new();
        wifi.insert(
            "ssid".into(),
            OwnedValue::try_from(Value::from(vec![0x48u8, 0xff, 0xfe, 0x69])).unwrap(),
        );
        conn.insert("802-11-wireless".into(), wifi);
        assert_eq!(map_ssid(&conn).as_deref(), Some("H\u{fffd}\u{fffd}i"));
    }

    #[test]
    fn test_build_secret_reply_map_shapes() {
        let mut vals = HashMap::new();
        vals.insert("psk".to_string(), SecretString::from_string("Pass12345".into()));
        let m = build_secret_reply_map("802-11-wireless-security", vals);
        let inner = &m["802-11-wireless-security"];
        assert_eq!(<&str>::try_from(&inner["psk"]).ok(), Some("Pass12345"));

        let mut vvals = HashMap::new();
        vvals.insert("password".to_string(), SecretString::from_string("vpn".into()));
        let vm = build_secret_reply_map("vpn", vvals);
        assert!(vm["vpn"].contains_key("secrets"));
        assert!(build_secret_reply_map("vpn", HashMap::new())["vpn"].contains_key("secrets"));
    }

    #[test]
    fn test_fenced_mock_actions() {
        let mut st = NetState::mock_fixture();
        assert!(st.wifi_on);
        execute_action(&mut st, NetAction::SetAirplane { on: true }, true);
        assert!(st.airplane);
        assert!(!st.wifi_on);
        execute_action(&mut st, NetAction::SetAirplane { on: false }, true);
        assert!(!st.airplane);
        assert!(st.wifi_on);

        execute_action(
            &mut st,
            NetAction::WifiSetAutoconnect {
                ssid: "Studio-5G".into(),
                enabled: false,
            },
            true,
        );
        assert!(!st.aps.iter().find(|a| a.ssid == "Studio-5G").unwrap().autoconnect);

        execute_action(
            &mut st,
            NetAction::WifiForget {
                ssid: "Studio-5G".into(),
            },
            true,
        );
        assert!(!st.known.contains("Studio-5G"));

        execute_action(
            &mut st,
            NetAction::VpnToggle {
                uuid: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeee1".into(),
                name: "Office WireGuard".into(),
                connect: true,
            },
            true,
        );
        assert!(st.vpns[0].active);
    }

    #[test]
    fn test_extract_saveable_secrets_all_settings_and_flags() {
        let mut conn: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();

        // 802-11-wireless-security: psk AGENT_OWNED (saved), leap-password AGENT_OWNED|NOT_SAVED (skipped)
        let mut wsec = HashMap::new();
        wsec.insert("psk".into(), OwnedValue::try_from(Value::from("wifi-pass")).unwrap());
        wsec.insert("psk-flags".into(), OwnedValue::try_from(Value::from(AGENT_OWNED)).unwrap());
        wsec.insert("leap-password".into(), OwnedValue::try_from(Value::from("temp")).unwrap());
        wsec.insert(
            "leap-password-flags".into(),
            OwnedValue::try_from(Value::from(AGENT_OWNED | NOT_SAVED)).unwrap(),
        );
        conn.insert("802-11-wireless-security".into(), wsec);

        // 802-1x: password AGENT_OWNED (saved), pin system-owned 0 (skipped)
        let mut eap = HashMap::new();
        eap.insert("password".into(), OwnedValue::try_from(Value::from("corp-pass")).unwrap());
        eap.insert("password-flags".into(), OwnedValue::try_from(Value::from(AGENT_OWNED)).unwrap());
        eap.insert("pin".into(), OwnedValue::try_from(Value::from("1234")).unwrap());
        eap.insert("pin-flags".into(), OwnedValue::try_from(Value::from(0u32)).unwrap());
        conn.insert("802-1x".into(), eap);

        // wireguard: private-key AGENT_OWNED (saved)
        let mut wg = HashMap::new();
        wg.insert("private-key".into(), OwnedValue::try_from(Value::from("wg-priv-key")).unwrap());
        wg.insert(
            "private-key-flags".into(),
            OwnedValue::try_from(Value::from(AGENT_OWNED)).unwrap(),
        );
        conn.insert("wireguard".into(), wg);

        // vpn: password AGENT_OWNED (saved), otp AGENT_OWNED|NOT_SAVED (skipped)
        let mut vdata: HashMap<String, String> = HashMap::new();
        vdata.insert("password-flags".into(), "1".into());
        vdata.insert("otp-flags".into(), "3".into());
        let mut vsec: HashMap<String, String> = HashMap::new();
        vsec.insert("password".into(), "vpn-secret".into());
        vsec.insert("otp".into(), "999999".into());
        let mut vpn = HashMap::new();
        vpn.insert("data".into(), OwnedValue::try_from(Value::from(vdata)).unwrap());
        vpn.insert("secrets".into(), OwnedValue::try_from(Value::from(vsec)).unwrap());
        conn.insert("vpn".into(), vpn);

        let saved = extract_saveable_secrets(&conn);
        assert_eq!(
            saved,
            vec![
                ("vpn".into(), "password".into(), "vpn-secret".into()),
                ("802-11-wireless-security".into(), "psk".into(), "wifi-pass".into()),
                ("802-1x".into(), "password".into(), "corp-pass".into()),
                ("wireguard".into(), "private-key".into(), "wg-priv-key".into()),
            ]
        );
    }

    #[test]
    fn test_validate_nm_sender_identity_fails_closed() {
        assert!(validate_nm_sender_identity(Some(":1.42"), Some(":1.42"), Some(0), None).is_ok());
        // Spoofed bus name, non-root UID, or missing owner/sender must be rejected in production.
        assert!(validate_nm_sender_identity(Some(":1.99"), Some(":1.42"), Some(0), None).is_err());
        assert!(validate_nm_sender_identity(Some(":1.42"), Some(":1.42"), Some(1000), None).is_err());
        assert!(validate_nm_sender_identity(Some(":1.42"), Some(":1.42"), None, None).is_err());
        assert!(validate_nm_sender_identity(Some(":1.42"), None, Some(0), None).is_err());
        assert!(validate_nm_sender_identity(None, Some(":1.42"), Some(0), None).is_err());
        assert!(validate_nm_sender_identity(Some(""), Some(""), Some(0), None).is_err());
        // Fenced test bus allows own UID when mock NM is absent, still rejects wrong UID or spoofed sender when NM exists.
        assert!(validate_nm_sender_identity(Some(":1.42"), None, Some(1000), Some(1000)).is_ok());
        assert!(validate_nm_sender_identity(Some(":1.42"), None, Some(1001), Some(1000)).is_err());
        assert!(validate_nm_sender_identity(Some(":1.42"), Some(":1.42"), Some(1000), Some(1000)).is_ok());
        assert!(validate_nm_sender_identity(Some(":1.99"), Some(":1.42"), Some(1000), Some(1000)).is_err());
    }

    #[test]
    fn test_p2_10_sanitize_queue_cap_zeroize_and_timeout() {
        // Control & bidi chars stripped cleanly from SSID / display names.
        assert_eq!(
            sanitize_display_name("Cafe\x1b[31m\u{202e}WiFi\r\n\x00Net"),
            "Cafe[31mWiFiNet"
        );
        // Zeroization wipes memory in place.
        let mut s = String::from("TopSecretWifiKey");
        wipe_string(&mut s);
        assert!(s.is_empty());

        // Queue enforces MAX_PENDING_SECRETS cap.
        let mut q = SecretQueue::default();
        for i in 0..MAX_PENDING_SECRETS {
            let (tx, _rx) = async_oneshot::<SecretReply>();
            let req = SecretReq {
                conn_path: format!("/org/freedesktop/NetworkManager/Settings/{i}"),
                setting_name: "802-11-wireless-security".into(),
                id: format!("net-{i}"),
                display_name: format!("net-{i}"),
                kind: SecretKind::Wifi,
                username: String::new(),
                keys: vec![],
                retry: false,
            };
            assert!(q.enqueue_capped(req, tx));
        }
        let (tx_overflow, _rx_overflow) = async_oneshot::<SecretReply>();
        let extra = SecretReq {
            conn_path: "/org/freedesktop/NetworkManager/Settings/overflow".into(),
            setting_name: "802-11-wireless-security".into(),
            id: "overflow".into(),
            display_name: "overflow".into(),
            kind: SecretKind::Wifi,
            username: String::new(),
            keys: vec![],
            retry: false,
        };
        assert!(!q.enqueue_capped(extra, tx_overflow));

        // Unanswered prompt times out cleanly and removes itself from pending + waiters.
        let q_arc = Arc::new(Mutex::new(SecretQueue::default()));
        let (tx, rx) = async_oneshot::<SecretReply>();
        let req = SecretReq {
            conn_path: "/cp/timeout".into(),
            setting_name: "802-11-wireless-security".into(),
            id: "t".into(),
            display_name: "t".into(),
            kind: SecretKind::Wifi,
            username: String::new(),
            keys: vec![],
            retry: false,
        };
        assert!(q_arc.lock().unwrap().enqueue_capped(req, tx.clone()));
        let _guard = spawn_prompt_timeout(
            Arc::clone(&q_arc),
            "/cp/timeout".into(),
            "802-11-wireless-security".into(),
            tx,
            Duration::from_millis(30),
        );
        std::thread::sleep(Duration::from_millis(80));
        assert!(q_arc.lock().unwrap().pending.is_empty());
        assert!(q_arc.lock().unwrap().waiters.is_empty());
        let val = rx.inner.lock().unwrap().value.take();
        assert!(matches!(val, Some(SecretReply::AgentCanceled)));
    }
}
