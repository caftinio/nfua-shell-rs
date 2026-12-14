//! Native X11 utilities for `nfua-photoviewer-rs`:
//! - ICCCM `WM_NORMAL_HINTS` (`USPosition | PPosition | PMinSize | PWinGravity`, `NorthWestGravity`)
//! - Exact outer window geometry (`translate_coordinates` minus `_NET_FRAME_EXTENTS`)
//! - HiDPI themed Xcursor loader (`48px` @ 200%, ZERO legacy 16×16 `create_glyph_cursor`!)
//! - Fullscreen / Maximized `_NET_WM_STATE` helpers & `_NET_WM_ICON`
//! - Native X11 `CLIPBOARD` selection owner (`image/png`, `text/uri-list`, `UTF8_STRING`, etc.)

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use x11rb::connection::Connection;
use x11rb::protocol::render::{self, ConnectionExt as RenderExt, PictType, Picture};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent,
    ConnectionExt, CreateGCAux, EventMask, PropMode, SelectionNotifyEvent, SelectionRequestEvent,
    Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub struct X11Atoms {
    pub wm_protocols: Atom,
    pub wm_delete_window: Atom,
    pub net_wm_name: Atom,
    pub net_wm_icon: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_fullscreen: Atom,
    pub net_wm_state_max_h: Atom,
    pub net_wm_state_max_v: Atom,
    pub net_frame_extents: Atom,
    pub clipboard: Atom,
    pub targets: Atom,
    pub utf8_string: Atom,
    pub image_png: Atom,
    pub text_uri_list: Atom,
    pub text_plain: Atom,
    pub text_plain_utf8: Atom,
    pub gnome_copied_files: Atom,
    // XDND v5 drop-target protocol atoms
    pub xdnd_aware: Atom,
    pub xdnd_enter: Atom,
    pub xdnd_position: Atom,
    pub xdnd_status: Atom,
    pub xdnd_leave: Atom,
    pub xdnd_drop: Atom,
    pub xdnd_finished: Atom,
    pub xdnd_selection: Atom,
    pub xdnd_type_list: Atom,
    pub xdnd_action_copy: Atom,
    pub xdnd_drop_prop: Atom,
}

impl X11Atoms {
    pub fn intern(conn: &RustConnection) -> Result<Self, String> {
        let get = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("{e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("{e}"))
        };
        Ok(Self {
            wm_protocols: get(b"WM_PROTOCOLS")?,
            wm_delete_window: get(b"WM_DELETE_WINDOW")?,
            net_wm_name: get(b"_NET_WM_NAME")?,
            net_wm_icon: get(b"_NET_WM_ICON")?,
            net_wm_state: get(b"_NET_WM_STATE")?,
            net_wm_state_fullscreen: get(b"_NET_WM_STATE_FULLSCREEN")?,
            net_wm_state_max_h: get(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            net_wm_state_max_v: get(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            net_frame_extents: get(b"_NET_FRAME_EXTENTS")?,
            clipboard: get(b"CLIPBOARD")?,
            targets: get(b"TARGETS")?,
            utf8_string: get(b"UTF8_STRING")?,
            image_png: get(b"image/png")?,
            text_uri_list: get(b"text/uri-list")?,
            text_plain: get(b"text/plain")?,
            text_plain_utf8: get(b"text/plain;charset=utf-8")?,
            gnome_copied_files: get(b"x-special/gnome-copied-files")?,
            xdnd_aware: get(b"XdndAware")?,
            xdnd_enter: get(b"XdndEnter")?,
            xdnd_position: get(b"XdndPosition")?,
            xdnd_status: get(b"XdndStatus")?,
            xdnd_leave: get(b"XdndLeave")?,
            xdnd_drop: get(b"XdndDrop")?,
            xdnd_finished: get(b"XdndFinished")?,
            xdnd_selection: get(b"XdndSelection")?,
            xdnd_type_list: get(b"XdndTypeList")?,
            xdnd_action_copy: get(b"XdndActionCopy")?,
            xdnd_drop_prop: get(b"NFUA_XDND_DROP_DATA")?,
        })
    }
}

/// Advertise XDND v5 support (`XdndAware = [5]`, type `XA_ATOM`) BEFORE mapping the window!
pub fn advertise_xdnd_aware(conn: &RustConnection, win: Window, atoms: &X11Atoms) {
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.xdnd_aware,
        AtomEnum::ATOM,
        &[5u32],
    );
}

pub fn set_window_title(conn: &RustConnection, win: Window, atoms: &X11Atoms, title: &str) {
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    );
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        atoms.net_wm_name,
        atoms.utf8_string,
        title.as_bytes(),
    );
}

pub fn set_wm_class(conn: &RustConnection, win: Window, instance: &str, class_name: &str) {
    nfua_common_rs::window_geom::set_wm_class(conn, win, instance, class_name);
}

/// Set ICCCM `WM_NORMAL_HINTS` with `USPosition | PPosition | PMinSize | PWinGravity`
/// (`NorthWestGravity = 1`) BEFORE `map_window` so the WM places the window at exact `(x, y)`
/// with zero ghost flash or drift.
pub fn set_wm_normal_hints(
    conn: &RustConnection,
    win: Window,
    geom: (i32, i32, u32, u32),
    min_size: (u32, u32),
    explicit_pos: bool,
) {
    let (x, y, w, h) = geom;
    let (min_w, min_h) = min_size;
    const US_POSITION: u32 = 1 << 0;
    const P_POSITION: u32 = 1 << 2;
    const P_MIN_SIZE: u32 = 1 << 4;
    const P_WIN_GRAVITY: u32 = 1 << 9;
    const NORTH_WEST_GRAVITY: u32 = 1;

    let mut flags = P_MIN_SIZE | P_WIN_GRAVITY;
    if explicit_pos {
        flags |= US_POSITION | P_POSITION;
    }
    let hints: [u32; 18] = [
        flags,
        x as u32,
        y as u32,
        w,
        h,
        min_w,
        min_h,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        NORTH_WEST_GRAVITY,
    ];
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    );
}

/// Read `_NET_FRAME_EXTENTS` `(left, right, top, bottom)` in physical pixels.
pub fn read_frame_extents(conn: &RustConnection, win: Window, atoms: &X11Atoms) -> (i32, i32, i32, i32) {
    if let Ok(cookie) = conn.get_property(false, win, atoms.net_frame_extents, AtomEnum::CARDINAL, 0, 4) {
        if let Ok(rep) = cookie.reply() {
            if let Some(mut it) = rep.value32() {
                let l = it.next().unwrap_or(0) as i32;
                let r = it.next().unwrap_or(0) as i32;
                let t = it.next().unwrap_or(0) as i32;
                let b = it.next().unwrap_or(0) as i32;
                return (l, r, t, b);
            }
        }
    }
    (0, 0, 0, 0)
}

/// Exact outer window origin `(x, y)` in physical pixels (`translate_coordinates` minus `_NET_FRAME_EXTENTS`).
pub fn window_outer_origin(
    conn: &RustConnection,
    win: Window,
    root: Window,
    atoms: &X11Atoms,
) -> (i32, i32) {
    let (cx, cy) = conn
        .translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0));
    let (fl, _, ft, _) = read_frame_extents(conn, win, atoms);
    (cx - fl, cy - ft)
}

/// Client root origin `(x, y)` in physical pixels (for placing dropdown menus directly under buttons).
pub fn window_client_origin(conn: &RustConnection, win: Window, root: Window) -> (i32, i32) {
    conn.translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0))
}

pub fn query_wm_state(conn: &RustConnection, win: Window, atoms: &X11Atoms) -> (bool, bool) {
    let mut full = false;
    let mut max_h = false;
    let mut max_v = false;
    if let Ok(cookie) = conn.get_property(false, win, atoms.net_wm_state, AtomEnum::ATOM, 0, 32) {
        if let Ok(rep) = cookie.reply() {
            if let Some(it) = rep.value32() {
                for a in it {
                    if a == atoms.net_wm_state_fullscreen {
                        full = true;
                    } else if a == atoms.net_wm_state_max_h {
                        max_h = true;
                    } else if a == atoms.net_wm_state_max_v {
                        max_v = true;
                    }
                }
            }
        }
    }
    (full, max_h && max_v)
}

pub fn send_net_wm_state(
    conn: &RustConnection,
    root: Window,
    win: Window,
    atoms: &X11Atoms,
    add: bool,
    prop1: Atom,
    prop2: Atom,
) {
    let ev = ClientMessageEvent {
        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: win,
        type_: atoms.net_wm_state,
        data: ClientMessageData::from([if add { 1u32 } else { 0u32 }, prop1, prop2, 1, 0]),
    };
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ev,
    );
    let _ = conn.flush();
}

/// Set `_NET_WM_ICON` from the installed Photo Viewer icon PNG (or clean fallback).
pub fn set_net_wm_icon(conn: &RustConnection, win: Window, atoms: &X11Atoms) {
    if nfua_common_rs::window_icon::set_window_icon(conn, win, "nfua-photoviewer") {
        return;
    }
    let candidates = [
        PathBuf::from("/usr/share/icons/hicolor/48x48/apps/nfua-photoviewer.png"),
        nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Data)
            .join("icons/hicolor/48x48/apps/nfua-photoviewer.png"),
    ];
    for p in &candidates {
        if let Ok(bytes) = fs::read(p) {
            if let Ok(img) = image::load_from_memory(&bytes) {
                let rgba = img.to_rgba8();
                let (w, h) = rgba.dimensions();
                let mut data = Vec::with_capacity(2 + (w * h) as usize);
                data.push(w);
                data.push(h);
                for px in rgba.as_raw().as_chunks::<4>().0 {
                    let argb = ((px[3] as u32) << 24)
                        | ((px[0] as u32) << 16)
                        | ((px[1] as u32) << 8)
                        | (px[2] as u32);
                    data.push(argb);
                }
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    win,
                    atoms.net_wm_icon,
                    AtomEnum::CARDINAL,
                    &data,
                );
                return;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// HiDPI Themed Xcursors (ZERO legacy `create_glyph_cursor`!)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorKind {
    Default,
    OpenHand,
    ClosedHand,
    Pointer,
    Crosshair,
    Blank,
}

pub struct ThemedCursors {
    open_hand: u32,
    closed_hand: u32,
    pointer: u32,
    crosshair: u32,
    blank: u32,
    current: CursorKind,
}

impl ThemedCursors {
    pub fn new(conn: &RustConnection, root: Window, scale: f32) -> Self {
        let target_px = (24.0 * scale).round().clamp(24.0, 96.0) as u32;
        let argb_fmt = find_argb32_pictformat(conn);
        let blank = argb_fmt
            .and_then(|fmt| create_rgba_cursor(conn, root, fmt, (1, 1), (0, 0), &[0, 0, 0, 0]))
            .unwrap_or(x11rb::NONE);
        let open_hand = argb_fmt
            .and_then(|fmt| load_themed_cursor(conn, root, fmt, &["grab", "openhand", "hand1"], target_px))
            .unwrap_or(x11rb::NONE);
        let closed_hand = argb_fmt
            .and_then(|fmt| load_themed_cursor(conn, root, fmt, &["grabbing", "closedhand", "fleur"], target_px))
            .unwrap_or(x11rb::NONE);
        let pointer = argb_fmt
            .and_then(|fmt| load_themed_cursor(conn, root, fmt, &["pointer", "hand2"], target_px))
            .unwrap_or(x11rb::NONE);
        let crosshair = argb_fmt
            .and_then(|fmt| {
                load_themed_cursor(conn, root, fmt, &["crosshair", "tcross", "cross"], target_px)
            })
            .unwrap_or(x11rb::NONE);
        Self {
            open_hand,
            closed_hand,
            pointer,
            crosshair,
            blank,
            current: CursorKind::Default,
        }
    }

    pub fn set(&mut self, conn: &RustConnection, win: Window, kind: CursorKind) {
        if self.current == kind {
            return;
        }
        self.current = kind;
        let cid = match kind {
            CursorKind::Default => x11rb::NONE,
            CursorKind::OpenHand => self.open_hand,
            CursorKind::ClosedHand => self.closed_hand,
            CursorKind::Pointer => self.pointer,
            CursorKind::Crosshair => self.crosshair,
            CursorKind::Blank => self.blank,
        };
        let _ = conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().cursor(cid));
    }

    pub fn release(&self, conn: &RustConnection) {
        for cid in [
            self.open_hand,
            self.closed_hand,
            self.pointer,
            self.crosshair,
            self.blank,
        ] {
            if cid != x11rb::NONE {
                let _ = conn.free_cursor(cid);
            }
        }
    }
}

fn find_argb32_pictformat(conn: &RustConnection) -> Option<u32> {
    let rep = conn.render_query_pict_formats().ok()?.reply().ok()?;
    for pf in &rep.formats {
        if pf.type_ == PictType::DIRECT
            && pf.depth == 32
            && pf.direct.alpha_mask == 0xff
            && pf.direct.red_mask == 0xff
            && pf.direct.green_mask == 0xff
            && pf.direct.blue_mask == 0xff
            && pf.direct.alpha_shift == 24
            && pf.direct.red_shift == 16
            && pf.direct.green_shift == 8
            && pf.direct.blue_shift == 0
        {
            return Some(pf.id);
        }
    }
    None
}

fn create_rgba_cursor(
    conn: &RustConnection,
    root: Window,
    pict_fmt: u32,
    size: (u16, u16),
    hotspot: (u16, u16),
    bgra_premul: &[u8],
) -> Option<u32> {
    let (w, h) = size;
    let (hx, hy) = hotspot;
    let pixmap = conn.generate_id().ok()?;
    let gc = conn.generate_id().ok()?;
    let pic: Picture = conn.generate_id().ok()?;
    let cid = conn.generate_id().ok()?;
    conn.create_pixmap(32, pixmap, root, w, h).ok()?;
    conn.create_gc(gc, pixmap, &CreateGCAux::new()).ok()?;
    conn.put_image(
        x11rb::protocol::xproto::ImageFormat::Z_PIXMAP,
        pixmap,
        gc,
        w,
        h,
        0,
        0,
        0,
        32,
        bgra_premul,
    )
    .ok()?;
    conn.render_create_picture(pic, pixmap, pict_fmt, &render::CreatePictureAux::new())
        .ok()?;
    conn.render_create_cursor(cid, pic, hx, hy).ok()?;
    let _ = conn.render_free_picture(pic);
    let _ = conn.free_gc(gc);
    let _ = conn.free_pixmap(pixmap);
    Some(cid)
}

fn load_themed_cursor(
    conn: &RustConnection,
    root: Window,
    pict_fmt: u32,
    names: &[&str],
    target_px: u32,
) -> Option<u32> {
    let mut dirs = Vec::new();
    if let Ok(theme) = env::var("XCURSOR_THEME") {
        if !theme.is_empty() {
            dirs.push(PathBuf::from("/usr/share/icons").join(&theme).join("cursors"));
        }
    }
    for theme in ["breeze_cursors", "DMZ-White", "Adwaita", "default"] {
        dirs.push(PathBuf::from("/usr/share/icons").join(theme).join("cursors"));
    }
    for dir in &dirs {
        for &name in names {
            let p = dir.join(name);
            if let Some((w, h, hx, hy, data)) = parse_xcursor_file(&p, target_px) {
                if let Some(cid) = create_rgba_cursor(conn, root, pict_fmt, (w, h), (hx, hy), &data) {
                    return Some(cid);
                }
            }
        }
    }
    None
}

/// Minimal Xcursor binary format parser selecting the image closest to `target_px` (e.g. 48px @ 200%).
fn parse_xcursor_file(path: &Path, target_px: u32) -> Option<(u16, u16, u16, u16, Vec<u8>)> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() < 16 || &bytes[0..4] != b"Xcur" {
        return None;
    }
    let header_len = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    let ntoc = u32::from_le_bytes(bytes[12..16].try_into().ok()?) as usize;
    if header_len + ntoc * 12 > bytes.len() {
        return None;
    }
    const TYPE_IMAGE: u32 = 0xfffd_0002;
    let mut best: Option<(u32, usize)> = None;
    for i in 0..ntoc {
        let off = header_len + i * 12;
        let kind = u32::from_le_bytes(bytes[off..off + 4].try_into().ok()?);
        let subtype = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().ok()?);
        let pos = u32::from_le_bytes(bytes[off + 8..off + 12].try_into().ok()?) as usize;
        if kind != TYPE_IMAGE || pos + 36 > bytes.len() {
            continue;
        }
        let diff = subtype.abs_diff(target_px);
        if best.is_none_or(|(bd, _)| diff < bd) {
            best = Some((diff, pos));
        }
    }
    let (_, pos) = best?;
    let w = u32::from_le_bytes(bytes[pos + 16..pos + 20].try_into().ok()?);
    let h = u32::from_le_bytes(bytes[pos + 20..pos + 24].try_into().ok()?);
    let hx = u32::from_le_bytes(bytes[pos + 24..pos + 28].try_into().ok()?);
    let hy = u32::from_le_bytes(bytes[pos + 28..pos + 32].try_into().ok()?);
    let px_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    let start = pos + 36;
    if w == 0 || h == 0 || w > 256 || h > 256 || start + px_len > bytes.len() {
        return None;
    }
    // Xcursor stores little-endian ARGB32 premultiplied = BGRA byte order, exact match for XRender ARGB32!
    Some((
        w as u16,
        h as u16,
        hx.min(w - 1) as u16,
        hy.min(h - 1) as u16,
        bytes[start..start + px_len].to_vec(),
    ))
}

// ---------------------------------------------------------------------------
// Native X11 CLIPBOARD Selection Owner (`image/png`, URI, UTF-8 text)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct ClipboardPayload {
    pub text: Option<String>,
    pub file_uri: Option<String>,
    pub png_bytes: Option<Vec<u8>>,
}

impl ClipboardPayload {
    pub fn set_image(&mut self, conn: &RustConnection, win: Window, atoms: &X11Atoms, path: &Path, png: Vec<u8>) {
        let pstr = path.to_string_lossy().to_string();
        let uri = format!("file://{}", encode_uri_path(&pstr));
        self.text = Some(pstr);
        self.file_uri = Some(uri);
        self.png_bytes = Some(png);
        let _ = conn.set_selection_owner(win, atoms.clipboard, x11rb::CURRENT_TIME);
        let _ = conn.flush();
    }

    pub fn set_text(&mut self, conn: &RustConnection, win: Window, atoms: &X11Atoms, text: String) {
        self.text = Some(text);
        self.file_uri = None;
        self.png_bytes = None;
        let _ = conn.set_selection_owner(win, atoms.clipboard, x11rb::CURRENT_TIME);
        let _ = conn.flush();
    }

    pub fn handle_request(&self, conn: &RustConnection, atoms: &X11Atoms, req: &SelectionRequestEvent) {
        let prop = if req.property == x11rb::NONE {
            req.target
        } else {
            req.property
        };
        let mut accepted = false;
        if req.selection == atoms.clipboard {
            if req.target == atoms.targets {
                let mut tlist = vec![atoms.targets, atoms.utf8_string, AtomEnum::STRING.into()];
                if self.png_bytes.is_some() {
                    tlist.push(atoms.image_png);
                }
                if self.file_uri.is_some() {
                    tlist.push(atoms.text_uri_list);
                    tlist.push(atoms.gnome_copied_files);
                }
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    req.requestor,
                    prop,
                    AtomEnum::ATOM,
                    &tlist,
                );
                accepted = true;
            } else if req.target == atoms.image_png {
                if let Some(ref png) = self.png_bytes {
                    let _ = conn.change_property8(
                        PropMode::REPLACE,
                        req.requestor,
                        prop,
                        atoms.image_png,
                        png,
                    );
                    accepted = true;
                }
            } else if req.target == atoms.text_uri_list {
                if let Some(ref uri) = self.file_uri {
                    let body = format!("{uri}\r\n");
                    let _ = conn.change_property8(
                        PropMode::REPLACE,
                        req.requestor,
                        prop,
                        atoms.text_uri_list,
                        body.as_bytes(),
                    );
                    accepted = true;
                }
            } else if req.target == atoms.gnome_copied_files {
                if let Some(ref uri) = self.file_uri {
                    let body = format!("copy\n{uri}");
                    let _ = conn.change_property8(
                        PropMode::REPLACE,
                        req.requestor,
                        prop,
                        atoms.gnome_copied_files,
                        body.as_bytes(),
                    );
                    accepted = true;
                }
            } else if req.target == atoms.utf8_string || req.target == Atom::from(AtomEnum::STRING) {
                if let Some(ref txt) = self.text {
                    let _ = conn.change_property8(
                        PropMode::REPLACE,
                        req.requestor,
                        prop,
                        req.target,
                        txt.as_bytes(),
                    );
                    accepted = true;
                }
            }
        }
        let notify = SelectionNotifyEvent {
            response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: if accepted { prop } else { x11rb::NONE },
        };
        let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
        let _ = conn.flush();
    }
}

fn encode_uri_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Native X11 XDND v5 Drop Target Receiver (Files & Folders)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct XdndReceiver {
    source: Option<Window>,
    preferred_target: Option<Atom>,
    pending_drop_source: Option<Window>,
    pending_drop_time: u32,
    tried_fallback: bool,
}

impl XdndReceiver {
    fn pick_best_target(offered: &[Atom], atoms: &X11Atoms) -> Option<Atom> {
        let pref = [
            atoms.text_uri_list,
            atoms.utf8_string,
            atoms.text_plain_utf8,
            atoms.text_plain,
            Atom::from(AtomEnum::STRING),
        ];
        pref.into_iter().find(|&cand| offered.contains(&cand))
    }

    fn send_status(
        conn: &RustConnection,
        our_win: Window,
        source: Window,
        atoms: &X11Atoms,
        accept: bool,
    ) {
        let ev = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: source,
            type_: atoms.xdnd_status,
            data: ClientMessageData::from([
                our_win,
                if accept { 1u32 } else { 0u32 },
                0,
                0,
                if accept { atoms.xdnd_action_copy } else { 0 },
            ]),
        };
        let _ = conn.send_event(false, source, EventMask::NO_EVENT, ev);
        let _ = conn.flush();
    }

    fn send_finished(
        conn: &RustConnection,
        our_win: Window,
        source: Window,
        atoms: &X11Atoms,
        accepted: bool,
    ) {
        let ev = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: source,
            type_: atoms.xdnd_finished,
            data: ClientMessageData::from([
                our_win,
                if accepted { 1u32 } else { 0u32 },
                if accepted { atoms.xdnd_action_copy } else { 0 },
                0,
                0,
            ]),
        };
        let _ = conn.send_event(false, source, EventMask::NO_EVENT, ev);
        let _ = conn.flush();
    }

    /// Handle incoming XDND `ClientMessage` events. Returns `true` if the message was XDND.
    pub fn handle_client_message(
        &mut self,
        conn: &RustConnection,
        our_win: Window,
        atoms: &X11Atoms,
        cm: &ClientMessageEvent,
    ) -> bool {
        let d = cm.data.as_data32();
        if cm.type_ == atoms.xdnd_enter {
            let source = d[0];
            let more_than_3 = (d[1] & 1) != 0;
            let mut offered = Vec::new();
            for &a in &d[2..5] {
                if a != 0 {
                    offered.push(a);
                }
            }
            if more_than_3 {
                if let Ok(cookie) = conn.get_property(
                    false,
                    source,
                    atoms.xdnd_type_list,
                    AtomEnum::ATOM,
                    0,
                    256,
                ) {
                    if let Ok(rep) = cookie.reply() {
                        if let Some(it) = rep.value32() {
                            offered.extend(it.filter(|&a| a != 0));
                        }
                    }
                }
            }
            self.source = Some(source);
            self.preferred_target = if offered.is_empty() {
                Some(atoms.text_uri_list)
            } else {
                Self::pick_best_target(&offered, atoms)
            };
            return true;
        }
        if cm.type_ == atoms.xdnd_position {
            let source = d[0];
            if self.source.is_none() {
                self.source = Some(source);
            }
            if self.preferred_target.is_none() {
                self.preferred_target = Some(atoms.text_uri_list);
            }
            let accept = self.preferred_target.is_some();
            Self::send_status(conn, our_win, source, atoms, accept);
            return true;
        }
        if cm.type_ == atoms.xdnd_leave {
            if self.pending_drop_source.is_none() {
                self.source = None;
                self.preferred_target = None;
            }
            return true;
        }
        if cm.type_ == atoms.xdnd_drop {
            let source = if d[0] != 0 {
                d[0]
            } else {
                self.source.unwrap_or(0)
            };
            let time = if d[2] != 0 { d[2] } else { x11rb::CURRENT_TIME };
            let target = self.preferred_target.unwrap_or(atoms.text_uri_list);
            if source == 0 {
                return true;
            }
            self.pending_drop_source = Some(source);
            self.pending_drop_time = time;
            self.tried_fallback = target != atoms.text_uri_list;
            let _ = conn.convert_selection(
                our_win,
                atoms.xdnd_selection,
                target,
                atoms.xdnd_drop_prop,
                time,
            );
            let _ = conn.flush();
            return true;
        }
        false
    }

    /// Handle incoming `SelectionNotify` for `XdndSelection`.
    /// Returns `Some(PathBuf)` when a valid dropped local file or folder path is received.
    pub fn handle_selection_notify(
        &mut self,
        conn: &RustConnection,
        our_win: Window,
        atoms: &X11Atoms,
        sn: &SelectionNotifyEvent,
    ) -> Option<PathBuf> {
        if sn.selection != atoms.xdnd_selection {
            return None;
        }
        let source = self.pending_drop_source.or(self.source);
        if sn.property == x11rb::NONE {
            if !self.tried_fallback && sn.target == atoms.text_uri_list {
                self.tried_fallback = true;
                let _ = conn.convert_selection(
                    our_win,
                    atoms.xdnd_selection,
                    atoms.utf8_string,
                    atoms.xdnd_drop_prop,
                    self.pending_drop_time,
                );
                let _ = conn.flush();
                return None;
            }
            if let Some(src) = source {
                Self::send_finished(conn, our_win, src, atoms, false);
            }
            self.reset();
            return None;
        }

        let mut picked: Option<PathBuf> = None;
        if let Ok(cookie) = conn.get_property(
            true,
            our_win,
            sn.property,
            AtomEnum::ANY,
            0,
            65536,
        ) {
            if let Ok(rep) = cookie.reply() {
                let paths = parse_xdnd_uri_list(&rep.value);
                picked = paths
                    .iter()
                    .find(|p| p.exists())
                    .cloned()
                    .or_else(|| paths.into_iter().next());
            }
        }
        if let Some(src) = source {
            Self::send_finished(conn, our_win, src, atoms, picked.is_some());
        }
        self.reset();
        picked
    }

    fn reset(&mut self) {
        self.source = None;
        self.preferred_target = None;
        self.pending_drop_source = None;
        self.pending_drop_time = 0;
        self.tried_fallback = false;
    }
}

/// Parse `text/uri-list` or `UTF8_STRING` XDND payload into local filesystem paths
/// with proper UTF-8 `%XX` percent-decoding and `\r\n` stripping.
pub fn parse_xdnd_uri_list(raw: &[u8]) -> Vec<PathBuf> {
    let text = String::from_utf8_lossy(raw);
    let mut out = Vec::new();
    for line in text.split('\n') {
        let trimmed = line.trim().trim_end_matches('\r').trim_end_matches('\0');
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("file://") {
            let path_part = if rest.starts_with('/') {
                rest
            } else if let Some(stripped) = rest.strip_prefix("localhost") {
                stripped
            } else if let Some(idx) = rest.find('/') {
                &rest[idx..]
            } else {
                continue;
            };
            let decoded = percent_decode_utf8(path_part);
            if !decoded.is_empty() {
                out.push(PathBuf::from(decoded));
            }
        } else if trimmed.starts_with('/') {
            out.push(PathBuf::from(trimmed));
        }
    }
    out
}

pub fn percent_decode_utf8(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}
