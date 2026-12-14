//! Kernel `input_event` reader: microsecond `CLOCK_MONOTONIC` stamps straight from the USB
//! interrupt handler.
//!
//! * The node is opened `O_RDONLY | O_NONBLOCK | O_CLOEXEC` and **never grabbed** (`EVIOCGRAB`
//!   would take the mouse away from Xorg). `EVIOCSCLOCKID` only changes the clock of this one fd.
//! * A *frame* is every event up to `SYN_REPORT`; a *packet* is a frame that moved, scrolled or
//!   pressed a button. `SYN_DROPPED` means the kernel buffer overflowed: everything up to the
//!   next `SYN_REPORT` is thrown away and counted as `overflow` (the probe fell behind; not a
//!   mouse fault). The first packet after it carries [`Packet::resync`], so every consumer
//!   breaks its intervals and pairing there instead of bridging the hole.
//! * Replay files (`.evbin`) are the raw kernel stream: `cat /dev/input/eventN > x.evbin`.
//!
//! Every sysfs reader takes a root so tests run against a fixture tree.

use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use nfua_common_rs::input_timing::{parse_b_interval, poll_hz};

/// `struct input_event` on 64-bit Linux: `i64 sec, i64 usec, u16 type, u16 code, i32 value`.
pub const EVENT_SIZE: usize = 24;

// The parser reads exactly that layout: a target with another `input_event` must not build.
#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
compile_error!("the evdev reader decodes the 24-byte input_event of 64-bit Linux only");
const _: () = assert!(std::mem::size_of::<libc::input_event>() == EVENT_SIZE);
const _: () = assert!(std::mem::offset_of!(libc::input_event, type_) == 16);
const _: () = assert!(std::mem::offset_of!(libc::input_event, value) == 20);

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const SYN_REPORT: u16 = 0;
pub const SYN_DROPPED: u16 = 3;
pub const REL_X: u16 = 0;
pub const REL_Y: u16 = 1;
pub const REL_HWHEEL: u16 = 6;
pub const REL_WHEEL: u16 = 8;
pub const REL_WHEEL_HI_RES: u16 = 11;
pub const REL_HWHEEL_HI_RES: u16 = 12;

/// One decoded `input_event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEvent {
    pub t_ns: u64,
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

impl InputEvent {
    pub fn parse(b: &[u8]) -> Option<Self> {
        let b: &[u8; EVENT_SIZE] = b.get(..EVENT_SIZE)?.try_into().ok()?;
        let sec = i64::from_ne_bytes(b[0..8].try_into().ok()?);
        let usec = i64::from_ne_bytes(b[8..16].try_into().ok()?);
        let t_ns = (sec.max(0) as u64).saturating_mul(1_000_000_000).saturating_add((usec.max(0) as u64).saturating_mul(1000));
        Some(Self {
            t_ns,
            kind: u16::from_ne_bytes([b[16], b[17]]),
            code: u16::from_ne_bytes([b[18], b[19]]),
            value: i32::from_ne_bytes([b[20], b[21], b[22], b[23]]),
        })
    }

    /// Encode (tests and fixtures).
    pub fn encode(&self) -> [u8; EVENT_SIZE] {
        let mut out = [0u8; EVENT_SIZE];
        out[0..8].copy_from_slice(&((self.t_ns / 1_000_000_000) as i64).to_ne_bytes());
        out[8..16].copy_from_slice(&(((self.t_ns % 1_000_000_000) / 1000) as i64).to_ne_bytes());
        out[16..18].copy_from_slice(&self.kind.to_ne_bytes());
        out[18..20].copy_from_slice(&self.code.to_ne_bytes());
        out[20..24].copy_from_slice(&self.value.to_ne_bytes());
        out
    }
}

/// One packet: the summed contents of a frame that did something.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Packet {
    pub t_ns: u64,
    pub dx: i32,
    pub dy: i32,
    pub wheel: i32,
    pub buttons: u16,
    /// The first packet after a `SYN_DROPPED`: reports in front of it were lost by the kernel
    /// buffer, so nothing may be measured across the gap.
    pub resync: bool,
}

impl Packet {
    pub fn moved(&self) -> bool {
        self.dx != 0 || self.dy != 0
    }
}

/// Splits the kernel stream into packets.
#[derive(Debug, Default, Clone)]
pub struct FrameParser {
    cur: Packet,
    any: bool,
    dropping: bool,
    /// A `SYN_DROPPED` was seen and no packet has carried `resync` yet.
    resync_pending: bool,
    partial: Vec<u8>,
    /// `SYN_DROPPED` seen (kernel buffer overflowed).
    pub overflow: u64,
    /// Frames that carried nothing a pointer test cares about (e.g. `MSC_SCAN` only).
    pub empty_frames: u64,
}

impl FrameParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one event; returns the finished packet on `SYN_REPORT`.
    pub fn push(&mut self, ev: InputEvent) -> Option<Packet> {
        match (ev.kind, ev.code) {
            (EV_SYN, SYN_DROPPED) => {
                self.overflow += 1;
                self.dropping = true;
                self.resync_pending = true;
                self.cur = Packet::default();
                self.any = false;
                None
            }
            (EV_SYN, SYN_REPORT) => {
                if self.dropping {
                    self.dropping = false;
                    self.cur = Packet::default();
                    self.any = false;
                    return None;
                }
                let done = std::mem::take(&mut self.cur);
                let any = std::mem::replace(&mut self.any, false);
                if any {
                    let resync = std::mem::replace(&mut self.resync_pending, false);
                    Some(Packet { t_ns: ev.t_ns, resync, ..done })
                } else {
                    self.empty_frames += 1;
                    None
                }
            }
            _ if self.dropping => None,
            (EV_REL, REL_X) => {
                self.cur.dx = self.cur.dx.saturating_add(ev.value);
                self.any = true;
                None
            }
            (EV_REL, REL_Y) => {
                self.cur.dy = self.cur.dy.saturating_add(ev.value);
                self.any = true;
                None
            }
            (EV_REL, REL_WHEEL | REL_HWHEEL | REL_WHEEL_HI_RES | REL_HWHEEL_HI_RES) => {
                self.cur.wheel = self.cur.wheel.saturating_add(ev.value);
                self.any = true;
                None
            }
            (EV_KEY, 0x110..=0x117) => {
                self.cur.buttons = self.cur.buttons.saturating_add(1);
                self.any = true;
                None
            }
            _ => None,
        }
    }

    /// A `SYN_DROPPED` was read and no packet behind it has been returned yet.
    pub fn resync_pending(&self) -> bool {
        self.resync_pending
    }

    /// Feed raw bytes (any split); packets are appended to `out`.
    pub fn push_bytes(&mut self, bytes: &[u8], out: &mut Vec<Packet>) {
        let mut rest = bytes;
        if !self.partial.is_empty() {
            let need = EVENT_SIZE - self.partial.len();
            let take = need.min(rest.len());
            self.partial.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.partial.len() < EVENT_SIZE {
                return;
            }
            let buf = std::mem::take(&mut self.partial);
            if let Some(p) = InputEvent::parse(&buf).and_then(|e| self.push(e)) {
                out.push(p);
            }
        }
        let (chunks, remainder) = rest.as_chunks::<EVENT_SIZE>();
        for c in chunks {
            if let Some(p) = InputEvent::parse(c).and_then(|e| self.push(e)) {
                out.push(p);
            }
        }
        self.partial.extend_from_slice(remainder);
    }
}

/// Decode a whole replay file into packets; returns `(packets, overflow)`.
pub fn parse_stream(bytes: &[u8]) -> (Vec<Packet>, u64) {
    let mut p = FrameParser::new();
    let mut out = Vec::with_capacity(bytes.len() / (EVENT_SIZE * 3));
    p.push_bytes(bytes, &mut out);
    (out, p.overflow)
}

// ---------------------------------------------------------------------------
// Node discovery (sysfs)
// ---------------------------------------------------------------------------

/// A relative pointer's event node.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerNode {
    /// `eventN`.
    pub name: String,
    /// `/dev/input/eventN`.
    pub dev: PathBuf,
    /// Device name from sysfs.
    pub label: String,
    /// USB interrupt endpoint data, when the mouse is on USB.
    pub usb: Option<UsbRate>,
}

/// The configured report rate of a USB pointer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UsbRate {
    pub speed_mbps: f64,
    pub b_interval: u8,
    pub hz: u32,
}

/// `capabilities/rel` (hex words, most significant first) has REL_X and REL_Y.
pub fn rel_has_xy(caps: &str) -> bool {
    let last = caps.split_whitespace().last().unwrap_or("0");
    u64::from_str_radix(last, 16).is_ok_and(|w| w & 0b11 == 0b11)
}

fn read_trim(p: &Path) -> String {
    fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
}

/// Walk from the input device up to its USB interface and read the interrupt-IN `bInterval` and
/// the bus speed.
pub fn usb_rate_of(input_dev: &Path) -> Option<UsbRate> {
    let mut dir = fs::canonicalize(input_dev).ok()?;
    for _ in 0..12 {
        if dir.join("bInterfaceClass").exists() {
            let mut best: Option<u8> = None;
            for e in fs::read_dir(&dir).ok()?.flatten() {
                let name = e.file_name();
                let name = name.to_string_lossy();
                if !name.starts_with("ep_") {
                    continue;
                }
                let ep = e.path();
                let in_dir = read_trim(&ep.join("direction")) == "in"
                    || u8::from_str_radix(name.trim_start_matches("ep_"), 16).is_ok_and(|a| a & 0x80 != 0);
                if !in_dir || !read_trim(&ep.join("type")).eq_ignore_ascii_case("interrupt") {
                    continue;
                }
                if let Some(b) = parse_b_interval(&read_trim(&ep.join("bInterval"))) {
                    best = Some(best.map_or(b, |x| x.min(b)));
                }
            }
            let parent = dir.parent()?;
            let speed: f64 = read_trim(&parent.join("speed")).parse().ok()?;
            let b = best?;
            return Some(UsbRate { speed_mbps: speed, b_interval: b, hz: poll_hz(speed, b) });
        }
        dir = dir.parent()?.to_path_buf();
    }
    None
}

/// Every relative pointer node under `root/sys/class/input`, sorted by event number.
pub fn list_pointers(root: &Path) -> Vec<PointerNode> {
    let base = root.join("sys/class/input");
    let Ok(rd) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut out: Vec<(u32, PointerNode)> = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(num) = name.strip_prefix("event").and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let dev_dir = e.path().join("device");
        if !rel_has_xy(&read_trim(&dev_dir.join("capabilities/rel"))) {
            continue;
        }
        let label = read_trim(&dev_dir.join("name"));
        out.push((
            num,
            PointerNode {
                dev: root.join("dev/input").join(&name),
                name,
                label,
                usb: usb_rate_of(&dev_dir),
            },
        ));
    }
    out.sort_by_key(|(n, _)| *n);
    out.into_iter().map(|(_, p)| p).collect()
}

/// Keys a keyboard that types has: Q, A, Z and Space (a power button or a mouse's
/// extra buttons have none of them).
pub const TYPING_KEYS: [u16; 4] = [16, 30, 44, 57];

/// `capabilities/key` (hex words, most significant first) has [`TYPING_KEYS`] (all in the lowest
/// 64-bit word).
pub fn key_caps_type(caps: &str) -> bool {
    let last = caps.split_whitespace().last().unwrap_or("0");
    u64::from_str_radix(last, 16).is_ok_and(|w| TYPING_KEYS.iter().all(|&k| w & (1 << k) != 0))
}

/// Every keyboard node under `root/sys/class/input`, sorted by event number.
pub fn list_keyboards(root: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(root.join("sys/class/input")) else {
        return Vec::new();
    };
    let mut out: Vec<(u32, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let num = name.strip_prefix("event")?.parse::<u32>().ok()?;
            key_caps_type(&read_trim(&e.path().join("device/capabilities/key"))).then(|| (num, root.join("dev/input").join(&name)))
        })
        .collect();
    out.sort_by_key(|(n, _)| *n);
    out.into_iter().map(|(_, p)| p).collect()
}

/// A keyboard key code (`KEY_*`), not a mouse / joystick button (`BTN_*`, 0x100–0x15f).
pub fn is_key_code(code: u16) -> bool {
    (1..0x100).contains(&code) || (0x160..0x300).contains(&code)
}

/// What a keyboard stream says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyItem {
    /// A press (`down`) or release; auto-repeat (`value 2`) never shows up.
    Key { t_ns: u64, code: u16, down: bool },
    /// The kernel buffer overflowed: events in front of the next report were lost.
    Dropped,
}

/// Splits a keyboard stream into key transitions.
#[derive(Debug, Default, Clone)]
pub struct KeyParser {
    dropping: bool,
    partial: Vec<u8>,
    /// `SYN_DROPPED` seen.
    pub overflow: u64,
}

impl KeyParser {
    pub fn push(&mut self, ev: InputEvent) -> Option<KeyItem> {
        match (ev.kind, ev.code) {
            (EV_SYN, SYN_DROPPED) => {
                self.overflow += 1;
                self.dropping = true;
                Some(KeyItem::Dropped)
            }
            (EV_SYN, SYN_REPORT) => {
                self.dropping = false;
                None
            }
            _ if self.dropping => None,
            (EV_KEY, code) if is_key_code(code) && (ev.value == 0 || ev.value == 1) => Some(KeyItem::Key { t_ns: ev.t_ns, code, down: ev.value == 1 }),
            _ => None,
        }
    }

    /// Feed raw bytes (any split); items are appended to `out`.
    pub fn push_bytes(&mut self, bytes: &[u8], out: &mut Vec<KeyItem>) {
        let mut rest = bytes;
        if !self.partial.is_empty() {
            let take = (EVENT_SIZE - self.partial.len()).min(rest.len());
            self.partial.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.partial.len() < EVENT_SIZE {
                return;
            }
            let buf = std::mem::take(&mut self.partial);
            if let Some(k) = InputEvent::parse(&buf).and_then(|e| self.push(e)) {
                out.push(k);
            }
        }
        let (chunks, remainder) = rest.as_chunks::<EVENT_SIZE>();
        for c in chunks {
            if let Some(k) = InputEvent::parse(c).and_then(|e| self.push(e)) {
                out.push(k);
            }
        }
        self.partial.extend_from_slice(remainder);
    }
}

// ---------------------------------------------------------------------------
// Opening a node
// ---------------------------------------------------------------------------

const fn ioc(dir: u64, ty: u8, nr: u8, size: u64) -> u64 {
    (dir << 30) | (size << 16) | ((ty as u64) << 8) | nr as u64
}
const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;

/// `EVIOCGBIT(ev, len)`.
pub const fn eviocgbit(ev: u8, len: u64) -> u64 {
    ioc(IOC_READ, b'E', 0x20 + ev, len)
}
/// `EVIOCSCLOCKID` (`_IOW('E', 0xa0, int)`).
pub const EVIOCSCLOCKID: u64 = ioc(IOC_WRITE, b'E', 0xa0, 4);

/// Why kernel timestamps are not available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// `EACCES`: the opt-in pointer `uaccess` rule is not installed.
    NoAccess,
    /// The node is not a relative pointer.
    NotPointer,
    Other(String),
}

fn open_fd(path: &Path) -> Result<OwnedFd, OpenError> {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).map_err(|e| OpenError::Other(e.to_string()))?;
    // SAFETY: valid NUL-terminated path; the fd is owned below.
    let raw = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if raw < 0 {
        let e = io::Error::last_os_error();
        return Err(if e.raw_os_error() == Some(libc::EACCES) || e.raw_os_error() == Some(libc::EPERM) {
            OpenError::NoAccess
        } else {
            OpenError::Other(e.to_string())
        });
    }
    // SAFETY: `raw` is a fresh fd we own.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// Stamp this fd's events on `CLOCK_MONOTONIC`.
fn set_monotonic(fd: &OwnedFd) -> Result<(), OpenError> {
    let clock: libc::c_int = libc::CLOCK_MONOTONIC;
    // SAFETY: EVIOCSCLOCKID reads one int; it only affects this fd.
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCSCLOCKID as _, &clock) };
    if rc < 0 {
        return Err(OpenError::Other(io::Error::last_os_error().to_string()));
    }
    Ok(())
}

/// An open, non-grabbed event node on the monotonic clock.
#[derive(Debug)]
pub struct EvdevNode {
    fd: OwnedFd,
    pub path: PathBuf,
}

impl EvdevNode {
    pub fn open(path: &Path) -> Result<Self, OpenError> {
        let fd = open_fd(path)?;
        let mut bits = [0u8; 4];
        // SAFETY: the buffer is 4 bytes, as encoded in the request.
        let n = unsafe { libc::ioctl(fd.as_raw_fd(), eviocgbit(EV_REL as u8, 4) as _, bits.as_mut_ptr()) };
        if n < 0 || bits[0] & 0b11 != 0b11 {
            return Err(OpenError::NotPointer);
        }
        set_monotonic(&fd)?;
        Ok(Self { fd, path: path.to_path_buf() })
    }

    /// A keyboard node (it types letters); never grabbed, so typing still reaches every window.
    pub fn open_keyboard(path: &Path) -> Result<Self, OpenError> {
        let fd = open_fd(path)?;
        let mut bits = [0u8; 96];
        // SAFETY: the buffer is 96 bytes, as encoded in the request.
        let n = unsafe { libc::ioctl(fd.as_raw_fd(), eviocgbit(EV_KEY as u8, 96) as _, bits.as_mut_ptr()) };
        let has = |code: usize| bits.get(code / 8).is_some_and(|b| b & (1 << (code % 8)) != 0);
        if n < 0 || !TYPING_KEYS.iter().all(|&c| has(usize::from(c))) {
            return Err(OpenError::NotPointer);
        }
        set_monotonic(&fd)?;
        Ok(Self { fd, path: path.to_path_buf() })
    }

    pub fn raw_fd(&self) -> i32 {
        self.fd.as_raw_fd()
    }

    #[cfg(test)]
    pub(crate) fn from_raw_for_test(raw_fd: i32, path: PathBuf) -> Self {
        // SAFETY: caller transfers ownership of a valid open fd.
        Self { fd: unsafe { OwnedFd::from_raw_fd(raw_fd) }, path }
    }

    /// Read whatever is queued into `buf`; `Ok(0)` when nothing is.
    pub fn read_into(&self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: `buf` is valid for its length.
        let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                return Ok(0);
            }
            return Err(e);
        }
        Ok(n as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(t: u64, kind: u16, code: u16, value: i32) -> InputEvent {
        InputEvent { t_ns: t, kind, code, value }
    }

    fn bytes(evs: &[InputEvent]) -> Vec<u8> {
        evs.iter().flat_map(|e| e.encode()).collect()
    }

    #[test]
    fn events_round_trip_at_microsecond_resolution() {
        let e = ev(123_456_789_000, EV_REL, REL_X, -7);
        assert_eq!(InputEvent::parse(&e.encode()), Some(e));
        assert_eq!(InputEvent::parse(&[0u8; 10]), None);
        assert_eq!(std::mem::size_of::<libc::input_event>(), EVENT_SIZE);
    }

    #[test]
    fn frames_become_packets() {
        let s = bytes(&[
            ev(1000, EV_REL, REL_X, 3),
            ev(1000, EV_REL, REL_Y, -2),
            ev(1000, 4, 4, 0x90001), // MSC_SCAN only matters to keyboards
            ev(1000, EV_SYN, SYN_REPORT, 0),
            ev(2000, 4, 4, 1),
            ev(2000, EV_SYN, SYN_REPORT, 0),
            ev(3000, EV_KEY, 0x110, 1),
            ev(3000, EV_SYN, SYN_REPORT, 0),
            ev(4000, EV_REL, REL_WHEEL, 1),
            ev(4000, EV_REL, REL_WHEEL_HI_RES, 120),
            ev(4000, EV_SYN, SYN_REPORT, 0),
        ]);
        let (p, overflow) = parse_stream(&s);
        assert_eq!(overflow, 0);
        assert_eq!(p.len(), 3);
        assert_eq!((p[0].t_ns, p[0].dx, p[0].dy), (1000, 3, -2));
        assert!(p[0].moved());
        assert_eq!(p[1].buttons, 1);
        assert_eq!(p[2].wheel, 121);
    }

    #[test]
    fn syn_dropped_mid_frame_resyncs_at_the_next_report() {
        let s = bytes(&[
            ev(1000, EV_REL, REL_X, 1),
            ev(1000, EV_SYN, SYN_REPORT, 0),
            ev(2000, EV_REL, REL_X, 5),
            ev(2000, EV_SYN, SYN_DROPPED, 0),
            ev(2100, EV_REL, REL_X, 9),
            ev(2100, EV_REL, REL_Y, 9),
            ev(2100, EV_SYN, SYN_REPORT, 0),
            ev(3000, EV_REL, REL_Y, 4),
            ev(3000, EV_SYN, SYN_REPORT, 0),
        ]);
        let (p, overflow) = parse_stream(&s);
        assert_eq!(overflow, 1);
        assert_eq!(p.iter().map(|x| (x.t_ns, x.dx, x.dy)).collect::<Vec<_>>(), vec![(1000, 1, 0), (3000, 0, 4)]);
        assert_eq!(p.iter().map(|x| x.resync).collect::<Vec<_>>(), vec![false, true], "the first packet after the drop marks it");
    }

    #[test]
    fn the_resync_mark_survives_a_read_boundary() {
        let mut parser = FrameParser::new();
        let mut out = Vec::new();
        parser.push_bytes(&bytes(&[ev(1_000_000, EV_REL, REL_X, 1), ev(1_000_000, EV_SYN, SYN_DROPPED, 0)]), &mut out);
        assert!(out.is_empty());
        assert!(parser.resync_pending(), "the reader learns about the hole before any packet behind it");
        parser.push_bytes(&bytes(&[ev(1_100_000, EV_SYN, SYN_REPORT, 0), ev(1_200_000, EV_REL, REL_X, 2), ev(1_200_000, EV_SYN, SYN_REPORT, 0)]), &mut out);
        parser.push_bytes(&bytes(&[ev(1_300_000, EV_REL, REL_X, 3), ev(1_300_000, EV_SYN, SYN_REPORT, 0)]), &mut out);
        assert_eq!(out.iter().map(|x| (x.t_ns, x.resync)).collect::<Vec<_>>(), vec![(1_200_000, true), (1_300_000, false)]);
    }

    #[test]
    fn bytes_may_arrive_in_any_split() {
        let s = bytes(&[
            ev(10, EV_REL, REL_X, 1),
            ev(10, EV_SYN, SYN_REPORT, 0),
            ev(20, EV_REL, REL_Y, 2),
            ev(20, EV_SYN, SYN_REPORT, 0),
        ]);
        for split in 1..s.len() {
            let mut p = FrameParser::new();
            let mut out = Vec::new();
            p.push_bytes(&s[..split], &mut out);
            p.push_bytes(&s[split..], &mut out);
            assert_eq!(out.len(), 2, "split {split}");
            assert_eq!(out[1].dy, 2);
        }
    }

    #[test]
    fn ioctl_numbers_match_the_kernel_headers() {
        // EVIOCGBIT(EV_REL, 4) = 0x80044522, EVIOCSCLOCKID = 0x400445a0.
        assert_eq!(eviocgbit(EV_REL as u8, 4), 0x8004_4522);
        assert_eq!(EVIOCSCLOCKID, 0x4004_45a0);
    }

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    #[test]
    fn pointers_and_their_usb_rate_come_from_sysfs() {
        let root = std::env::temp_dir().join(format!("nfua-probe-evdev-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // USB device 3-1 at 480 Mbps, HID interface 3-1:1.0 with ep_81 bInterval 01 (8 kHz).
        let usb = root.join("sys/devices/pci0000:00/usb3/3-1");
        write(&usb.join("speed"), "480\n");
        let intf = usb.join("3-1:1.0");
        write(&intf.join("bInterfaceClass"), "03\n");
        write(&intf.join("ep_81/direction"), "in\n");
        write(&intf.join("ep_81/type"), "Interrupt\n");
        write(&intf.join("ep_81/bInterval"), "01\n");
        let input = intf.join("0003:1234:5678.0001/input/input9");
        write(&input.join("name"), "Test Mouse\n");
        write(&input.join("capabilities/rel"), "1943\n");
        let ev_dir = input.join("event7");
        fs::create_dir_all(&ev_dir).unwrap();
        std::os::unix::fs::symlink(&input, ev_dir.join("device")).unwrap();
        // A keyboard node without REL_X/Y.
        let kbd = root.join("sys/devices/platform/i8042/input/input2");
        write(&kbd.join("name"), "Keyboard\n");
        write(&kbd.join("capabilities/rel"), "0\n");
        fs::create_dir_all(kbd.join("event2")).unwrap();
        std::os::unix::fs::symlink(&kbd, kbd.join("event2/device")).unwrap();
        let class = root.join("sys/class/input");
        fs::create_dir_all(&class).unwrap();
        std::os::unix::fs::symlink(&ev_dir, class.join("event7")).unwrap();
        std::os::unix::fs::symlink(kbd.join("event2"), class.join("event2")).unwrap();

        let list = list_pointers(&root);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "event7");
        assert_eq!(list[0].label, "Test Mouse");
        assert_eq!(list[0].dev, root.join("dev/input/event7"));
        assert_eq!(list[0].usb, Some(UsbRate { speed_mbps: 480.0, b_interval: 1, hz: 8000 }));
        assert!(rel_has_xy("1943"));
        assert!(rel_has_xy("1 3"));
        assert!(!rel_has_xy("0"));
        assert!(!rel_has_xy(""));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn opening_a_missing_or_non_event_node_never_panics() {
        assert!(matches!(EvdevNode::open(Path::new("/nonexistent/event99")), Err(OpenError::Other(_))));
        assert_eq!(EvdevNode::open(Path::new("/dev/null")).err(), Some(OpenError::NotPointer));
    }

    #[test]
    fn keyboard_streams_become_transitions_without_repeat_or_buttons() {
        let s = bytes(&[
            ev(1000, 4, 4, 0x70004),
            ev(1000, EV_KEY, 30, 1),
            ev(1000, EV_KEY, 31, 1),
            ev(1000, EV_SYN, SYN_REPORT, 0),
            ev(2000, EV_KEY, 30, 2),
            ev(2000, EV_SYN, SYN_REPORT, 0),
            ev(3000, EV_KEY, 0x110, 1),
            ev(3000, EV_KEY, 30, 0),
            ev(3000, EV_SYN, SYN_REPORT, 0),
            ev(4000, EV_SYN, SYN_DROPPED, 0),
            ev(4000, EV_KEY, 31, 0),
            ev(4000, EV_SYN, SYN_REPORT, 0),
            ev(5000, EV_KEY, 57, 1),
            ev(5000, EV_SYN, SYN_REPORT, 0),
        ]);
        let mut p = KeyParser::default();
        let mut out = Vec::new();
        // Split mid-event: the parser carries the partial bytes.
        p.push_bytes(&s[..37], &mut out);
        p.push_bytes(&s[37..], &mut out);
        assert_eq!(
            out,
            vec![
                KeyItem::Key { t_ns: 1000, code: 30, down: true },
                KeyItem::Key { t_ns: 1000, code: 31, down: true },
                KeyItem::Key { t_ns: 3000, code: 30, down: false },
                KeyItem::Dropped,
                KeyItem::Key { t_ns: 5000, code: 57, down: true },
            ]
        );
        assert_eq!(p.overflow, 1);
        assert!(is_key_code(30) && is_key_code(0x160) && !is_key_code(0x110) && !is_key_code(0));
    }

    #[test]
    fn keyboards_are_found_by_their_typing_keys() {
        // A full keyboard's lowest word, a power button (KEY_POWER only) and a mouse.
        assert!(key_caps_type("120013 1000000000007 ff9f207ac14057ff febeffdfffefffff fffffffffffffffe"));
        assert!(!key_caps_type("10000000000000 0"));
        assert!(!key_caps_type("1f0000 0 0 0 0"));
        assert!(!key_caps_type(""));
    }

    #[test]
    fn malformed_usec_saturates_without_overflow_panic() {
        // B17: corrupt .evbin with usec = i64::MAX must saturate cleanly instead of panicking.
        let mut raw = [0u8; EVENT_SIZE];
        raw[0..8].copy_from_slice(&0i64.to_ne_bytes());
        raw[8..16].copy_from_slice(&i64::MAX.to_ne_bytes());
        raw[16..18].copy_from_slice(&EV_REL.to_ne_bytes());
        raw[18..20].copy_from_slice(&REL_X.to_ne_bytes());
        raw[20..24].copy_from_slice(&1i32.to_ne_bytes());
        let ev = InputEvent::parse(&raw).expect("parses malformed usec");
        assert_eq!(ev.t_ns, u64::MAX);
    }
}

#[cfg(test)]
mod udev_rule_tests {
    /// The opt-in rule shipped with the probe.
    const RULE: &str = include_str!("../../../data/udev/71-nfua-pointer-uaccess.rules");

    #[test]
    fn the_uaccess_rule_matches_mice_and_never_keyboards() {
        let rules: Vec<&str> = RULE.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
        assert_eq!(rules.len(), 1, "exactly one rule");
        let r = rules[0];
        for must in [
            "SUBSYSTEM==\"input\"",
            "KERNEL==\"event*\"",
            "ENV{ID_INPUT_MOUSE}==\"1\"",
            "ENV{ID_INPUT_KEY}!=\"1\"",
            "ENV{ID_INPUT_KEYBOARD}!=\"1\"",
            "ATTRS{capabilities/rel}==\"*[37bf]\"",
            "TAG+=\"uaccess\"",
        ] {
            assert!(r.contains(must), "missing {must}");
        }
        // The glob mirrors `rel_has_xy`: the last hex digit needs REL_X and REL_Y.
        for nibble in "0123456789abcdef".chars() {
            let caps = format!("1 10{nibble}");
            assert_eq!("37bf".contains(nibble), super::rel_has_xy(&caps), "{caps}");
        }
        // The comment says what uaccess really grants.
        assert!(RULE.contains("read AND write"));
        assert!(!RULE.contains("read access to mouse"));
        for never in ["MODE=", "GROUP=", "OWNER=", "ID_INPUT_KEYBOARD}==\"1\"", "ID_INPUT_KEY}==\"1\"", "hidraw", "RUN"] {
            assert!(!r.contains(never), "must not contain {never}");
        }
    }
}
