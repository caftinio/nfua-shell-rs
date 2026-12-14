//! Raw XInput2 watcher: key chords that also work while a fullscreen program holds the keyboard.
//!
//! Raw events reach the root no matter who grabbed the devices. They are only observed, never eaten.

use nfua_common_rs::lockwatch;
use nfua_common_rs::paths;
use nfua_common_rs::session;
use nfua_common_rs::shm_surface::{PhysicalKeys, XK_DELETE, XK_SUPER_L, XK_SUPER_R};
use std::os::unix::process::CommandExt as _;
use std::process::Stdio;
use x11rb::connection::Connection as _;
use x11rb::protocol::xinput::{self, XIEventMask};
use x11rb::protocol::xproto::{ButtonIndex, ConnectionExt as _, EventMask, GrabMode, ModMask, Window};
use x11rb::rust_connection::RustConnection;

const XK_KP_DELETE: u32 = 0xff9f;
const XI_ALL_MASTER_DEVICES: u16 = 1;
const SHIFT: u16 = 1;
const CTRL: u16 = 1 << 2;
const ALT: u16 = 1 << 3;
const BUTTONS: u16 = 0x1f00;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hook {
    /// Ctrl+Alt+Del
    Security,
    /// Super pressed and released with nothing in between.
    SuperTap,
}

impl Hook {
    /// `hooks` = the `raw_input_hooks` setting, `cad_free` = root released Ctrl+Alt+Del.
    fn enabled(self, hooks: bool, cad_free: bool) -> bool {
        match self {
            Self::Security => !cad_free,
            Self::SuperTap => hooks,
        }
    }
}

/// Whether there is anything to watch for. Ctrl+Alt+Del does not depend on the setting.
pub fn needed(hooks: bool) -> bool {
    hooks || !session::cad_rebind_allowed()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Super,
    Delete,
    Other,
}

impl Key {
    fn from_keysym(sym: u32) -> Self {
        match sym {
            XK_SUPER_L | XK_SUPER_R => Self::Super,
            XK_DELETE | XK_KP_DELETE => Self::Delete,
            _ => Self::Other,
        }
    }
}

/// The chord logic, free of any X connection.
#[derive(Debug, Default)]
pub struct Detector {
    armed: bool,
}

impl Detector {
    /// `held` = core modifier and button state before this press.
    pub fn press(&mut self, key: Key, held: u16) -> Option<Hook> {
        self.armed = key == Key::Super && held & (SHIFT | CTRL | ALT | BUTTONS) == 0;
        (key == Key::Delete && held & CTRL != 0 && held & ALT != 0).then_some(Hook::Security)
    }

    pub fn release(&mut self, key: Key) -> Option<Hook> {
        (key == Key::Super && std::mem::take(&mut self.armed)).then_some(Hook::SuperTap)
    }

    /// A mouse button or wheel step: Super+click is not a tap.
    pub fn button(&mut self) {
        self.armed = false;
    }

    /// True while a lone Super press is armed and button presses must be observed to cancel it.
    pub fn is_armed(&self) -> bool {
        self.armed
    }
}

/// XI2 raw event mask: `RAW_BUTTON_PRESS` is only selected while Super is actively armed so
/// gameplay clicks and scroll-wheel ticks cause zero WM wakeups.
pub fn raw_event_mask(super_armed: bool) -> XIEventMask {
    let mut mask = XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE;
    if super_armed {
        mask |= XIEventMask::RAW_BUTTON_PRESS;
    }
    mask
}

/// Modifier combinations for the Super+click cancellation passive grab on root.
fn super_button_modifiers() -> [ModMask; 4] {
    let (sup, lock, num) = (ModMask::M4, ModMask::LOCK, ModMask::M2);
    [sup, sup | lock, sup | num, sup | lock | num]
}

#[derive(Debug)]
pub struct Watcher {
    keys: PhysicalKeys,
    detector: Detector,
    button_selected: bool,
    /// Suspended while a fullscreen game runs and `nfua-sessiond` handles raw keys/Super/CAD.
    suspended: bool,
}

impl Watcher {
    pub fn start(conn: &RustConnection, root: Window) -> Option<Self> {
        let v = xinput::xi_query_version(conn, 2, 2).ok()?.reply().ok()?;
        // Before 2.1 raw events stop during grabs, which is all this is for.
        if (v.major_version, v.minor_version) < (2, 1) {
            return None;
        }
        select(conn, root, raw_event_mask(false))?;
        // Passive Super+button grab on root closes the microsecond race before dynamic
        // `RAW_BUTTON_PRESS` reaches the server while causing zero wakeups when Super is up.
        for m in super_button_modifiers() {
            let _ = conn.grab_button(
                false,
                root,
                EventMask::BUTTON_PRESS,
                GrabMode::SYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                ButtonIndex::ANY,
                m,
            );
        }
        Some(Self {
            keys: PhysicalKeys::from_connection(conn),
            detector: Detector::default(),
            button_selected: false,
            suspended: false,
        })
    }

    /// Suspend or resume XI2 raw event delivery. When suspended during fullscreen gameplay (with
    /// `nfua-sessiond` handling lone-Super and Ctrl+Alt+Del), the WM selects an empty XI2 mask so
    /// gameplay WASD keystrokes cause zero WM wakeups and zero CCD0 preemptions.
    pub fn set_suspended(&mut self, conn: &RustConnection, root: Window, suspended: bool) {
        if suspended == self.suspended {
            return;
        }
        let mask = if suspended {
            self.detector.button();
            self.button_selected = false;
            XIEventMask::default()
        } else {
            raw_event_mask(false)
        };
        let m = xinput::EventMask {
            deviceid: XI_ALL_MASTER_DEVICES,
            mask: vec![mask],
        };
        if xinput::xi_select_events(conn, root, &[m]).is_ok() {
            let _ = conn.flush();
            self.suspended = suspended;
        }
    }

    pub fn is_suspended(&self) -> bool {
        self.suspended
    }

    pub fn stop(self, conn: &RustConnection, root: Window) {
        let _ = select(conn, root, XIEventMask::default());
        for m in super_button_modifiers() {
            let _ = conn.ungrab_button(ButtonIndex::ANY, root, m);
        }
    }

    pub fn keymap_changed(&mut self, conn: &RustConnection) {
        self.keys = PhysicalKeys::from_connection(conn);
    }

    pub fn pressed(&mut self, conn: &RustConnection, root: Window, code: u32) -> Option<Hook> {
        let key = self.key(code);
        // The live state, not a tally of our own: that one would go stale across a console switch.
        let held = if key == Key::Other {
            0
        } else {
            conn.query_pointer(root).ok()?.reply().ok()?.mask.into()
        };
        let hook = self.detector.press(key, held);
        self.sync_button_mask(conn, root);
        hook
    }

    pub fn released(&mut self, conn: &RustConnection, root: Window, code: u32) -> Option<Hook> {
        let key = self.key(code);
        let hook = self.detector.release(key);
        self.sync_button_mask(conn, root);
        hook
    }

    pub fn button(&mut self, conn: &RustConnection, root: Window) {
        self.detector.button();
        self.sync_button_mask(conn, root);
    }

    fn sync_button_mask(&mut self, conn: &RustConnection, root: Window) {
        if self.suspended {
            return;
        }
        let want = self.detector.is_armed();
        if want == self.button_selected {
            return;
        }
        let m = xinput::EventMask {
            deviceid: XI_ALL_MASTER_DEVICES,
            mask: vec![raw_event_mask(want)],
        };
        if xinput::xi_select_events(conn, root, &[m]).is_ok() {
            let _ = conn.flush();
            self.button_selected = want;
        }
    }

    fn key(&self, code: u32) -> Key {
        Key::from_keysym(u8::try_from(code).map_or(0, |c| self.keys.group0_keysym(c)))
    }
}

fn select(conn: &RustConnection, root: Window, mask: XIEventMask) -> Option<()> {
    let m = xinput::EventMask { deviceid: XI_ALL_MASTER_DEVICES, mask: vec![mask] };
    xinput::xi_select_events(conn, root, &[m]).ok()?.check().ok()
}

/// Run the program behind `hook` unless it is switched off (`hooks` = the `raw_input_hooks` setting)
/// or the screen is locked.
pub fn launch(hook: Hook, hooks: bool) {
    if !hook.enabled(hooks, session::cad_rebind_allowed()) {
        return;
    }
    if lockwatch::is_session_locked_fast() {
        return;
    }
    let (applet, arg) = match hook {
        Hook::Security => ("nfua-cad", "--show"),
        Hook::SuperTap => ("nfua-startmenu", "--toggle"),
    };
    let mut cmd = paths::applet_command(applet);
    cmd.arg(arg).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: sigemptyset and sigprocmask are async-signal-safe and only touch the child.
    unsafe {
        cmd.pre_exec(|| {
            // The WM blocks its signals for signalfd; the child must not inherit that.
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            Ok(())
        });
    }
    if let Err(e) = paths::spawn_reaped(&mut cmd) {
        crate::wm::debug(&format!("{applet}: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lone_super_taps_only() {
        let mut d = Detector::default();
        assert_eq!(d.press(Key::Super, 0), None);
        assert_eq!(d.release(Key::Super), Some(Hook::SuperTap));
        assert_eq!(d.release(Key::Super), None, "once per press");
        // Super+other key, in both release orders.
        d.press(Key::Super, 0);
        d.press(Key::Other, 0);
        assert_eq!(d.release(Key::Other), None);
        assert_eq!(d.release(Key::Super), None);
        // Super+click, Ctrl+Super and Super while a button is held.
        d.press(Key::Super, 0);
        d.button();
        assert_eq!(d.release(Key::Super), None);
        for held in [CTRL, ALT, SHIFT, 0x100] {
            d.press(Key::Super, held);
            assert_eq!(d.release(Key::Super), None);
        }
        // Caps Lock and Num Lock do not matter.
        d.press(Key::Super, 0x12);
        assert_eq!(d.release(Key::Super), Some(Hook::SuperTap));
    }

    #[test]
    fn only_root_switches_the_security_chord_off() {
        for hooks in [false, true] {
            assert!(Hook::Security.enabled(hooks, false));
            assert!(!Hook::Security.enabled(hooks, true));
            for cad_free in [false, true] {
                assert_eq!(Hook::SuperTap.enabled(hooks, cad_free), hooks);
            }
        }
        assert!(needed(true));
    }

    #[test]
    fn security_chord_needs_both_modifiers() {
        let mut d = Detector::default();
        assert_eq!(d.press(Key::Delete, CTRL | ALT), Some(Hook::Security));
        assert_eq!(d.press(Key::Delete, CTRL | ALT | 0x12), Some(Hook::Security));
        assert_eq!(d.press(Key::Delete, CTRL), None);
        assert_eq!(d.press(Key::Delete, ALT), None);
        assert_eq!(d.press(Key::Other, CTRL | ALT), None);
        assert_eq!(Key::from_keysym(XK_KP_DELETE), Key::Delete);
    }

    #[test]
    fn raw_button_press_mask_is_only_selected_while_super_armed() {
        let idle = raw_event_mask(false);
        assert!(idle.contains(XIEventMask::RAW_KEY_PRESS));
        assert!(idle.contains(XIEventMask::RAW_KEY_RELEASE));
        assert!(!idle.contains(XIEventMask::RAW_BUTTON_PRESS));

        let armed = raw_event_mask(true);
        assert!(armed.contains(XIEventMask::RAW_KEY_PRESS));
        assert!(armed.contains(XIEventMask::RAW_KEY_RELEASE));
        assert!(armed.contains(XIEventMask::RAW_BUTTON_PRESS));

        let mut d = Detector::default();
        assert!(!d.is_armed());
        d.press(Key::Super, 0);
        assert!(d.is_armed());
        d.button();
        assert!(!d.is_armed());
        d.press(Key::Super, 0);
        assert!(d.is_armed());
        assert_eq!(d.release(Key::Super), Some(Hook::SuperTap));
        assert!(!d.is_armed());
    }
}
