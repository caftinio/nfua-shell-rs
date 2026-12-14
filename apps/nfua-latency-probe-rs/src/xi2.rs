//! XInput2 raw events: always available, no special rights.
//!
//! `RawMotion` / `RawButton*` are selected on the root window for all master devices and
//! filtered by `sourceid` (the slave pointer). The raw valuators are the unaccelerated driver
//! values. The X server's own `time` field is milliseconds, so receipt is stamped with
//! `CLOCK_MONOTONIC` once per wakeup instead: this measures *delivery*, not USB timing.

use nfua_common_rs::input_timing::{fp3232, raw_xy_from_mask};
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as _, DeviceType, XIEventMask};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};

/// `XIAllMasterDevices`.
pub const ALL_MASTERS: u16 = 1;
/// `XIAllDevices`.
pub const ALL_DEVICES: u16 = 0;

/// A slave pointer as X sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XiPointer {
    pub id: u16,
    pub name: String,
    /// `Device Node` property (e.g. `/dev/input/event7`), when the driver sets one.
    pub node: Option<String>,
    pub enabled: bool,
}

/// Check XI 2.1+ and select raw motion, buttons and keys on `root` (keys are measured only while
/// the probe window has the focus).
pub fn select_raw<C: Connection>(conn: &C, root: u32) -> Result<(), String> {
    let ver = conn
        .xinput_xi_query_version(2, 2)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|_| "XInput2 is not available".to_string())?;
    if (ver.major_version, ver.minor_version) < (2, 1) {
        return Err("XInput 2.1 or newer is needed for raw events".into());
    }
    // Checked: a server that refuses the selection must say so, not look like an idle mouse.
    conn.xinput_xi_select_events(
        root,
        &[
            xinput::EventMask {
                deviceid: ALL_MASTERS,
                mask: vec![
                    XIEventMask::RAW_MOTION
                        | XIEventMask::RAW_BUTTON_PRESS
                        | XIEventMask::RAW_BUTTON_RELEASE
                        | XIEventMask::RAW_KEY_PRESS
                        | XIEventMask::RAW_KEY_RELEASE,
                ],
            },
            xinput::EventMask { deviceid: ALL_DEVICES, mask: vec![XIEventMask::HIERARCHY] },
        ],
    )
    .map_err(|e| e.to_string())?
    .check()
    .map_err(|e| format!("the X server refused raw input events: {e}"))?;
    conn.flush().map_err(|e| e.to_string())
}

/// Every slave pointer with its `Device Node`.
pub fn list_pointers<C: Connection>(conn: &C) -> Vec<XiPointer> {
    let Ok(Ok(reply)) = conn.xinput_xi_query_device(ALL_DEVICES).map(|c| c.reply()) else {
        return Vec::new();
    };
    let node_atom = conn
        .intern_atom(true, b"Device Node")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .filter(|&a| a != 0);
    let mut out = Vec::new();
    for d in reply.infos {
        if d.type_ != DeviceType::SLAVE_POINTER {
            continue;
        }
        let name = String::from_utf8_lossy(&d.name).into_owned();
        let node = node_atom.and_then(|atom| {
            let r = conn
                .xinput_xi_get_property(d.deviceid, false, atom, u32::from(AtomEnum::ANY), 0, 256)
                .ok()?
                .reply()
                .ok()?;
            let bytes: Vec<u8> = match r.items {
                xinput::XIGetPropertyItems::Data8(v) => v,
                _ => return None,
            };
            let s = String::from_utf8_lossy(&bytes).trim_end_matches('\0').to_string();
            (!s.is_empty()).then_some(s)
        });
        out.push(XiPointer { id: d.deviceid, name, node, enabled: d.enabled });
    }
    out.sort_by_key(|p| p.id);
    out
}

/// The enabled slave keyboards' device ids.
pub fn list_keyboards<C: Connection>(conn: &C) -> Vec<u16> {
    let Ok(Ok(reply)) = conn.xinput_xi_query_device(ALL_DEVICES).map(|c| c.reply()) else {
        return Vec::new();
    };
    reply.infos.iter().filter(|d| d.type_ == DeviceType::SLAVE_KEYBOARD && d.enabled).map(|d| d.deviceid).collect()
}

/// The libinput property atoms, interned only if the server already knows them (no libinput
/// driver loaded: `None`, and no atoms are created).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccelAtoms {
    pub profile: u32,
    pub speed: u32,
}

impl AccelAtoms {
    pub fn get<C: Connection>(conn: &C) -> Option<Self> {
        let atom = |name: &[u8]| conn.intern_atom(true, name).ok()?.reply().ok().map(|r| r.atom).filter(|&a| a != 0);
        Some(Self { profile: atom(b"libinput Accel Profile Enabled")?, speed: atom(b"libinput Accel Speed")? })
    }
}

/// One XI property of `device` as bytes (format 8) or 32-bit words (format 32).
fn xi_prop<C: Connection>(conn: &C, device: u16, prop: u32) -> Option<xinput::XIGetPropertyItems> {
    let r = conn.xinput_xi_get_property(device, false, prop, u32::from(AtomEnum::ANY), 0, 16).ok()?.reply().ok()?;
    (r.num_items > 0).then_some(r.items)
}

/// The libinput acceleration of `device`, read straight from the server (no subprocess).
pub fn read_accel<C: Connection>(conn: &C, atoms: Option<AccelAtoms>, device: u16) -> nfua_probe_core::accel::MouseAccelState {
    use nfua_probe_core::accel::MouseAccelState;
    let Some(a) = atoms else {
        return MouseAccelState::from_libinput(None, None);
    };
    let profile = match xi_prop(conn, device, a.profile) {
        Some(xinput::XIGetPropertyItems::Data8(v)) => Some(v),
        _ => None,
    };
    let speed = match xi_prop(conn, device, a.speed) {
        Some(xinput::XIGetPropertyItems::Data32(v)) => v.first().map(|&w| f32::from_bits(w)),
        _ => None,
    };
    MouseAccelState::from_libinput(profile.as_deref(), speed)
}

/// The pointer whose acceleration matters: the measured one, else the first enabled physical
/// pointer that has libinput's profile property, else the first enabled physical pointer.
pub fn accel_device<C: Connection>(conn: &C, atoms: Option<AccelAtoms>, list: &[XiPointer], measured: Option<u16>) -> Option<u16> {
    if let Some(id) = measured.filter(|id| list.iter().any(|p| p.id == *id)) {
        return Some(id);
    }
    let physical = || list.iter().filter(|p| p.enabled && !p.name.contains("XTEST"));
    atoms
        .and_then(|a| physical().find(|p| xi_prop(conn, p.id, a.profile).is_some()))
        .or_else(|| physical().next())
        .map(|p| p.id)
}

/// Property and hierarchy changes of every device on `win`: a toggled acceleration or a
/// plugged mouse wakes the window once, nothing else does.
pub fn select_changes<C: Connection>(conn: &C, win: u32) {
    // XI2 events reach a client only after it announced its XI2 version.
    if conn.xinput_xi_query_version(2, 2).ok().and_then(|c| c.reply().ok()).is_none() {
        return;
    }
    let _ = conn.xinput_xi_select_events(win, &[xinput::EventMask { deviceid: ALL_DEVICES, mask: vec![XIEventMask::PROPERTY | XIEventMask::HIERARCHY] }]);
}

/// What the input thread needs from one raw event.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Raw {
    Motion { source: u16, dx: f64, dy: f64 },
    Button { source: u16 },
    /// A key went down or up (X key code: the kernel code + 8 under the evdev rules).
    Key { source: u16, keycode: u32, down: bool },
    /// Pointer or keyboard plugged in, unplugged, enabled or disabled.
    Hierarchy,
}

/// Decode a raw XI2 event; `None` for anything else.
pub fn decode(ev: &x11rb::protocol::Event, vals: &mut Vec<f64>) -> Option<Raw> {
    use x11rb::protocol::Event;
    match ev {
        Event::XinputRawMotion(rm) => {
            if rm.valuator_mask.first().is_none_or(|&w| w & 0b11 == 0) {
                return None;
            }
            vals.clear();
            vals.extend(rm.axisvalues_raw.iter().map(|v| fp3232(v.integral, v.frac)));
            let (dx, dy) = raw_xy_from_mask(&rm.valuator_mask, vals);
            if dx == 0.0 && dy == 0.0 {
                return None;
            }
            Some(Raw::Motion { source: rm.sourceid, dx, dy })
        }
        Event::XinputRawButtonPress(b) | Event::XinputRawButtonRelease(b) => Some(Raw::Button { source: b.sourceid }),
        // Auto-repeat is no transition.
        Event::XinputRawKeyPress(k) if u32::from(k.flags) & u32::from(xinput::KeyEventFlags::KEY_REPEAT) != 0 => None,
        Event::XinputRawKeyPress(k) => Some(Raw::Key { source: k.sourceid, keycode: k.detail, down: true }),
        Event::XinputRawKeyRelease(k) => Some(Raw::Key { source: k.sourceid, keycode: k.detail, down: false }),
        Event::XinputHierarchy(_) => Some(Raw::Hierarchy),
        _ => None,
    }
}

/// The XI2 device whose `Device Node` is `node`.
pub fn id_for_node(list: &[XiPointer], node: &str) -> Option<u16> {
    list.iter().find(|p| p.node.as_deref() == Some(node)).map(|p| p.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nodes_map_to_device_ids() {
        let list = vec![
            XiPointer { id: 4, name: "Virtual core XTEST pointer".into(), node: None, enabled: true },
            XiPointer { id: 9, name: "Mouse".into(), node: Some("/dev/input/event7".into()), enabled: true },
        ];
        assert_eq!(id_for_node(&list, "/dev/input/event7"), Some(9));
        assert_eq!(id_for_node(&list, "/dev/input/event8"), None);
    }

    #[test]
    fn raw_motion_ignores_scroll_axes_and_zero_xy() {
        // B09: XI_RawMotion on scroll axes (bits 2/3) or with (0, 0) must not inject fake motions.
        let mk = |mask: Vec<u32>, vals_raw: Vec<(i32, u32)>| {
            x11rb::protocol::Event::XinputRawMotion(xinput::RawMotionEvent {
                response_type: 35,
                extension: 131,
                sequence: 1,
                length: 0,
                event_type: 17,
                deviceid: 2,
                time: 0,
                detail: 0,
                sourceid: 9,
                flags: 0u32.into(),
                valuator_mask: mask,
                axisvalues: vec![],
                axisvalues_raw: vals_raw.into_iter().map(|(integral, frac)| xinput::Fp3232 { integral, frac }).collect(),
            })
        };
        let mut buf = Vec::new();
        // Scroll wheel on axis 2 (mask = 0b100): ignored.
        assert_eq!(decode(&mk(vec![0b0100], vec![(120, 0)]), &mut buf), None);
        // X/Y bits set but both deltas are 0: ignored.
        assert_eq!(decode(&mk(vec![0b0011], vec![(0, 0), (0, 0)]), &mut buf), None);
        // Real X/Y motion: decoded.
        assert_eq!(decode(&mk(vec![0b0011], vec![(3, 0), (-2, 0)]), &mut buf), Some(Raw::Motion { source: 9, dx: 3.0, dy: -2.0 }));
    }
}
