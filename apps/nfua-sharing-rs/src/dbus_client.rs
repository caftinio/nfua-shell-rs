//! D-Bus client for the NFUA Sharing root helper (`io.github.nfuaos.Sharing1`)
//! and the NFUA Firewall hook (`io.github.nfuaos.Firewall1`).
//!
//! - Uses ONLY the clean `io.github.nfuaos.*` bus names (legacy names retired).
//! - Never connects to the real system bus inside a test sandbox or when
//!   `NFUA_SHARING_NO_SYSTEM_BUS=1` is set unless `NFUA_SHARING_BUS_ADDRESS`
//!   explicitly points at a private test bus.
//! - Passes `ALLOW_INTERACTIVE_AUTHORIZATION` so polkit prompts the user cleanly
//!   for `SetFileSharing`, `SetDiscovery`, `SetPasswordProtected`, and `SetPassword`.
//! - Async calls execute on a dedicated worker thread and report completion via
//!   an `mpsc::Receiver` so the X11 event loop stays completely non-blocking.

use crate::shares;
use serde_json::Value;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use zbus::blocking::connection::Builder as BusBuilder;
use zbus::blocking::Connection;

pub const BUS_NAME: &str = "io.github.nfuaos.Sharing1";
pub const OBJ_PATH: &str = "/io/github/nfuaos/Sharing1";
pub const IFACE: &str = "io.github.nfuaos.Sharing1";

pub const FW_NAME: &str = "io.github.nfuaos.Firewall1";
pub const FW_OBJ: &str = "/io/github/nfuaos/Firewall1";
pub const FW_IFACE: &str = "io.github.nfuaos.Firewall1";

pub const NOT_INSTALLED: &str = "not-installed";

/// Result of querying the NFUA Firewall state (`GetFileSharing`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirewallState {
    Allowed,
    Blocked,
    NotInstalled,
    Unknown(String),
}

impl FirewallState {
    pub fn as_status_str(&self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Blocked => "blocked",
            Self::NotInstalled => NOT_INSTALLED,
            Self::Unknown(_) => "unknown",
        }
    }

    pub fn allowed_opt(&self) -> Option<bool> {
        match self {
            Self::Allowed => Some(true),
            Self::Blocked => Some(false),
            Self::NotInstalled | Self::Unknown(_) => None,
        }
    }
}

/// Service state snapshot from `GetState()`.
#[derive(Debug, Clone, Default)]
pub struct ServiceState {
    pub has_password: Option<bool>,
}

/// Connect to the configured bus (private `$NFUA_SHARING_BUS_ADDRESS` or system bus).
/// Refuses to touch the real system bus inside a sandbox or when `NO_SYSTEM_BUS=1`.
pub fn connect_bus() -> Result<Connection, String> {
    if let Some(addr) = shares::env_opt("BUS_ADDRESS") {
        return BusBuilder::address(addr.as_str())
            .map_err(|e| format!("bad bus address: {e}"))?
            .build()
            .map_err(|e| e.to_string());
    }
    if shares::is_sandboxed() || shares::env_opt("NO_SYSTEM_BUS").as_deref() == Some("1") {
        return Err("not on the system bus (test sandbox)".to_string());
    }
    Connection::system().map_err(|e| e.to_string())
}

fn friendly_sharing_error(raw: &str) -> String {
    if raw.contains("Error.Dismissed") {
        return "The request was cancelled.".to_string();
    }
    if raw.contains("Error.NotAuthorized") {
        return "You weren't allowed to make this change.".to_string();
    }
    if raw.contains("Error.AutomationSession") {
        return "Changes can't be made from an automation session. Open this window from the desktop."
            .to_string();
    }
    if raw.contains("ServiceUnknown") || raw.contains("was not provided by any .service files") {
        return "The sharing service isn't installed. Install the system service once.".to_string();
    }
    for marker in ["Error.Failed: ", "Error.Invalid: "] {
        if let Some((_, rest)) = raw.split_once(marker) {
            let trimmed = rest.trim();
            return if trimmed.ends_with('.') {
                trimmed.to_string()
            } else {
                format!("{trimmed}.")
            };
        }
    }
    raw.to_string()
}

fn friendly_fw_error(raw: &str) -> Result<(), String> {
    if raw.contains("ServiceUnknown")
        || raw.contains("was not provided by any .service files")
        || raw.contains("NameHasNoOwner")
    {
        return Ok(()); // not installed = nothing to open
    }
    if raw.contains("Error.Dismissed") {
        return Err("The firewall change was cancelled.".to_string());
    }
    if raw.contains("Error.NotAuthorized") {
        return Err("You weren't allowed to change the firewall.".to_string());
    }
    if raw.contains("Error.AutomationSession") {
        return Err("The firewall can't be changed from an automation session.".to_string());
    }
    for marker in ["Error.Failed: ", "Error.Invalid: "] {
        if let Some((_, rest)) = raw.split_once(marker) {
            return Err(format!("The firewall said: {}", rest.trim()));
        }
    }
    Err(raw.to_string())
}

/// Query `io.github.nfuaos.Sharing1.GetState()`, returning `None` if unavailable.
pub fn get_service_state() -> Option<ServiceState> {
    let conn = connect_bus().ok()?;
    let reply = conn
        .call_method(Some(BUS_NAME), OBJ_PATH, Some(IFACE), "GetState", &())
        .ok()?;
    let json_str: String = reply.body().deserialize().ok()?;
    let val: Value = serde_json::from_str(&json_str).ok()?;
    let has_password = val.get("has_password").and_then(Value::as_bool);
    Some(ServiceState { has_password })
}

/// Query `io.github.nfuaos.Firewall1.GetFileSharing()`.
pub fn get_firewall_state() -> FirewallState {
    let conn = match connect_bus() {
        Ok(c) => c,
        Err(_) => return FirewallState::Unknown("no system bus here".to_string()),
    };
    match conn.call_method(
        Some(FW_NAME),
        FW_OBJ,
        Some(FW_IFACE),
        "GetFileSharing",
        &(),
    ) {
        Ok(reply) => match reply.body().deserialize::<bool>() {
            Ok(true) => FirewallState::Allowed,
            Ok(false) => FirewallState::Blocked,
            Err(e) => FirewallState::Unknown(e.to_string()),
        },
        Err(e) => {
            let text = e.to_string();
            if text.contains("ServiceUnknown")
                || text.contains("was not provided by any .service files")
                || text.contains("NameHasNoOwner")
            {
                FirewallState::NotInstalled
            } else {
                FirewallState::Unknown(text)
            }
        }
    }
}

/// Synchronously invoke a polkit-gated boolean method on `Sharing1` with
/// `ALLOW_INTERACTIVE_AUTHORIZATION`.
pub fn call_sharing_bool(method: &str, val: bool) -> Result<(), String> {
    let conn = connect_bus().map_err(|e| format!("The sharing service isn't reachable ({e})."))?;
    let proxy = zbus::blocking::Proxy::new(&conn, BUS_NAME, OBJ_PATH, IFACE)
        .map_err(|e| friendly_sharing_error(&e.to_string()))?;
    proxy
        .call_with_flags::<_, _, ()>(
            method,
            zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
            &(val,),
        )
        .map(|_| ())
        .map_err(|e| friendly_sharing_error(&e.to_string()))
}

/// Synchronously invoke `SetPassword(password)` on `Sharing1` with
/// `ALLOW_INTERACTIVE_AUTHORIZATION`, zeroizing the caller's copy afterward.
pub fn call_set_password(mut password: String) -> Result<(), String> {
    let res = (|| -> Result<(), String> {
        let conn =
            connect_bus().map_err(|e| format!("The sharing service isn't reachable ({e})."))?;
        let proxy = zbus::blocking::Proxy::new(&conn, BUS_NAME, OBJ_PATH, IFACE)
            .map_err(|e| friendly_sharing_error(&e.to_string()))?;
        proxy
            .call_with_flags::<_, _, ()>(
                "SetPassword",
                zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
                &(password.as_str(),),
            )
            .map(|_| ())
            .map_err(|e| friendly_sharing_error(&e.to_string()))
    })();
    // Zeroize password memory before dropping.
    unsafe {
        let bytes = password.as_bytes_mut();
        for b in bytes.iter_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    password.clear();
    res
}

/// Query `io.github.nfuaos.Firewall1.GetState()` to check whether at least one
/// connected (`state == "up"`) Private network exists.
/// Returns `Ok(true)` if a Private network is up OR if `Firewall1` is not installed;
/// `Ok(false)` if `Firewall1` is installed and no connected Private network exists.
pub fn firewall_has_private_network() -> Result<bool, String> {
    let conn = match connect_bus() {
        Ok(c) => c,
        Err(_) => return Ok(true),
    };
    match conn.call_method(Some(FW_NAME), FW_OBJ, Some(FW_IFACE), "GetState", &()) {
        Ok(reply) => {
            let json_str: String = reply.body().deserialize().map_err(|e| e.to_string())?;
            let val: Value = serde_json::from_str(&json_str).map_err(|e| e.to_string())?;
            Ok(state_has_private_network(&val))
        }
        Err(e) => {
            let text = e.to_string();
            if text.contains("ServiceUnknown")
                || text.contains("was not provided by any .service files")
                || text.contains("NameHasNoOwner")
            {
                Ok(true)
            } else {
                Err(format!("The firewall couldn't be queried: {text}"))
            }
        }
    }
}

pub fn state_has_private_network(val: &Value) -> bool {
    let Some(nets) = val.get("networks").and_then(Value::as_array) else {
        return false;
    };
    nets.iter().any(|n| {
        let cat = n.get("category").and_then(Value::as_str).unwrap_or("");
        let st = n.get("state").and_then(Value::as_str).unwrap_or("");
        cat == "private" && st.eq_ignore_ascii_case("up")
    })
}

/// Synchronously invoke a boolean method (`SetFileSharing` or `SetNetworkDiscovery`)
/// on `io.github.nfuaos.Firewall1` with `ALLOW_INTERACTIVE_AUTHORIZATION`.
/// Returns `Ok(())` on success OR if firewall is not installed; `Err(msg)` on denial/failure.
pub fn call_firewall_method(method: &str, on: bool) -> Result<(), String> {
    let conn = match connect_bus() {
        Ok(c) => c,
        Err(_) => {
            return Err("The firewall couldn't be reached (no system bus here).".to_string());
        }
    };
    let proxy = zbus::blocking::Proxy::new(&conn, FW_NAME, FW_OBJ, FW_IFACE)
        .map_err(|e| e.to_string())?;
    match proxy.call_with_flags::<_, _, ()>(
        method,
        zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
        &(on,),
    ) {
        Ok(_) => Ok(()),
        Err(e) => friendly_fw_error(&e.to_string()),
    }
}

pub fn call_firewall_set(on: bool) -> Result<(), String> {
    call_firewall_method("SetFileSharing", on)
}

/// A single save step in the Control Panel `Advanced sharing settings` pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveStep {
    UserGuests(bool),
    UserPublic(bool),
    RootBool(&'static str, bool),
    FirewallFileSharing(bool),
    FirewallDiscovery(bool),
}

/// Completion result from the background save worker.
#[derive(Debug, Clone)]
pub struct SaveOutcome {
    pub errors: Vec<String>,
    pub fw_errors: Vec<String>,
}

const NO_PRIVATE_NET_MSG: &str =
    "No Private network is connected. Set your home or office network to Private in NFUA Firewall first.";

/// Testable core executor for save steps with preflight Private-network check and
/// automatic rollback of `Sharing1` if the corresponding `Firewall1` call fails.
pub fn run_save_steps_with<FPre, FShare, FFw, FUser>(
    steps: Vec<SaveStep>,
    mut preflight_private: FPre,
    mut call_sharing: FShare,
    mut call_firewall: FFw,
    mut run_user: FUser,
) -> SaveOutcome
where
    FPre: FnMut() -> Result<bool, String>,
    FShare: FnMut(&str, bool) -> Result<(), String>,
    FFw: FnMut(&str, bool) -> Result<(), String>,
    FUser: FnMut(&SaveStep) -> Result<(), String>,
{
    let mut errors = Vec::new();
    let mut fw_errors = Vec::new();
    let needs_private = steps.iter().any(|s| {
        matches!(
            s,
            SaveStep::RootBool("SetFileSharing", true)
                | SaveStep::RootBool("SetDiscovery", true)
                | SaveStep::FirewallFileSharing(true)
                | SaveStep::FirewallDiscovery(true)
        )
    });
    if needs_private {
        match preflight_private() {
            Ok(true) => {}
            Ok(false) => {
                errors.push(NO_PRIVATE_NET_MSG.to_string());
                return SaveOutcome { errors, fw_errors };
            }
            Err(e) => {
                errors.push(e);
                return SaveOutcome { errors, fw_errors };
            }
        }
    }

    let mut enabled_fs = false;
    let mut enabled_disc = false;
    for step in steps {
        match step {
            SaveStep::UserGuests(_) | SaveStep::UserPublic(_) => {
                if let Err(e) = run_user(&step) {
                    errors.push(e);
                    break;
                }
            }
            SaveStep::RootBool(method, val) => {
                if let Err(e) = call_sharing(method, val) {
                    errors.push(e);
                    break;
                }
                if method == "SetFileSharing" && val {
                    enabled_fs = true;
                } else if method == "SetDiscovery" && val {
                    enabled_disc = true;
                }
            }
            SaveStep::FirewallFileSharing(want) => {
                if let Err(e) = call_firewall("SetFileSharing", want) {
                    fw_errors.push(e);
                    if want && enabled_fs {
                        if let Err(rb) = call_sharing("SetFileSharing", false) {
                            errors.push(format!("Rollback of file sharing failed: {rb}"));
                        }
                        enabled_fs = false;
                    }
                }
            }
            SaveStep::FirewallDiscovery(want) => {
                if let Err(e) = call_firewall("SetNetworkDiscovery", want) {
                    fw_errors.push(e);
                    if want && enabled_disc {
                        if let Err(rb) = call_sharing("SetDiscovery", false) {
                            errors.push(format!("Rollback of network discovery failed: {rb}"));
                        }
                        enabled_disc = false;
                    }
                }
            }
        }
    }
    SaveOutcome { errors, fw_errors }
}

/// Execute `steps` in order on a background thread without blocking X11.
pub fn spawn_save_steps(steps: Vec<SaveStep>) -> Receiver<SaveOutcome> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let outcome = run_save_steps_with(
            steps,
            firewall_has_private_network,
            call_sharing_bool,
            call_firewall_method,
            |step| match *step {
                SaveStep::UserGuests(guest_ok) => {
                    let conf = shares::Conf::load(None);
                    shares::set_guest_flags(guest_ok, &conf).map(|_| ())
                }
                SaveStep::UserPublic(turn_on) => {
                    let conf = shares::Conf::load(None);
                    let pub_dir = shares::public_dir();
                    if turn_on {
                        let existing = shares::read_shares(&conf);
                        let name = if shares::name_problem(shares::PUBLIC_NAME, &conf, &existing, &[])
                            .is_none()
                        {
                            shares::PUBLIC_NAME.to_string()
                        } else {
                            shares::unique_name(&pub_dir, &conf, &existing)
                        };
                        let guest = !conf.password_protected();
                        // Default Public folder to read-only for Everyone; write access requires explicit opt-in.
                        let acl = vec![
                            (shares::sid_of_me(), 'F'),
                            (shares::EVERYONE.to_string(), 'R'),
                        ];
                        shares::add_share(
                            &name,
                            &pub_dir,
                            &acl,
                            "Public folder",
                            guest,
                            false,
                            &conf,
                            false,
                        )
                        .map(|_| ())
                    } else {
                        shares::stop_sharing(&pub_dir, &conf).map(|_| ())
                    }
                }
                _ => Ok(()),
            },
        );
        let _ = tx.send(outcome);
    });
    rx
}

/// Run preflight Private-network check, `SetFileSharing(true)`, then `Firewall.SetFileSharing(true)`
/// with automatic rollback if `Firewall1` fails.
pub fn spawn_turn_on_sharing() -> Receiver<(Option<String>, Option<String>)> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        match firewall_has_private_network() {
            Ok(true) => {}
            Ok(false) => {
                let _ = tx.send((Some(NO_PRIVATE_NET_MSG.to_string()), None));
                return;
            }
            Err(e) => {
                let _ = tx.send((Some(e), None));
                return;
            }
        }
        if let Err(e) = call_sharing_bool("SetFileSharing", true) {
            let _ = tx.send((Some(e), None));
            return;
        }
        if let Err(fw_err) = call_firewall_set(true) {
            let _ = call_sharing_bool("SetFileSharing", false);
            let _ = tx.send((None, Some(fw_err)));
            return;
        }
        let _ = tx.send((None, None));
    });
    rx
}

/// Run `SetPassword(pw)` on a background thread without blocking X11.
pub fn spawn_set_password(password: String) -> Receiver<Result<(), String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = call_set_password(password);
        let _ = tx.send(res);
    });
    rx
}
