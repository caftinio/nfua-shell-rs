//! The bytes of `RAWINPUT` records, read without any typed reference into the buffer: every
//! header and payload length is checked before a field is decoded.
//!
//! Layout of the 64-bit SDK (`x86_64-pc-windows-*`, the only target this probe ships):
//!
//! ```text
//! RAWINPUTHEADER  dwType u32 @0 · dwSize u32 @4 · hDevice HANDLE @8 · wParam WPARAM @16   = 24
//! RAWMOUSE        usFlags u16 @0 · (pad) @2 · usButtonFlags @4 · usButtonData @6 ·
//!                 ulRawButtons u32 @8 · lLastX i32 @12 · lLastY i32 @16 · ulExtra u32 @20 = 24
//! ```
//!
//! `GetRawInputBuffer` packs records on 8-byte boundaries (`NEXTRAWINPUTBLOCK`), each walked by
//! its own `dwSize`. A 32-bit build would read the WOW64 layout differently, so it does not build.

#[cfg(not(target_pointer_width = "64"))]
compile_error!("nfua-latency-probe-win decodes the 64-bit RAWINPUT layout: build it for x86_64 only");

/// `sizeof(RAWINPUTHEADER)` on 64-bit Windows.
pub const HEADER: usize = 24;
/// `sizeof(RAWMOUSE)`.
pub const MOUSE: usize = 24;
/// `NEXTRAWINPUTBLOCK` alignment of buffered records.
pub const ALIGN: usize = 8;
/// `RIM_TYPEMOUSE`.
pub const TYPE_MOUSE: u32 = 0;
/// `RIM_TYPEKEYBOARD`.
pub const TYPE_KEYBOARD: u32 = 1;
/// `sizeof(RAWKEYBOARD)`: `MakeCode u16 @0 · Flags u16 @2 · Reserved u16 @4 · VKey u16 @6 ·
/// Message u32 @8 · ExtraInformation u32 @12`.
pub const KEYBOARD: usize = 16;
/// `RI_KEY_BREAK`, `RI_KEY_E0`, `RI_KEY_E1`.
pub const KEY_BREAK: u16 = 1;
pub const KEY_E0: u16 = 2;
pub const KEY_E1: u16 = 4;

/// One key transition of a `RAWKEYBOARD` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    /// `hDevice` of the keyboard that sent it: keys of two keyboards never pair.
    pub device: usize,
    /// Scan code with the E0 / E1 prefix in bits 8 / 9: the key's identity (never shown).
    pub code: u16,
    pub vkey: u16,
    pub down: bool,
}

/// The key of one keyboard record; `None` for other records, fake keys (`VKey 0xFF`) and records
/// that do not fit.
pub fn keyboard_record(rec: &[u8]) -> Option<Key> {
    if rec.len() < HEADER + KEYBOARD || u32_at(rec, 0) != TYPE_KEYBOARD {
        return None;
    }
    let size = u32_at(rec, 4) as usize;
    if size < HEADER + KEYBOARD || size > rec.len() {
        return None;
    }
    let k = &rec[HEADER..HEADER + KEYBOARD];
    let (make, flags, vkey) = (u16_at(k, 0), u16_at(k, 2), u16_at(k, 6));
    if vkey == 0xff || vkey == 0 {
        return None;
    }
    let prefix = if flags & KEY_E0 != 0 { 0x100 } else if flags & KEY_E1 != 0 { 0x200 } else { 0 };
    Some(Key { device: u64_at(rec, 8) as usize, code: (make & 0xff) | prefix, vkey, down: flags & KEY_BREAK == 0 })
}
/// `MOUSE_MOVE_ABSOLUTE`.
pub const MOVE_ABSOLUTE: u16 = 1;

/// One mouse packet: device, relative motion (0 for absolute devices).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    pub device: usize,
    pub dx: i32,
    pub dy: i32,
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(v)
}

/// The mouse packet of one record that starts at `rec[0]`, `rec` ending where the buffer ends.
/// `Err` when the record does not fit or names a size smaller than its header.
pub fn record(rec: &[u8]) -> Result<(Option<Packet>, usize), ()> {
    if rec.len() < HEADER {
        return Err(());
    }
    let kind = u32_at(rec, 0);
    let size = u32_at(rec, 4) as usize;
    if size < HEADER || size > rec.len() {
        return Err(());
    }
    if kind != TYPE_MOUSE {
        return Ok((None, size));
    }
    if size < HEADER + MOUSE {
        return Err(());
    }
    let m = &rec[HEADER..HEADER + MOUSE];
    let abs = u16_at(m, 0) & MOVE_ABSOLUTE != 0;
    let raw_dx = u32_at(m, 12) as i32;
    let raw_dy = u32_at(m, 16) as i32;
    // Drop button-only, scroll-wheel-only, and zero-motion reports so clicks and wheel ticks
    // never inject human intervals into polling Stability / Jitter.
    if raw_dx == 0 && raw_dy == 0 {
        return Ok((None, size));
    }
    let (dx, dy) = if abs { (0, 0) } else { (raw_dx, raw_dy) };
    Ok((Some(Packet { device: u64_at(rec, 8) as usize, dx, dy }), size))
}

/// The packets of `count` records packed by `GetRawInputBuffer` into `buf[..len]`. `Err` (with
/// what was read in front of it) when a record runs past the data: the rest is unreadable.
pub fn buffered(buf: &[u8], count: u32) -> Result<Vec<Packet>, Vec<Packet>> {
    let mut out = Vec::with_capacity(count as usize);
    let mut off = 0usize;
    for _ in 0..count {
        let Some(rec) = buf.get(off..) else { return Err(out) };
        match record(rec) {
            Ok((p, size)) => {
                out.extend(p);
                off = (off + size).div_ceil(ALIGN) * ALIGN;
            }
            Err(()) => return Err(out),
        }
    }
    Ok(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A mouse record as `GetRawInputData` writes it, with `button_flags` (`usButtonFlags`).
    pub fn mouse_with_buttons(device: u64, dx: i32, dy: i32, flags: u16, button_flags: u16) -> Vec<u8> {
        let mut r = Vec::with_capacity(HEADER + MOUSE);
        r.extend_from_slice(&TYPE_MOUSE.to_le_bytes());
        r.extend_from_slice(&((HEADER + MOUSE) as u32).to_le_bytes());
        r.extend_from_slice(&device.to_le_bytes());
        r.extend_from_slice(&0u64.to_le_bytes());
        r.extend_from_slice(&flags.to_le_bytes());
        r.extend_from_slice(&[0u8; 2]);
        r.extend_from_slice(&button_flags.to_le_bytes());
        r.extend_from_slice(&[0u8; 2]);
        r.extend_from_slice(&0u32.to_le_bytes());
        r.extend_from_slice(&dx.to_le_bytes());
        r.extend_from_slice(&dy.to_le_bytes());
        r.extend_from_slice(&0u32.to_le_bytes());
        r
    }

    /// A mouse record as `GetRawInputData` writes it.
    pub fn mouse(device: u64, dx: i32, dy: i32, flags: u16) -> Vec<u8> {
        mouse_with_buttons(device, dx, dy, flags, 0)
    }

    fn pack(records: &[Vec<u8>]) -> Vec<u8> {
        let mut b = Vec::new();
        for r in records {
            b.extend_from_slice(r);
            while b.len() % ALIGN != 0 {
                b.push(0);
            }
        }
        b
    }

    /// A keyboard record as `GetRawInputData` writes it.
    fn keyboard(make: u16, flags: u16, vkey: u16) -> Vec<u8> {
        let mut r = Vec::with_capacity(HEADER + KEYBOARD);
        r.extend_from_slice(&TYPE_KEYBOARD.to_le_bytes());
        r.extend_from_slice(&((HEADER + KEYBOARD) as u32).to_le_bytes());
        r.extend_from_slice(&7u64.to_le_bytes());
        r.extend_from_slice(&0u64.to_le_bytes());
        for v in [make, flags, 0, vkey] {
            r.extend_from_slice(&v.to_le_bytes());
        }
        r.extend_from_slice(&0x100u32.to_le_bytes());
        r.extend_from_slice(&0u32.to_le_bytes());
        r
    }

    #[test]
    fn keyboard_records_decode_press_release_and_extended_keys() {
        assert_eq!(keyboard_record(&keyboard(0x1e, 0, 0x41)), Some(Key { device: 7, code: 0x1e, vkey: 0x41, down: true }));
        assert_eq!(keyboard_record(&keyboard(0x1e, KEY_BREAK, 0x41)), Some(Key { device: 7, code: 0x1e, vkey: 0x41, down: false }));
        // Right Ctrl is E0 1D: another key than left Ctrl.
        assert_eq!(keyboard_record(&keyboard(0x1d, KEY_E0, 0x11)).map(|k| k.code), Some(0x11d));
        // Fake keys and mouse records are no keys; a short record is refused.
        assert_eq!(keyboard_record(&keyboard(0x2a, KEY_E0, 0xff)), None);
        assert_eq!(keyboard_record(&mouse(1, 1, 1, 0)), None);
        assert_eq!(keyboard_record(&keyboard(0x1e, 0, 0x41)[..30]), None);
    }

    #[test]
    fn mouse_records_decode_and_absolute_devices_move_nothing() {
        let (p, size) = record(&mouse(0xabc, 7, -3, 0)).unwrap();
        assert_eq!(p, Some(Packet { device: 0xabc, dx: 7, dy: -3 }));
        assert_eq!(size, 48);
        let (p, _) = record(&mouse(1, 500, 500, MOVE_ABSOLUTE)).unwrap();
        assert_eq!(p, Some(Packet { device: 1, dx: 0, dy: 0 }));
    }

    #[test]
    fn button_and_wheel_only_mouse_reports_are_dropped() {
        // Left click without movement, scroll wheel without movement, and bare (0, 0).
        assert_eq!(record(&mouse_with_buttons(1, 0, 0, 0, 0x0001)).unwrap(), (None, 48));
        assert_eq!(record(&mouse_with_buttons(1, 0, 0, 0, 0x0400)).unwrap(), (None, 48));
        assert_eq!(record(&mouse(1, 0, 0, 0)).unwrap(), (None, 48));
        assert_eq!(record(&mouse_with_buttons(1, 0, 0, MOVE_ABSOLUTE, 0x0001)).unwrap(), (None, 48));
        // Real movement accompanied by a button press is kept.
        assert_eq!(
            record(&mouse_with_buttons(1, 5, -2, 0, 0x0001)).unwrap(),
            (Some(Packet { device: 1, dx: 5, dy: -2 }), 48)
        );
    }

    #[test]
    fn a_buffer_of_records_is_walked_by_size_and_alignment() {
        // A keyboard record of an odd size between two mice.
        let mut kb = mouse(9, 0, 0, 0);
        kb[0..4].copy_from_slice(&1u32.to_le_bytes());
        kb.truncate(HEADER + 16 + 3);
        kb[4..8].copy_from_slice(&((HEADER + 19) as u32).to_le_bytes());
        let buf = pack(&[mouse(1, 1, 2, 0), kb, mouse(2, 3, 4, 0)]);
        assert_eq!(buffered(&buf, 3).unwrap(), vec![Packet { device: 1, dx: 1, dy: 2 }, Packet { device: 2, dx: 3, dy: 4 }]);
    }

    #[test]
    fn short_or_lying_records_are_refused_before_any_field_is_read() {
        let m = mouse(1, 1, 1, 0);
        // Shorter than a header, or than header + RAWMOUSE.
        assert_eq!(record(&m[..10]), Err(()));
        assert_eq!(record(&m[..30]), Err(()));
        // dwSize below the header, or beyond the buffer.
        let mut small = m.clone();
        small[4..8].copy_from_slice(&8u32.to_le_bytes());
        assert_eq!(record(&small), Err(()));
        let mut big = m.clone();
        big[4..8].copy_from_slice(&4096u32.to_le_bytes());
        assert_eq!(record(&big), Err(()));
        // A mouse record that claims only a header.
        let mut hdr_only = m.clone();
        hdr_only[4..8].copy_from_slice(&(HEADER as u32).to_le_bytes());
        assert_eq!(record(&hdr_only), Err(()));
        // A count larger than the data: what came first is kept, the rest is an error.
        let buf = pack(&[m.clone(), m.clone()]);
        assert_eq!(buffered(&buf, 3), Err(vec![Packet { device: 1, dx: 1, dy: 1 }; 2]));
        assert_eq!(buffered(&buf[..60], 2), Err(vec![Packet { device: 1, dx: 1, dy: 1 }]));
        assert_eq!(buffered(&[], 0), Ok(vec![]));
    }
}
