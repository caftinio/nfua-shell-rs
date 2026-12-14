//! Hotkeys that also work while a fullscreen program holds the whole keyboard.
//!
//! No passive grab fires then, but raw XInput2 events still reach the root window. A press that also
//! arrives as an ordinary key event is dropped here, so every press counts exactly once.
//!
//! The layout switcher of [`crate::keyboard`] needs raw presses, releases and button presses on the
//! same window and device set; one selection here serves both, so neither turns the other's off.

use std::collections::VecDeque;

use x11rb::connection::Connection as _;
use x11rb::protocol::xinput::{self, XIEventMask};
use x11rb::protocol::xproto::{ConnectionExt as _, KeyPressEvent, Window, KEY_PRESS_EVENT};
use x11rb::rust_connection::RustConnection;

const XI_ALL_MASTER_DEVICES: u16 = 1;

#[derive(Debug, Default)]
pub struct RawKeys {
    /// Raw presses are wanted by a hotkey.
    watching: bool,
    /// Raw presses and releases are wanted by the layout switcher.
    switching: bool,
    /// Raw button presses are wanted right now (only while a switch trigger or Super is held).
    button_armed: bool,
    /// XInput 2.1+ has already been negotiated with the server.
    xi_ready: bool,
    /// The mask the server has now.
    selected: XIEventMask,
    /// Raw presses whose ordinary event may still be queued behind them.
    waiting: VecDeque<KeyPressEvent>,
    /// Keycode and time of the last press handed out by [`Self::take`].
    taken: Option<(u8, u32)>,
}

impl RawKeys {
    /// Start or stop watching raw key presses for hotkeys. Nothing is watched without a hotkey that needs
    /// it (or the layout switcher).
    pub fn watch(&mut self, conn: &RustConnection, root: Window, on: bool) {
        self.select(conn, root, on, self.switching, self.button_armed, true);
    }

    /// Start or stop the raw events of the layout switcher.
    pub fn watch_switch(&mut self, conn: &RustConnection, root: Window, on: bool) {
        let armed = on && self.button_armed;
        self.select(conn, root, self.watching, on, armed, true);
    }

    /// Arm or disarm `XIEventMask::RAW_BUTTON_PRESS` dynamically (only while a trigger key is held
    /// so gameplay mouse clicks and scroll ticks never wake the session daemon).
    pub fn set_button_armed(&mut self, conn: &RustConnection, root: Window, armed: bool) {
        if armed == self.button_armed {
            return;
        }
        self.select(conn, root, self.watching, self.switching, armed, false);
    }

    /// The one XI2 selection both users share. `RAW_BUTTON_PRESS` is only selected when
    /// `button_armed` is true.
    pub fn mask_for(hotkeys: bool, switch: bool, button_armed: bool) -> XIEventMask {
        let mut mask = XIEventMask::default();
        if hotkeys || switch {
            mask |= XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE;
        }
        if button_armed {
            mask |= XIEventMask::RAW_BUTTON_PRESS;
        }
        mask
    }

    fn select(
        &mut self,
        conn: &RustConnection,
        root: Window,
        hotkeys: bool,
        switch: bool,
        button_armed: bool,
        checked: bool,
    ) {
        let mask = Self::mask_for(hotkeys, switch, button_armed);
        if mask == self.selected {
            (self.watching, self.switching, self.button_armed) = (hotkeys, switch, button_armed);
            return;
        }
        if !self.xi_ready {
            // Before XInput 2.1 grabs hide raw events too.
            let version = xinput::xi_query_version(conn, 2, 2).ok().and_then(|c| c.reply().ok());
            if version.is_none_or(|v| (v.major_version, v.minor_version) < (2, 1)) {
                return;
            }
            self.xi_ready = true;
        }
        let sel = xinput::EventMask { deviceid: XI_ALL_MASTER_DEVICES, mask: vec![mask] };
        let ok = if checked {
            xinput::xi_select_events(conn, root, &[sel]).is_ok_and(|c| c.check().is_ok())
        } else {
            xinput::xi_select_events(conn, root, &[sel]).is_ok()
        };
        if ok {
            (self.watching, self.switching, self.button_armed, self.selected) =
                (hotkeys, switch, button_armed, mask);
            if !checked {
                let _ = conn.flush();
            }
        }
    }

    /// Raw events for the layout switcher are selected.
    pub fn switching(&self) -> bool {
        self.switching
    }

    pub fn watching(&self) -> bool {
        self.watching
    }

    /// Raw events of any kind are selected now.
    pub fn selected(&self) -> bool {
        self.selected != XIEventMask::default()
    }

    /// Remember a raw press with `state`, the modifiers that were down when it happened (taken from
    /// the raw event stream, in event order). Returns the server's modifier mask now (low 8 bits),
    /// which callers only use to forget modifier keys whose release was missed.
    ///
    /// The server queues both events of one press together, so this round trip also guarantees that
    /// the ordinary one, if there is any, has arrived before the event queue runs dry.
    pub fn press(&mut self, conn: &RustConnection, root: Window, detail: u8, time: u32, state: u16) -> Option<u16> {
        let p = conn.query_pointer(root).ok().and_then(|c| c.reply().ok())?;
        let now = u16::from(p.mask) & 0xff;
        self.waiting.push_back(KeyPressEvent {
            response_type: KEY_PRESS_EVENT,
            detail,
            sequence: 0,
            time,
            root,
            event: root,
            child: p.child,
            root_x: p.root_x,
            root_y: p.root_y,
            event_x: p.root_x,
            event_y: p.root_y,
            state: state.into(),
            same_screen: true,
        });
        Some(now)
    }

    /// An ordinary press arrived. `false` when it was handled as a raw one before: a frozen keyboard
    /// delivers it late.
    pub fn ordinary(&mut self, code: u8, time: u32) -> bool {
        self.waiting.retain(|k| (k.detail, k.time) != (code, time));
        self.taken != Some((code, time))
    }

    /// The next raw press nobody else delivered. Only for when the event queue is empty.
    pub fn take(&mut self) -> Option<KeyPressEvent> {
        let k = self.waiting.pop_front()?;
        self.taken = Some((k.detail, k.time));
        Some(k)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_press_counts_once() {
        let key = |detail, time| KeyPressEvent {
            response_type: KEY_PRESS_EVENT,
            detail,
            sequence: 0,
            time,
            root: 1,
            event: 1,
            child: 0,
            root_x: 0,
            root_y: 0,
            event_x: 0,
            event_y: 0,
            state: 8u16.into(),
            same_screen: true,
        };
        let mut raw = RawKeys { waiting: [key(23, 100), key(23, 180), key(9, 180)].into(), ..RawKeys::default() };
        assert!(raw.ordinary(23, 180), "the ordinary event wins");
        assert_eq!(raw.take().map(|k| (k.detail, k.time)), Some((23, 100)));
        assert!(!raw.ordinary(23, 100), "delivered late: already handled");
        assert!(raw.ordinary(23, 260), "the next press is a new one");
        assert_eq!(raw.take().map(|k| (k.detail, k.time)), Some((9, 180)));
        assert!(raw.take().is_none());
    }

    #[test]
    fn one_selection_serves_hotkeys_and_the_layout_switcher() {
        assert_eq!(RawKeys::mask_for(false, false, false), XIEventMask::default());
        let keys_only = XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE;
        assert_eq!(RawKeys::mask_for(true, false, false), keys_only);
        assert_eq!(
            RawKeys::mask_for(false, true, false),
            keys_only,
            "idle layout switcher must not select RAW_BUTTON_PRESS"
        );
        assert_eq!(
            RawKeys::mask_for(true, true, false),
            keys_only,
            "the switcher never drops the hotkeys' presses and keeps buttons disarmed at idle"
        );
        let all = keys_only | XIEventMask::RAW_BUTTON_PRESS;
        assert_eq!(RawKeys::mask_for(false, true, true), all);
        assert_eq!(RawKeys::mask_for(true, true, true), all);
    }
}
