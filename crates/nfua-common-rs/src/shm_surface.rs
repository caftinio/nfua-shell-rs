//! Reusable X11 MIT-SHM 24-bit TrueColor surface, compositor-off popup hygiene,
//! premultiplied icon/thumbnail downscaling, physical X11 keycode resolution
//! (layout-independent US + Ukrainian shortcuts), and strict HiDPI scale detection.

use crate::text::{FontRole, TextEngine};
use std::cell::Cell;
use std::collections::HashMap;
use std::env;
use std::sync::atomic::{AtomicBool, Ordering};
use x11rb::connection::Connection;
use x11rb::protocol::shm;
use x11rb::protocol::xproto::{
    self, BackPixmap, ConnectionExt, CreateWindowAux, EventMask, Gravity, ImageFormat, Window,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

/// Canonical outer-square cyan-blue for the 3×3 NFUA emblem (`#38bdf8`, matching `nfua-emblem.svg`).
pub const NFUA_LOGO_BLUE: (u8, u8, u8) = (0x38, 0xbd, 0xf8);
/// Canonical center-square gold-yellow for the 3×3 NFUA emblem (`#ffd700`, matching `nfua-emblem.svg`).
pub const NFUA_LOGO_YELLOW: (u8, u8, u8) = (0xff, 0xd7, 0x00);

// ---------------------------------------------------------------------------
// Strict HiDPI scale detection following FONT-AND-X11-GUIDE.md
// ---------------------------------------------------------------------------

/// Detect display scale factor following the exact NFUA OS priority order:
/// 1. Environment: `GPUI_X11_SCALE_FACTOR` -> `NFUA_SCALE_FACTOR` -> `NFUA_SCALE`
/// 2. `~/.config/nfua/shell/scale.json` (`{"scale": 2.0}`, honours `XDG_CONFIG_HOME`)
/// 3. XSETTINGS `/Gdk/WindowScalingFactor` * (normalized `/Xft/DPI` / `96.0`), where
///    `/Xft/DPI > 1000.0` is divided by `1024.0`
/// 4. X11 root `RESOURCE_MANAGER` `Xft.dpi` (e.g. `120` = 1.25x, `144` = 1.5x, `192` = 2.0x)
/// 5. `GDK_SCALE` * `GDK_DPI_SCALE`, then `QT_SCREEN_SCALE_FACTORS` / `QT_SCALE_FACTOR`
/// 6. `1.0`
///
/// A plain 96 DPI (1.0x) from XSETTINGS or `RESOURCE_MANAGER` is the X server default and is
/// often stale on a 200% desktop, so it counts as "not set": it never masks `scale.json` (which
/// is read first anyway) and never masks a real value from a lower-priority source.
///
/// Never trusts bogus RandR EDID physical mm.
pub fn detect_scale_strict(conn: Option<&RustConnection>, screen_num: usize) -> f32 {
    let env_get = |k: &str| env::var(k).ok();
    resolve_scale(
        &env_get,
        read_shell_scale_json,
        || conn.and_then(|c| read_xsettings_scale(c, screen_num)),
        || conn.and_then(|c| read_resource_manager_scale(c, screen_num)),
    )
}

/// Pure scale resolver behind [`detect_scale_strict`]. Every source is consulted lazily and
/// only when every higher-priority source is unset, so a set environment variable never costs
/// an X round trip or a file read.
fn resolve_scale(
    env_get: &dyn Fn(&str) -> Option<String>,
    scale_json: impl FnOnce() -> Option<f32>,
    xsettings: impl FnOnce() -> Option<(f32, f32)>,
    resource_manager: impl FnOnce() -> Option<f32>,
) -> f32 {
    for key in ["GPUI_X11_SCALE_FACTOR", "NFUA_SCALE_FACTOR", "NFUA_SCALE"] {
        if let Some(s) = env_get(key).as_deref().and_then(parse_positive_scale) {
            return s;
        }
    }
    if let Some(s) = scale_json() {
        return s;
    }
    if let Some((win_scale, xft_dpi)) = xsettings() {
        let combined = win_scale * (normalize_xft_dpi(xft_dpi) / 96.0);
        if combined.is_finite() && combined > 0.25 && !is_default_scale(combined) {
            return combined.clamp(0.5, 4.0);
        }
    }
    if let Some(s) = resource_manager() {
        if !is_default_scale(s) {
            return s;
        }
    }
    let gdk_scale = env_get("GDK_SCALE").as_deref().and_then(parse_positive_scale);
    let gdk_dpi = env_get("GDK_DPI_SCALE").as_deref().and_then(parse_positive_scale);
    if gdk_scale.is_some() || gdk_dpi.is_some() {
        let combined = (gdk_scale.unwrap_or(1.0) * gdk_dpi.unwrap_or(1.0)).clamp(0.5, 4.0);
        if !is_default_scale(combined) {
            return combined;
        }
    }
    if let Some(s) = env_get("QT_SCREEN_SCALE_FACTORS")
        .as_deref()
        .and_then(parse_qt_screen_factors)
    {
        return s;
    }
    if let Some(s) = env_get("QT_SCALE_FACTOR").as_deref().and_then(parse_positive_scale) {
        return s;
    }
    1.0
}

/// True for the X server default (96 DPI, 1.0x), which carries no real scale information.
fn is_default_scale(s: f32) -> bool {
    (s - 1.0).abs() <= 1.0 / 96.0
}

/// Parse `Xft.dpi` from an X11 `RESOURCE_MANAGER` string, returning a scale factor when
/// explicitly non-96 DPI (e.g. `120` -> `1.25`, `144` -> `1.5`, `168` -> `1.75`, `192` -> `2.0`).
fn parse_resource_manager_xft_scale(text: &str) -> Option<f32> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('!') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("Xft.dpi") {
                if let Ok(raw) = v.trim().parse::<f32>() {
                    let dpi = normalize_xft_dpi(raw);
                    if dpi.is_finite() && (48.0..=480.0).contains(&dpi) && (dpi - 96.0).abs() > 1.0 {
                        return Some((dpi / 96.0).clamp(0.5, 4.0));
                    }
                }
            }
        }
    }
    None
}

fn read_resource_manager_scale(conn: &RustConnection, screen_num: usize) -> Option<f32> {
    let root = conn.setup().roots.get(screen_num)?.root;
    let rep = conn
        .get_property(
            false,
            root,
            xproto::AtomEnum::RESOURCE_MANAGER,
            xproto::AtomEnum::STRING,
            0,
            16384,
        )
        .ok()?
        .reply()
        .ok()?;
    let text = String::from_utf8_lossy(&rep.value);
    parse_resource_manager_xft_scale(&text)
}

/// Read configured scale from `~/.config/nfua/shell/scale.json` (`{"scale": 1.25}`).
fn read_shell_scale_json() -> Option<f32> {
    read_scale_json_at(&crate::paths::shell_file("scale.json"))
}

fn read_scale_json_at(p: &std::path::Path) -> Option<f32> {
    crate::monitor_scale::shell_scale_of(&crate::config::read(p)).map(|s| s as f32)
}

/// Normalize XSETTINGS `/Xft/DPI` (1024ths of a DPI, e.g. `98304` -> `96.0`).
pub fn normalize_xft_dpi(raw: f32) -> f32 {
    if !raw.is_finite() || raw <= 0.0 {
        96.0
    } else if raw > 1000.0 {
        raw / 1024.0
    } else {
        raw
    }
}

fn parse_positive_scale(s: &str) -> Option<f32> {
    let v: f32 = s.trim().parse().ok()?;
    if v.is_finite() && (0.5..=4.0).contains(&v) {
        Some(v)
    } else {
        None
    }
}

fn parse_qt_screen_factors(raw: &str) -> Option<f32> {
    for part in raw.split(';') {
        let val = part.split_once('=').map(|(_, r)| r).unwrap_or(part).trim();
        if let Some(s) = parse_positive_scale(val) {
            return Some(s);
        }
    }
    None
}

fn read_xsettings_scale(conn: &RustConnection, screen_num: usize) -> Option<(f32, f32)> {
    let sel_name = format!("_XSETTINGS_S{screen_num}");
    let sel_atom = conn.intern_atom(false, sel_name.as_bytes()).ok()?.reply().ok()?.atom;
    let owner = conn.get_selection_owner(sel_atom).ok()?.reply().ok()?.owner;
    if owner == 0 {
        return None;
    }
    let prop_atom = conn.intern_atom(false, b"_XSETTINGS_SETTINGS").ok()?.reply().ok()?.atom;
    let reply = conn
        .get_property(false, owner, prop_atom, prop_atom, 0, 16384)
        .ok()?
        .reply()
        .ok()?;
    let data = &reply.value;
    if data.len() < 12 {
        return None;
    }
    let le = data[0] == 0;
    let read_u16 = |off: usize| -> u16 {
        if le {
            u16::from_le_bytes([data[off], data[off + 1]])
        } else {
            u16::from_be_bytes([data[off], data[off + 1]])
        }
    };
    let read_i32 = |off: usize| -> i32 {
        if le {
            i32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
        } else {
            i32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
        }
    };
    let count = read_i32(8).max(0) as usize;
    let mut pos = 12usize;
    let mut win_scale = 1.0f32;
    let mut xft_dpi = 96.0f32;
    let mut found = false;

    for _ in 0..count {
        if pos + 4 > data.len() {
            break;
        }
        let kind = data[pos];
        let name_len = read_u16(pos + 2) as usize;
        pos += 4;
        if pos + name_len > data.len() {
            break;
        }
        let name = String::from_utf8_lossy(&data[pos..pos + name_len]).into_owned();
        pos += (name_len + 3) & !3;
        pos += 4; // last-change-serial
        if pos > data.len() {
            break;
        }
        match kind {
            0 => {
                // Integer
                if pos + 4 > data.len() {
                    break;
                }
                let val = read_i32(pos);
                pos += 4;
                if name == "Gdk/WindowScalingFactor" && val > 0 {
                    win_scale = val as f32;
                    found = true;
                } else if name == "Xft/DPI" && val > 0 {
                    xft_dpi = val as f32;
                    found = true;
                }
            }
            1 => {
                // String
                if pos + 4 > data.len() {
                    break;
                }
                let slen = read_i32(pos).max(0) as usize;
                pos += 4 + ((slen + 3) & !3);
            }
            2 => {
                // Color (4 x u16)
                pos += 8;
            }
            _ => break,
        }
    }
    if found {
        Some((win_scale, xft_dpi))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Physical X11 Keycode Resolver (XKB group 0 — US + Ukrainian layout safe!)
// ---------------------------------------------------------------------------

/// Maps X11 keysyms (group 0, base/unshifted layout) to physical X11 keycodes so
/// hotkeys and navigation work identically on US and Ukrainian layouts.
#[derive(Debug, Clone)]
pub struct PhysicalKeys {
    sym_to_code: HashMap<u32, u8>,
    code_to_sym: [u32; 256],
    code_to_shift: [u32; 256],
}

impl Default for PhysicalKeys {
    fn default() -> Self {
        Self {
            sym_to_code: HashMap::new(),
            code_to_sym: [0; 256],
            code_to_shift: [0; 256],
        }
    }
}

impl PhysicalKeys {
    pub fn from_connection(conn: &RustConnection) -> Self {
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let mut sym_to_code = HashMap::new();
        let mut code_to_sym = [0u32; 256];
        let mut code_to_shift = [0u32; 256];
        if let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) {
            if let Ok(rep) = cookie.reply() {
                let per = rep.keysyms_per_keycode as usize;
                if per > 0 {
                    for i in 0..count as usize {
                        let kc = min_kc + i as u8;
                        // Column 0 = base group-0 keysym (layout-independent physical key!)
                        let base_idx = i * per;
                        if let Some(&sym) = rep.keysyms.get(base_idx) {
                            if sym != 0 {
                                code_to_sym[kc as usize] = sym;
                                sym_to_code.entry(sym).or_insert(kc);
                            }
                        }
                        // Column 1 = shifted group-0 keysym
                        if per > 1 {
                            if let Some(&sym1) = rep.keysyms.get(base_idx + 1) {
                                if sym1 != 0 {
                                    code_to_shift[kc as usize] = sym1;
                                    sym_to_code.entry(sym1).or_insert(kc);
                                }
                            }
                        }
                    }
                }
            }
        }
        Self {
            sym_to_code,
            code_to_sym,
            code_to_shift,
        }
    }

    pub fn code_for_keysym(&self, keysym: u32) -> Option<u8> {
        self.sym_to_code.get(&keysym).copied()
    }

    pub fn is_keycode(&self, detail: u8, keysym: u32) -> bool {
        self.sym_to_code.get(&keysym).copied() == Some(detail)
    }

    pub fn group0_keysym(&self, detail: u8) -> u32 {
        self.code_to_sym[detail as usize]
    }

    pub fn shifted_keysym(&self, detail: u8, shift: bool) -> u32 {
        if shift {
            let s = self.code_to_shift[detail as usize];
            if s != 0 {
                return s;
            }
        }
        self.code_to_sym[detail as usize]
    }
}

// Standard X11 keysyms (group 0)
pub const XK_TAB: u32 = 0xff09;
pub const XK_RETURN: u32 = 0xff0d;
pub const XK_ESCAPE: u32 = 0xff1b;
pub const XK_DELETE: u32 = 0xffff;
pub const XK_HOME: u32 = 0xff50;
pub const XK_LEFT: u32 = 0xff51;
pub const XK_UP: u32 = 0xff52;
pub const XK_RIGHT: u32 = 0xff53;
pub const XK_DOWN: u32 = 0xff54;
pub const XK_END: u32 = 0xff57;
pub const XK_SPACE: u32 = 0x0020;
pub const XK_ALT_L: u32 = 0xffe9;
pub const XK_ALT_R: u32 = 0xffea;
pub const XK_SUPER_L: u32 = 0xffeb;
pub const XK_SUPER_R: u32 = 0xffec;

// ---------------------------------------------------------------------------
// Compositor-off 24-bit TrueColor Popup Window helper
// ---------------------------------------------------------------------------

/// Build the standard override-redirect popup `CreateWindowAux` (`background_pixmap = None`,
/// `bit_gravity = NorthWest`, `override_redirect = 1`, `save_under = 1`) so uncomposited Xorg
/// caches underlying pixels whenever supported and avoids popup smear trails.
pub fn popup_window_aux(event_mask: EventMask) -> CreateWindowAux {
    CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .override_redirect(1)
        .save_under(1)
        .event_mask(event_mask)
}

/// Create an override-redirect, non-focus-stealing, compositor-off-safe X11 popup window
/// matching the screen root visual (`background_pixmap = None`, `bit_gravity = NorthWest`,
/// `override_redirect = 1`, `save_under = 1`).
pub fn create_popup_window(
    conn: &RustConnection,
    screen_num: usize,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    event_mask: EventMask,
) -> Result<(Window, u32), String> {
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| format!("invalid X11 screen index: {screen_num}"))?;
    let win = conn.generate_id().map_err(|e| format!("generate_id: {e}"))?;
    let gc = conn.generate_id().map_err(|e| format!("generate_id gc: {e}"))?;

    let aux = popup_window_aux(event_mask);

    conn.create_window(
        screen.root_depth,
        win,
        screen.root,
        x,
        y,
        width.max(1),
        height.max(1),
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &aux,
    )
    .map_err(|e| format!("create_window: {e}"))?;

    conn.create_gc(gc, win, &xproto::CreateGCAux::new().graphics_exposures(0))
        .map_err(|e| format!("create_gc: {e}"))?;

    Ok((win, gc))
}

// ---------------------------------------------------------------------------
// X11 MIT-SHM Backbuffer (releases SHM segment immediately on `release()` / Drop)
// ---------------------------------------------------------------------------

struct ShmBacking {
    ptr: *mut u8,
    len: usize,
    seg: u32,
}

struct SurfaceSlot {
    shm: Option<ShmBacking>,
    fallback_buf: Vec<u8>,
    pending_sync: AtomicBool,
    unrendered: bool,
}

impl SurfaceSlot {
    const fn empty() -> Self {
        Self {
            shm: None,
            fallback_buf: Vec::new(),
            pending_sync: AtomicBool::new(false),
            unrendered: true,
        }
    }

    fn is_allocated(&self) -> bool {
        self.shm.is_some() || !self.fallback_buf.is_empty()
    }

    fn pixels(&self) -> &[u8] {
        if let Some(ref b) = self.shm {
            // SAFETY: Attached SysV SHM segment of `b.len` bytes owned exclusively by `ShmSurface`.
            unsafe { std::slice::from_raw_parts(b.ptr, b.len) }
        } else {
            &self.fallback_buf
        }
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        self.unrendered = false;
        if let Some(ref b) = self.shm {
            // SAFETY: Attached SysV SHM segment of `b.len` bytes owned exclusively by `ShmSurface`.
            unsafe { std::slice::from_raw_parts_mut(b.ptr, b.len) }
        } else {
            &mut self.fallback_buf
        }
    }

    fn release(&mut self, conn: &RustConnection) {
        if let Some(b) = self.shm.take() {
            let _ = shm::detach(conn, b.seg);
            let _ = conn.flush();
            unsafe {
                libc::shmdt(b.ptr.cast());
            }
        }
        if !self.fallback_buf.is_empty() {
            self.fallback_buf = Vec::new();
        }
        self.pending_sync.store(false, Ordering::Release);
        self.unrendered = true;
    }
}

/// Reusable BGRA32 X11 MIT-SHM surface with transparent `PutImage` fallback, automatic
/// pending-sync tracking, and opt-in ping-pong double buffering.
///
/// Call `release(conn)` when unmapping/hiding a popup so idle resident daemons
/// return the entire pixel buffer to the OS immediately.
pub struct ShmSurface {
    width: u32,
    height: u32,
    shm_available: bool,
    double_buffered: bool,
    draw_idx: usize,
    front_idx: Cell<usize>,
    back_dirty: Cell<bool>,
    slots: [SurfaceSlot; 2],
}

impl ShmSurface {
    pub fn new(conn: &RustConnection) -> Self {
        crate::a11y::ensure_color_filter_initialized();
        let shm_available = shm::query_version(conn)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        Self {
            width: 0,
            height: 0,
            shm_available,
            double_buffered: false,
            draw_idx: 0,
            front_idx: Cell::new(0),
            back_dirty: Cell::new(false),
            slots: [SurfaceSlot::empty(), SurfaceSlot::empty()],
        }
    }

    /// Create a ping-pong double-buffered SHM surface (`2` backing segments once sized).
    ///
    /// In double-buffered mode, `present()` uploads the active backbuffer via `ShmPutImage`
    /// without stalling on `conn.sync()`; pair with `swap_buffers()` and `sync_before_draw(conn)`
    /// (or `sync_if_pending(conn)`) so Xorg never reads a buffer while the CPU paints the next frame.
    pub fn new_double_buffered(conn: &RustConnection) -> Self {
        let mut s = Self::new(conn);
        s.double_buffered = true;
        s
    }

    /// Allocate a pure in-memory BGRA32 offscreen surface without an X11 connection.
    pub fn new_offscreen(width: u32, height: u32) -> Self {
        crate::a11y::ensure_color_filter_initialized();
        let w = width.max(1);
        let h = height.max(1);
        let len = (w as usize) * (h as usize) * 4;
        let mut slot0 = SurfaceSlot::empty();
        slot0.fallback_buf = vec![0u8; len];
        Self {
            width: w,
            height: h,
            shm_available: false,
            double_buffered: false,
            draw_idx: 0,
            front_idx: Cell::new(0),
            back_dirty: Cell::new(false),
            slots: [slot0, SurfaceSlot::empty()],
        }
    }

    /// Allocate a pure in-memory double-buffered BGRA32 offscreen surface without an X11 connection.
    pub fn new_double_buffered_offscreen(width: u32, height: u32) -> Self {
        let mut s = Self::new_offscreen(width, height);
        s.enable_double_buffer_offscreen();
        s
    }

    /// Enable ping-pong double buffering on an existing surface.
    ///
    /// If pixels are already allocated at a non-zero size, allocates the second buffer immediately
    /// (falling back cleanly to dual system-RAM buffers if a second SHM segment cannot be attached).
    pub fn enable_double_buffer(&mut self, conn: &RustConnection) {
        if self.double_buffered {
            return;
        }
        self.double_buffered = true;
        if self.width == 0 || self.height == 0 || !self.slots[self.draw_idx].is_allocated() {
            return;
        }
        let len = (self.width as usize) * (self.height as usize) * 4;
        let other = 1 - self.draw_idx;
        if self.slots[self.draw_idx].shm.is_some() {
            if let Some(backing) = Self::alloc_shm(conn, len) {
                self.slots[other].shm = Some(backing);
                self.slots[other].fallback_buf.clear();
                self.slots[other].pending_sync.store(false, Ordering::Release);
                self.slots[other].unrendered = true;
                return;
            }
            // Keep invariant: both slots either use SHM or both use fallback.
            let _ = self.sync_if_pending(conn);
            let was_unrendered = self.slots[self.draw_idx].unrendered;
            let copy = self.slots[self.draw_idx].pixels().to_vec();
            self.slots[self.draw_idx].release(conn);
            self.slots[self.draw_idx].fallback_buf = copy;
            self.slots[self.draw_idx].unrendered = was_unrendered;
            self.slots[other].fallback_buf = vec![0u8; len];
            self.slots[other].pending_sync.store(false, Ordering::Release);
            self.slots[other].unrendered = true;
            self.shm_available = false;
        } else {
            self.slots[other].fallback_buf = vec![0u8; len];
            self.slots[other].pending_sync.store(false, Ordering::Release);
            self.slots[other].unrendered = true;
        }
    }

    /// Enable ping-pong double buffering for an offscreen / fallback surface without an X11 connection.
    pub fn enable_double_buffer_offscreen(&mut self) {
        if self.double_buffered {
            return;
        }
        self.double_buffered = true;
        if self.width == 0 || self.height == 0 || !self.slots[self.draw_idx].is_allocated() {
            return;
        }
        let len = (self.width as usize) * (self.height as usize) * 4;
        let other = 1 - self.draw_idx;
        if self.slots[other].fallback_buf.is_empty() && self.slots[other].shm.is_none() {
            self.slots[other].fallback_buf = vec![0u8; len];
            self.slots[other].pending_sync.store(false, Ordering::Release);
            self.slots[other].unrendered = true;
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn is_allocated(&self) -> bool {
        self.slots[self.draw_idx].is_allocated()
            && (!self.double_buffered || self.slots[1 - self.draw_idx].is_allocated())
    }

    pub fn uses_shm(&self) -> bool {
        self.slots[self.draw_idx].shm.is_some()
    }

    /// Returns `true` when ping-pong double buffering is enabled on this surface.
    pub fn is_double_buffered(&self) -> bool {
        self.double_buffered
    }

    /// Returns `true` when the active draw buffer is a freshly allocated/resized blank buffer
    /// that has not yet been written to by any pixel-mutating method.
    pub fn is_unrendered(&self) -> bool {
        self.slots[self.draw_idx].unrendered
    }

    /// Index (`0` or `1`) of the active CPU draw backbuffer.
    pub fn active_buffer_index(&self) -> usize {
        self.draw_idx
    }

    /// Index (`0` or `1`) of the most recently presented buffer.
    pub fn front_buffer_index(&self) -> usize {
        self.front_idx.get()
    }

    /// Swap active CPU draw buffer between slot `0` and slot `1` (no-op when single-buffered).
    pub fn swap_buffers(&mut self) {
        if self.double_buffered {
            self.draw_idx = 1 - self.draw_idx;
            self.back_dirty.set(false);
        }
    }

    /// Returns `true` if any SHM slot has an un-synced `ShmPutImage` in flight with Xorg.
    pub fn needs_sync(&self) -> bool {
        self.slots[0].pending_sync.load(Ordering::Acquire)
            || self.slots[1].pending_sync.load(Ordering::Acquire)
    }

    /// Returns `true` only if the *current draw backbuffer* still has an un-synced `ShmPutImage`.
    ///
    /// In double-buffered mode after `swap_buffers()`, this is `false` on alternating frames so
    /// [`Self::sync_before_draw`] does not stall CPU painting while Xorg reads the front buffer.
    pub fn needs_draw_sync(&self) -> bool {
        self.slots[self.draw_idx].pending_sync.load(Ordering::Acquire)
    }

    fn clear_all_pending_sync(&self) {
        self.slots[0].pending_sync.store(false, Ordering::Release);
        self.slots[1].pending_sync.store(false, Ordering::Release);
    }

    /// Issue `conn.sync()` only if any SHM buffer currently has a pending `ShmPutImage` in flight.
    /// Returns `Ok(true)` when a sync round-trip was performed, or `Ok(false)` when already clean.
    pub fn sync_if_pending(&mut self, conn: &RustConnection) -> Result<bool, String> {
        if !self.needs_sync() {
            return Ok(false);
        }
        conn.sync().map_err(|e| format!("shm sync: {e}"))?;
        self.clear_all_pending_sync();
        Ok(true)
    }

    /// Synchronize before mutating the active draw buffer when that buffer still has an in-flight
    /// `ShmPutImage`. In double-buffered mode after `swap_buffers()`, skips syncing when the newly
    /// active backbuffer is already idle.
    pub fn sync_before_draw(&mut self, conn: &RustConnection) -> Result<(), String> {
        if !self.needs_draw_sync() {
            return Ok(());
        }
        conn.sync().map_err(|e| format!("shm sync: {e}"))?;
        self.clear_all_pending_sync();
        Ok(())
    }

    /// Ensure the pixel buffer is allocated for `(width, height)`.
    pub fn ensure_size(&mut self, conn: &RustConnection, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.width == w && self.height == h && self.is_allocated() {
            return;
        }
        self.release(conn);
        let len = (w as usize) * (h as usize) * 4;

        if self.shm_available {
            if let Some(b0) = Self::alloc_shm(conn, len) {
                if self.double_buffered {
                    if let Some(b1) = Self::alloc_shm(conn, len) {
                        self.slots[0].shm = Some(b0);
                        self.slots[0].unrendered = true;
                        self.slots[1].shm = Some(b1);
                        self.slots[1].unrendered = true;
                        self.width = w;
                        self.height = h;
                        return;
                    }
                    // Second segment refused: detach first cleanly and fall back to dual RAM buffers.
                    let _ = shm::detach(conn, b0.seg);
                    let _ = conn.flush();
                    unsafe {
                        libc::shmdt(b0.ptr.cast());
                    }
                    self.shm_available = false;
                } else {
                    self.slots[0].shm = Some(b0);
                    self.slots[0].unrendered = true;
                    self.width = w;
                    self.height = h;
                    return;
                }
            } else {
                // Fall back cleanly if shmget/attach is refused in a restricted container
                self.shm_available = false;
            }
        }
        self.slots[0].fallback_buf = vec![0u8; len];
        self.slots[0].unrendered = true;
        if self.double_buffered {
            self.slots[1].fallback_buf = vec![0u8; len];
            self.slots[1].unrendered = true;
        }
        self.width = w;
        self.height = h;
    }

    fn alloc_shm(conn: &RustConnection, len: usize) -> Option<ShmBacking> {
        // SAFETY: SysV `shmget`, `shmat`, and immediate `IPC_RMID` so kernel reclaims
        // the segment automatically even if the process is SIGKILLed.
        let shmid = unsafe {
            libc::shmget(
                libc::IPC_PRIVATE,
                len,
                libc::IPC_CREAT | 0o600,
            )
        };
        if shmid < 0 {
            return None;
        }
        let ptr = unsafe { libc::shmat(shmid, std::ptr::null(), 0) };
        // Mark for immediate kernel destruction once all attachments detach.
        unsafe {
            libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
        }
        if ptr == usize::MAX as *mut libc::c_void || ptr.is_null() {
            return None;
        }
        let Ok(seg) = conn.generate_id() else {
            unsafe {
                libc::shmdt(ptr);
            }
            return None;
        };
        let Some(cookie) = shm::attach(conn, seg, shmid as u32, false).ok() else {
            unsafe {
                libc::shmdt(ptr);
            }
            return None;
        };
        if cookie.check().ok().is_none() {
            let _ = shm::detach(conn, seg);
            let _ = conn.flush();
            unsafe {
                libc::shmdt(ptr);
            }
            return None;
        }
        Some(ShmBacking {
            ptr: ptr.cast::<u8>(),
            len,
            seg,
        })
    }

    /// Release all backing pixel memory (detaches MIT-SHM + `shmdt` + frees fallback buffers).
    pub fn release(&mut self, conn: &RustConnection) {
        self.slots[0].release(conn);
        self.slots[1].release(conn);
        self.draw_idx = 0;
        self.front_idx.set(0);
        self.back_dirty.set(false);
        self.width = 0;
        self.height = 0;
    }

    pub fn pixels_mut(&mut self) -> &mut [u8] {
        self.back_dirty.set(true);
        self.slots[self.draw_idx].pixels_mut()
    }

    pub fn pixels(&self) -> &[u8] {
        self.slots[self.draw_idx].pixels()
    }

    /// Choose which slot `present_rect` reads from: if double-buffered and nothing was drawn into
    /// the current backbuffer since the last swap (`!back_dirty`), serve `Expose` repairs from the
    /// most recently presented front buffer instead of a stale/blank backbuffer.
    fn rect_source_slot_index(&self) -> usize {
        if self.double_buffered && !self.back_dirty.get() {
            self.front_idx.get()
        } else {
            self.draw_idx
        }
    }

    /// Present only a dirty sub-rectangle `(rx, ry, rw, rh)` of the backbuffer to `window` via
    /// `ShmPutImage` (non-blocking flush, ideal for high-rate X11 `Expose` repaints while dragging
    /// windows on uncomposited X11 — sends only the tiny uncovered strip instead of the full 4K frame).
    ///
    /// Automatically marks `pending_sync = true` when backed by MIT-SHM (`uses_shm()`).
    #[allow(clippy::too_many_arguments)]
    pub fn present_rect(
        &self,
        conn: &RustConnection,
        window: Window,
        gc: u32,
        depth: u8,
        rx: i32,
        ry: i32,
        rw: i32,
        rh: i32,
    ) -> Result<(), String> {
        if self.width == 0 || self.height == 0 || rw <= 0 || rh <= 0 {
            return Ok(());
        }
        let x0 = rx.clamp(0, self.width as i32);
        let y0 = ry.clamp(0, self.height as i32);
        let x1 = (rx + rw).clamp(0, self.width as i32);
        let y1 = (ry + rh).clamp(0, self.height as i32);
        let w = x1 - x0;
        let h = y1 - y0;
        if w <= 0 || h <= 0 {
            return Ok(());
        }
        let slot_idx = self.rect_source_slot_index();
        let slot = &self.slots[slot_idx];
        if slot.unrendered {
            return Ok(());
        }
        if let Some((mode, strength)) = crate::a11y::active_color_filter() {
            let src = slot.pixels();
            let stride = (self.width as usize) * 4;
            let row_bytes = (w as usize) * 4;
            let mut rect_buf = Vec::with_capacity(row_bytes * (h as usize));
            for row in y0..y1 {
                let start = (row as usize) * stride + (x0 as usize) * 4;
                rect_buf.extend_from_slice(&src[start..start + row_bytes]);
            }
            crate::a11y::daltonize_bgra_inplace(&mut rect_buf, mode, strength);
            self.upload_bgra_rect(
                conn,
                window,
                gc,
                depth,
                x0 as i16,
                y0 as i16,
                w as u32,
                h as u32,
                &rect_buf,
            )?;
            if self.back_dirty.get() {
                self.front_idx.set(slot_idx);
            }
            return conn.flush().map_err(|e| format!("flush: {e}"));
        }
        if let Some(ref b) = slot.shm {
            shm::put_image(
                conn,
                window,
                gc,
                self.width as u16,
                self.height as u16,
                x0 as u16,
                y0 as u16,
                w as u16,
                h as u16,
                x0 as i16,
                y0 as i16,
                depth,
                ImageFormat::Z_PIXMAP.into(),
                false,
                b.seg,
                0,
            )
            .map_err(|e| format!("shm::put_image(rect): {e}"))?;
            slot.pending_sync.store(true, Ordering::Release);
            if self.back_dirty.get() {
                self.front_idx.set(slot_idx);
            }
            return Ok(());
        }
        self.present_slot_fallback(slot_idx, conn, window, gc, depth)
    }

    /// Blit sub-rectangle `(rx, ry, rw, rh)` from this surface onto `(dst_x, dst_y)` of `window`.
    #[allow(clippy::too_many_arguments)]
    pub fn present_subrect_to(
        &self,
        conn: &RustConnection,
        window: Window,
        gc: u32,
        depth: u8,
        rx: i32,
        ry: i32,
        dst_x: i32,
        dst_y: i32,
        rw: i32,
        rh: i32,
    ) -> Result<(), String> {
        if self.width == 0 || self.height == 0 || rw <= 0 || rh <= 0 {
            return Ok(());
        }
        let x0 = rx.clamp(0, self.width as i32);
        let y0 = ry.clamp(0, self.height as i32);
        let x1 = (rx + rw).clamp(0, self.width as i32);
        let y1 = (ry + rh).clamp(0, self.height as i32);
        let w = x1 - x0;
        let h = y1 - y0;
        if w <= 0 || h <= 0 {
            return Ok(());
        }
        let slot_idx = self.rect_source_slot_index();
        let slot = &self.slots[slot_idx];
        if slot.unrendered {
            return Ok(());
        }
        if let Some((mode, strength)) = crate::a11y::active_color_filter() {
            let src = slot.pixels();
            let stride = (self.width as usize) * 4;
            let row_bytes = (w as usize) * 4;
            let mut rect_buf = Vec::with_capacity(row_bytes * (h as usize));
            for row in y0..y1 {
                let start = (row as usize) * stride + (x0 as usize) * 4;
                rect_buf.extend_from_slice(&src[start..start + row_bytes]);
            }
            crate::a11y::daltonize_bgra_inplace(&mut rect_buf, mode, strength);
            self.upload_bgra_rect(
                conn,
                window,
                gc,
                depth,
                dst_x as i16,
                dst_y as i16,
                w as u32,
                h as u32,
                &rect_buf,
            )?;
            if self.back_dirty.get() {
                self.front_idx.set(slot_idx);
            }
            return Ok(());
        }
        if let Some(ref b) = slot.shm {
            shm::put_image(
                conn,
                window,
                gc,
                self.width as u16,
                self.height as u16,
                x0 as u16,
                y0 as u16,
                w as u16,
                h as u16,
                dst_x as i16,
                dst_y as i16,
                depth,
                ImageFormat::Z_PIXMAP.into(),
                false,
                b.seg,
                0,
            )
            .map_err(|e| format!("shm::put_image(subrect): {e}"))?;
            slot.pending_sync.store(true, Ordering::Release);
            if self.back_dirty.get() {
                self.front_idx.set(slot_idx);
            }
            return Ok(());
        }
        let src = slot.pixels();
        let stride = (self.width as usize) * 4;
        let row_bytes = (w as usize) * 4;
        let mut rect_buf = Vec::with_capacity(row_bytes * (h as usize));
        for row in y0..y1 {
            let start = (row as usize) * stride + (x0 as usize) * 4;
            rect_buf.extend_from_slice(&src[start..start + row_bytes]);
        }
        self.upload_bgra_rect(
            conn,
            window,
            gc,
            depth,
            dst_x as i16,
            dst_y as i16,
            w as u32,
            h as u32,
            &rect_buf,
        )?;
        if self.back_dirty.get() {
            self.front_idx.set(slot_idx);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_bgra_rect(
        &self,
        conn: &RustConnection,
        window: Window,
        gc: u32,
        depth: u8,
        dst_x: i16,
        dst_y: i16,
        w: u32,
        h: u32,
        bgra: &[u8],
    ) -> Result<(), String> {
        // Chunked PutImage so huge 4K buffers never exceed X11 max_request_len.
        let row_bytes = (w as usize) * 4;
        let max_chunk_rows = (196_608 / row_bytes.max(1)).max(1);
        let mut y = 0usize;
        let h_usize = h as usize;
        while y < h_usize {
            let rows = max_chunk_rows.min(h_usize - y);
            let start = y * row_bytes;
            let end = (y + rows) * row_bytes;
            conn.put_image(
                ImageFormat::Z_PIXMAP,
                window,
                gc,
                w as u16,
                rows as u16,
                dst_x,
                dst_y + y as i16,
                0,
                depth,
                &bgra[start..end],
            )
            .map_err(|e| format!("put_image: {e}"))?;
            y += rows;
        }
        Ok(())
    }

    fn present_slot_fallback(
        &self,
        slot_idx: usize,
        conn: &RustConnection,
        window: Window,
        gc: u32,
        depth: u8,
    ) -> Result<(), String> {
        let buf = &self.slots[slot_idx].fallback_buf;
        if buf.is_empty() {
            return Ok(());
        }
        self.upload_bgra_rect(conn, window, gc, depth, 0, 0, self.width, self.height, buf)?;
        self.front_idx.set(slot_idx);
        self.back_dirty.set(false);
        conn.flush().map_err(|e| format!("flush: {e}"))
    }

    fn present_impl(
        &self,
        conn: &RustConnection,
        window: Window,
        gc: u32,
        depth: u8,
        sync_after: bool,
    ) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Ok(());
        }
        let slot_idx = self.draw_idx;
        let slot = &self.slots[slot_idx];
        if slot.unrendered {
            return Ok(());
        }
        if let Some((mode, strength)) = crate::a11y::active_color_filter() {
            let mut filtered = slot.pixels().to_vec();
            crate::a11y::daltonize_bgra_inplace(&mut filtered, mode, strength);
            self.upload_bgra_rect(
                conn,
                window,
                gc,
                depth,
                0,
                0,
                self.width,
                self.height,
                &filtered,
            )?;
            self.front_idx.set(slot_idx);
            self.back_dirty.set(false);
            if sync_after {
                conn.sync().map_err(|e| format!("shm sync: {e}"))?;
            } else {
                conn.flush().map_err(|e| format!("flush: {e}"))?;
            }
            self.clear_all_pending_sync();
            return Ok(());
        }
        if let Some(ref b) = slot.shm {
            shm::put_image(
                conn,
                window,
                gc,
                self.width as u16,
                self.height as u16,
                0,
                0,
                self.width as u16,
                self.height as u16,
                0,
                0,
                depth,
                ImageFormat::Z_PIXMAP.into(),
                false,
                b.seg,
                0,
            )
            .map_err(|e| format!("shm::put_image: {e}"))?;
            slot.pending_sync.store(true, Ordering::Release);
            self.front_idx.set(slot_idx);
            self.back_dirty.set(false);
            if sync_after {
                // Sync barrier: guarantees Xorg has finished reading `b.seg` before the caller
                // can clear/mutate the SHM buffer for the next frame (eliminates uncomposited flicker!).
                conn.sync().map_err(|e| format!("shm sync: {e}"))?;
                self.clear_all_pending_sync();
                return Ok(());
            }
            return conn.flush().map_err(|e| format!("flush: {e}"));
        }
        self.present_slot_fallback(slot_idx, conn, window, gc, depth)
    }

    /// Present the entire backbuffer to `window` via `ShmPutImage` (or `PutImage` fallback).
    ///
    /// - In single-buffered mode, runs a `conn.sync()` barrier so immediate follow-up mutations
    ///   never tear (100% backwards-compatible with existing single-buffered callers).
    /// - In double-buffered mode, flushes without stalling on `conn.sync()` and marks
    ///   `pending_sync = true` so callers can `swap_buffers()` and paint the next frame in parallel.
    pub fn present(&self, conn: &RustConnection, window: Window, gc: u32, depth: u8) -> Result<(), String> {
        self.present_impl(conn, window, gc, depth, !self.double_buffered)
    }

    /// Pipelined non-blocking full-frame present: sends `ShmPutImage` + `conn.flush()` and marks
    /// `pending_sync = true` without waiting for `conn.sync()` even in single-buffered mode.
    ///
    /// Pair with [`Self::sync_before_draw`] or [`Self::sync_if_pending`] before mutating pixels.
    pub fn present_async(
        &self,
        conn: &RustConnection,
        window: Window,
        gc: u32,
        depth: u8,
    ) -> Result<(), String> {
        self.present_impl(conn, window, gc, depth, false)
    }

    /// Present the active backbuffer asynchronously and immediately flip to the ping-pong buffer
    /// (in double-buffered mode). Pair with [`Self::sync_before_draw`] before the next draw pass.
    pub fn present_and_swap(
        &mut self,
        conn: &RustConnection,
        window: Window,
        gc: u32,
        depth: u8,
    ) -> Result<(), String> {
        if self.slots[self.draw_idx].unrendered {
            return Ok(());
        }
        self.present_async(conn, window, gc, depth)?;
        self.swap_buffers();
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Crisp 24-bit BGRA32 drawing helpers
    // -----------------------------------------------------------------------

    pub fn clear(&mut self, rgb: (u8, u8, u8)) {
        let (r, g, b) = rgb;
        // Runtime-dispatched AVX2 (32-byte stores) / scalar fill over the whole buffer.
        crate::simd::fill_bgra(self.pixels_mut(), [b, g, r, 255u8]);
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: (u8, u8, u8)) {
        let bw = self.width as i32;
        let bh = self.height as i32;
        let x0 = x.max(0).min(bw);
        let y0 = y.max(0).min(bh);
        let x1 = (x + w).max(0).min(bw);
        let y1 = (y + h).max(0).min(bh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let (r, g, b) = rgb;
        let pat = [b, g, r, 255u8];
        let stride = self.width as usize;
        let row_bytes = (x1 - x0) as usize * 4;
        let buf = self.pixels_mut();
        for py in y0..y1 {
            let off = ((py as usize) * stride + x0 as usize) * 4;
            crate::simd::fill_bgra(&mut buf[off..off + row_bytes], pat);
        }
    }

    pub fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, thickness: i32, rgb: (u8, u8, u8)) {
        let t = thickness.max(1);
        self.fill_rect(x, y, w, t, rgb);
        self.fill_rect(x, y + h - t, w, t, rgb);
        self.fill_rect(x, y, t, h, rgb);
        self.fill_rect(x + w - t, y, t, h, rgb);
    }

    /// Canonical NFUA 3x3 emblem (Rule #1: strict 90-degree sharp corners, zero rounding,
    /// zero squircle wrapper — 8 cyan `#38bdf8` outer squares + 1 gold `#ffd700` center square).
    /// Always fits strictly inside `(x, y, size_px, size_px)` including 100% scale (`18..=22px`).
    pub fn draw_nfua_logo_3x3(&mut self, x: i32, y: i32, size_px: i32) {
        if size_px < 5 {
            return;
        }
        let gap = (size_px / 14).max(1);
        let sq = ((size_px - 2 * gap) / 3).max(1);
        let total = sq * 3 + gap * 2;
        let x0 = x + (size_px - total) / 2;
        let y0 = y + (size_px - total) / 2;
        for r in 0..3 {
            for c in 0..3 {
                let col = if r == 1 && c == 1 {
                    NFUA_LOGO_YELLOW
                } else {
                    NFUA_LOGO_BLUE
                };
                self.fill_rect(x0 + c * (sq + gap), y0 + r * (sq + gap), sq, sq, col);
            }
        }
    }

    /// Encode the current BGRA backbuffer to an RGBA PNG on disk (for `--shot` / visual tests).
    pub fn save_png(&self, path: &std::path::Path) -> Result<(), String> {
        let w = self.width;
        let h = self.height;
        if w == 0 || h == 0 {
            return Err("empty surface".into());
        }
        let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| e.to_string())?;
        let src = self.pixels();
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        for (s, d) in src.as_chunks::<4>().0.iter().zip(rgba.as_chunks_mut::<4>().0.iter_mut()) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
        writer.write_image_data(&rgba).map_err(|e| e.to_string())
    }

    /// Blit a decoded premultiplied RGBA `IconPixmap` onto the BGRA backbuffer.
    pub fn blit_icon(&mut self, dx: i32, dy: i32, ic: &crate::icon_loader::IconPixmap) {
        let bw = self.width;
        let bh = self.height;
        crate::icon_loader::blit_rgba_to_bgra(self.pixels_mut(), bw, bh, dx, dy, ic);
    }

    /// Alpha-blend a solid rectangle onto the opaque BGRA backbuffer.
    pub fn blend_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: (u8, u8, u8), alpha: u8) {
        if alpha == 0 {
            return;
        }
        if alpha == 255 {
            self.fill_rect(x, y, w, h, rgb);
            return;
        }
        let bw = self.width as i32;
        let bh = self.height as i32;
        let x0 = x.max(0).min(bw);
        let y0 = y.max(0).min(bh);
        let x1 = (x + w).max(0).min(bw);
        let y1 = (y + h).max(0).min(bh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let stride = self.width as usize;
        let row_bytes = (x1 - x0) as usize * 4;
        let buf = self.pixels_mut();
        for py in y0..y1 {
            let off = ((py as usize) * stride + x0 as usize) * 4;
            crate::simd::blend_const_u8(&mut buf[off..off + row_bytes], rgb, alpha);
        }
    }

    /// Darken the entire surface by multiplying RGB by `keep_num / 255` (fast overlay dim).
    pub fn dim_all(&mut self, keep_num: u32) {
        crate::simd::dim_bgra(self.pixels_mut(), keep_num);
    }

    /// Draw a crisp diagonal X mark inside `(x, y, w, h)` (e.g. tile close button).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_x_mark(&mut self, x: i32, y: i32, w: i32, h: i32, pad: i32, stroke: i32, rgb: (u8, u8, u8)) {
        let x0 = x + pad;
        let y0 = y + pad;
        let len = (w.min(h) - 2 * pad).max(2);
        let half = (stroke / 2).max(0);
        for i in 0..len {
            self.fill_rect(x0 + i - half, y0 + i - half, stroke.max(1), stroke.max(1), rgb);
            self.fill_rect(x0 + (len - 1 - i) - half, y0 + i - half, stroke.max(1), stroke.max(1), rgb);
        }
    }

    /// Blit a BGRA/ARGB source image scaled cleanly into `(dst_x, dst_y, dst_w, dst_h)` using
    /// premultiplied area-average / bilinear sampling (with 1px clamped edge guard so edges
    /// never fringe or bleed).
    #[allow(clippy::too_many_arguments)]
    pub fn blit_bgra_scaled(
        &mut self,
        src_bgra: &[u8],
        src_w: u32,
        src_h: u32,
        dst_x: i32,
        dst_y: i32,
        dst_w: u32,
        dst_h: u32,
        has_alpha: bool,
    ) {
        if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
            return;
        }
        let bw = self.width as i32;
        let bh = self.height as i32;
        let stride = self.width as usize;
        let buf = self.pixels_mut();

        // Ultra-fast 1:1 row memcpy when XRender already scaled thumbnail to exact tile size!
        if src_w == dst_w && src_h == dst_h && !has_alpha {
            let src_stride = (src_w as usize) * 4;
            let copy_x0 = dst_x.max(0);
            let copy_x1 = (dst_x + dst_w as i32).min(bw);
            if copy_x0 < copy_x1 {
                let sx_off = (copy_x0 - dst_x) as usize * 4;
                let row_bytes = (copy_x1 - copy_x0) as usize * 4;
                for dy in 0..dst_h as i32 {
                    let py = dst_y + dy;
                    if py < 0 || py >= bh {
                        continue;
                    }
                    let s_start = (dy as usize) * src_stride + sx_off;
                    let d_start = ((py as usize) * stride + copy_x0 as usize) * 4;
                    if s_start + row_bytes <= src_bgra.len() && d_start + row_bytes <= buf.len() {
                        buf[d_start..d_start + row_bytes]
                            .copy_from_slice(&src_bgra[s_start..s_start + row_bytes]);
                    }
                }
            }
            return;
        }

        let sx_scale = src_w as f32 / dst_w as f32;
        let sy_scale = src_h as f32 / dst_h as f32;

        for dy in 0..dst_h as i32 {
            let py = dst_y + dy;
            if py < 0 || py >= bh {
                continue;
            }
            let sy0 = ((dy as f32) * sy_scale).floor() as u32;
            let sy1 = (((dy + 1) as f32) * sy_scale).ceil().max(sy0 as f32 + 1.0) as u32;
            let sy1 = sy1.min(src_h);
            let row_off = (py as usize) * stride;

            for dx in 0..dst_w as i32 {
                let px = dst_x + dx;
                if px < 0 || px >= bw {
                    continue;
                }
                let sx0 = ((dx as f32) * sx_scale).floor() as u32;
                let sx1 = (((dx + 1) as f32) * sx_scale).ceil().max(sx0 as f32 + 1.0) as u32;
                let sx1 = sx1.min(src_w);

                // Premultiplied box filter (crisp downscale without aliasing)
                let mut acc_b = 0u64;
                let mut acc_g = 0u64;
                let mut acc_r = 0u64;
                let mut acc_a = 0u64;
                let mut cnt = 0u64;

                let step_y = ((sy1 - sy0) / 4).max(1);
                let step_x = ((sx1 - sx0) / 4).max(1);
                let mut sy = sy0;
                while sy < sy1 {
                    let srow = (sy as usize) * (src_w as usize);
                    let mut sx = sx0;
                    while sx < sx1 {
                        let off = (srow + sx as usize) * 4;
                        if off + 3 < src_bgra.len() {
                            let b = src_bgra[off] as u64;
                            let g = src_bgra[off + 1] as u64;
                            let r = src_bgra[off + 2] as u64;
                            let a = if has_alpha { src_bgra[off + 3] as u64 } else { 255 };
                            acc_b += b * a;
                            acc_g += g * a;
                            acc_r += r * a;
                            acc_a += a;
                            cnt += 1;
                        }
                        sx += step_x;
                    }
                    sy += step_y;
                }
                if cnt == 0 {
                    continue;
                }
                let avg_a = (acc_a / cnt).min(255) as u8;
                if avg_a == 0 {
                    continue;
                }
                let sb = acc_b.checked_div(acc_a).unwrap_or(0).min(255) as u8;
                let sg = acc_g.checked_div(acc_a).unwrap_or(0).min(255) as u8;
                let sr = acc_r.checked_div(acc_a).unwrap_or(0).min(255) as u8;
                let doff = (row_off + px as usize) * 4;
                if !has_alpha || avg_a == 255 {
                    buf[doff] = sb;
                    buf[doff + 1] = sg;
                    buf[doff + 2] = sr;
                    buf[doff + 3] = 255;
                } else {
                    let au = avg_a as u32;
                    let inv = 255 - au;
                    buf[doff] = ((sb as u32 * au + buf[doff] as u32 * inv + 127) / 255) as u8;
                    buf[doff + 1] =
                        ((sg as u32 * au + buf[doff + 1] as u32 * inv + 127) / 255) as u8;
                    buf[doff + 2] =
                        ((sr as u32 * au + buf[doff + 2] as u32 * inv + 127) / 255) as u8;
                    buf[doff + 3] = 255;
                }
            }
        }
    }

    /// Draw a single line of text via `TextEngine` directly onto this surface.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        engine: &mut TextEngine,
        origin_x: i32,
        baseline_y: i32,
        clip_max_x: i32,
        text: &str,
        logical_px: f32,
        scale: f32,
        role: FontRole,
        color_rgb: (u8, u8, u8),
    ) -> i32 {
        let w = self.width;
        let h = self.height;
        let buf = self.pixels_mut();
        engine.draw_line_bgra(
            buf, w, h, origin_x, baseline_y, clip_max_x, text, logical_px, scale, role, color_rgb,
        )
    }
}

impl Drop for ShmSurface {
    fn drop(&mut self) {
        for slot in &mut self.slots {
            if let Some(b) = slot.shm.take() {
                // Note: X server cleans up ShmSeg when connection closes; detach local mapping here.
                unsafe {
                    libc::shmdt(b.ptr.cast());
                }
            }
        }
    }
}

/// Configure glibc malloc so multi-MB capture/render buffers use dedicated `mmap`
/// mappings and return straight to the kernel when freed (prevents 500+ MB heap pinning).
pub fn configure_glibc_allocator() {
    #[cfg(target_env = "gnu")]
    unsafe {
        extern "C" {
            fn mallopt(param: libc::c_int, value: libc::c_int) -> libc::c_int;
        }
        const M_TRIM_THRESHOLD: libc::c_int = -1;
        const M_MMAP_THRESHOLD: libc::c_int = -3;
        const M_ARENA_MAX: libc::c_int = -8;
        let _ = mallopt(M_MMAP_THRESHOLD, 1024 * 1024); // 1 MB
        let _ = mallopt(M_TRIM_THRESHOLD, 2 * 1024 * 1024); // 2 MB
        let _ = mallopt(M_ARENA_MAX, 2);
    }
}

/// Return freed heap pages to the kernel immediately (`malloc_trim(0)`).
pub fn trim_heap() {
    #[cfg(target_env = "gnu")]
    unsafe {
        extern "C" {
            fn malloc_trim(pad: libc::size_t) -> libc::c_int;
        }
        let _ = malloc_trim(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_xft_dpi() {
        assert!((normalize_xft_dpi(98304.0) - 96.0).abs() < 1e-3);
        assert!((normalize_xft_dpi(196608.0) - 192.0).abs() < 1e-3);
        assert!((normalize_xft_dpi(96.0) - 96.0).abs() < 1e-3);
        assert!((normalize_xft_dpi(0.0) - 96.0).abs() < 1e-3);
    }

    #[test]
    fn test_parse_qt_screen_factors() {
        assert_eq!(parse_qt_screen_factors("2"), Some(2.0));
        assert_eq!(parse_qt_screen_factors("HDMI-0=2;DP-0=1"), Some(2.0));
        assert_eq!(parse_qt_screen_factors("DP-1=1.5"), Some(1.5));
        assert_eq!(parse_qt_screen_factors(""), None);
    }

    #[test]
    fn test_parse_resource_manager_xft_scale() {
        assert_eq!(parse_resource_manager_xft_scale("Xft.dpi:\t120\n"), Some(1.25));
        assert_eq!(parse_resource_manager_xft_scale("Xft.dpi: 144\n"), Some(1.5));
        assert_eq!(parse_resource_manager_xft_scale("Xft.dpi: 168\n"), Some(1.75));
        assert_eq!(parse_resource_manager_xft_scale("Xft.dpi: 192\n"), Some(2.0));
        // Default 96 DPI should return None so scale.json fallback can still apply
        assert_eq!(parse_resource_manager_xft_scale("Xft.dpi: 96\n"), None);
        assert_eq!(parse_resource_manager_xft_scale("! Xft.dpi: 144\n"), None);
    }

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    const XSETTINGS_96: Option<(f32, f32)> = Some((1.0, 98304.0));

    #[test]
    fn stale_xsettings_96_never_masks_scale_json() {
        let env = env_of(&[]);
        let s = resolve_scale(&env, || Some(2.0), || XSETTINGS_96, || None);
        assert_eq!(s, 2.0);
    }

    #[test]
    fn stale_resource_manager_96_never_masks_scale_json() {
        let env = env_of(&[]);
        // RESOURCE_MANAGER parsing already reports 96 DPI as None; a raw 1.0 is ignored too.
        let s = resolve_scale(&env, || Some(2.0), || XSETTINGS_96, || Some(1.0));
        assert_eq!(s, 2.0);
        assert_eq!(parse_resource_manager_xft_scale("Xft.dpi: 96\n"), None);
    }

    #[test]
    fn scale_json_beats_a_real_xft_value_and_toolkit_env() {
        let env = env_of(&[("GDK_SCALE", "3"), ("QT_SCALE_FACTOR", "3")]);
        let s = resolve_scale(&env, || Some(1.75), || Some((1.0, 192.0 * 1024.0)), || Some(1.5));
        assert_eq!(s, 1.75);
    }

    #[test]
    fn env_order_is_gpui_then_nfua_factor_then_nfua_scale() {
        let all = env_of(&[
            ("GPUI_X11_SCALE_FACTOR", "1.5"),
            ("NFUA_SCALE_FACTOR", "2"),
            ("NFUA_SCALE", "1.25"),
        ]);
        let json_unused = || -> Option<f32> { panic!("scale.json must not be read when env is set") };
        assert_eq!(resolve_scale(&all, json_unused, || None, || None), 1.5);
        let two = env_of(&[("NFUA_SCALE_FACTOR", "2"), ("NFUA_SCALE", "1.25")]);
        assert_eq!(resolve_scale(&two, || Some(1.0), || None, || None), 2.0);
        let one = env_of(&[("NFUA_SCALE", "1.25")]);
        assert_eq!(resolve_scale(&one, || Some(2.0), || None, || None), 1.25);
        // Garbage env values fall through to the next source.
        let bad = env_of(&[("GPUI_X11_SCALE_FACTOR", "abc"), ("NFUA_SCALE_FACTOR", "0")]);
        assert_eq!(resolve_scale(&bad, || Some(1.75), || None, || None), 1.75);
    }

    #[test]
    fn without_scale_json_xft_then_resource_manager_then_toolkits() {
        let none = env_of(&[]);
        // XSETTINGS 120 DPI (in 1024ths) -> 1.25x.
        assert_eq!(resolve_scale(&none, || None, || Some((1.0, 122880.0)), || None), 1.25);
        // Window scaling factor 2 with plain 96 DPI is a real 2x, not a stale default.
        assert_eq!(resolve_scale(&none, || None, || Some((2.0, 98304.0)), || None), 2.0);
        // Stale XSETTINGS 96 falls through to RESOURCE_MANAGER 144 DPI.
        assert_eq!(resolve_scale(&none, || None, || XSETTINGS_96, || Some(1.5)), 1.5);
        // Everything X says is default -> GDK, then QT.
        let gdk = env_of(&[("GDK_SCALE", "2"), ("QT_SCALE_FACTOR", "1.5")]);
        assert_eq!(resolve_scale(&gdk, || None, || XSETTINGS_96, || None), 2.0);
        let gdk_one = env_of(&[("GDK_SCALE", "1"), ("QT_SCREEN_SCALE_FACTORS", "HDMI-0=1.75")]);
        assert_eq!(resolve_scale(&gdk_one, || None, || XSETTINGS_96, || None), 1.75);
        let qt = env_of(&[("QT_SCALE_FACTOR", "1.5")]);
        assert_eq!(resolve_scale(&qt, || None, || None, || None), 1.5);
        assert_eq!(resolve_scale(&none, || None, || XSETTINGS_96, || None), 1.0);
    }

    #[test]
    fn scale_json_is_read_from_xdg_config_home() {
        let _g = crate::theme::lock_theme_env_for_test();
        let dir = std::env::temp_dir().join(format!("nfua-scale-json-{}", std::process::id()));
        let shell = dir.join("nfua").join("shell");
        std::fs::create_dir_all(&shell).unwrap();
        std::fs::write(shell.join("scale.json"), br#"{"scale": 2.0}"#).unwrap();
        let prev = std::env::var_os("XDG_CONFIG_HOME");
        // Test-only env mutation, serialised by the crate's shared env lock.
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        let got = read_shell_scale_json();
        match prev {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, Some(2.0));
    }

    #[test]
    fn scale_json_rejects_out_of_range_and_accepts_strings() {
        let dir = std::env::temp_dir().join(format!("nfua-scale-json-range-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("scale.json");
        std::fs::write(&p, br#"{"scale": 9}"#).unwrap();
        assert_eq!(read_scale_json_at(&p), None);
        // Absurd values are ignored, never clamped to 400 %: with nothing else set that is 100 %.
        std::fs::write(&p, br#"{"scale": 99.0}"#).unwrap();
        assert_eq!(read_scale_json_at(&p), None);
        let none = |_: &str| -> Option<String> { None };
        assert_eq!(resolve_scale(&none, || read_scale_json_at(&p), || None, || None), 1.0);
        std::fs::write(&p, br#"{"scale": "1.5"}"#).unwrap();
        assert_eq!(read_scale_json_at(&p), Some(1.5));
        std::fs::write(&p, b"not json").unwrap();
        assert_eq!(read_scale_json_at(&p), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_draw_nfua_logo_3x3_never_overflows_and_uses_sharp_corners() {
        let sentinel = (11, 22, 33);
        let px = |surf: &ShmSurface, x: i32, y: i32| -> (u8, u8, u8) {
            let idx = ((y as usize) * (surf.width() as usize) + (x as usize)) * 4;
            let buf = surf.pixels();
            (buf[idx + 2], buf[idx + 1], buf[idx])
        };

        for size_px in [18, 22, 28, 48] {
            let mut surf = ShmSurface::new_offscreen(100, 100);
            surf.clear(sentinel);
            let ox = 20;
            let oy = 20;
            surf.draw_nfua_logo_3x3(ox, oy, size_px);

            let mut blue_count = 0usize;
            let mut yellow_count = 0usize;
            for py in 0..100 {
                for px_i in 0..100 {
                    let c = px(&surf, px_i, py);
                    let inside = px_i >= ox
                        && px_i < ox + size_px
                        && py >= oy
                        && py < oy + size_px;
                    if !inside {
                        assert_eq!(
                            c, sentinel,
                            "logo size={size_px} overflowed at ({px_i},{py})"
                        );
                    } else if c == NFUA_LOGO_BLUE {
                        blue_count += 1;
                    } else if c == NFUA_LOGO_YELLOW {
                        yellow_count += 1;
                    } else {
                        assert_eq!(
                            c, sentinel,
                            "logo size={size_px} has anti-aliased/unexpected pixel {c:?} at ({px_i},{py})"
                        );
                    }
                }
            }
            // Exact 8:1 outer-blue to center-yellow area ratio proves strict 90-degree sharp squares
            assert!(yellow_count > 0, "size={size_px} missing center yellow square");
            assert_eq!(
                blue_count,
                yellow_count * 8,
                "size={size_px} expected 8x blue area vs yellow"
            );
        }
    }

    #[test]
    fn test_shm_present_sync_60_frames_zero_corruption() {
        use std::path::Path;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let mut xvfb = None;
        let mut disp = String::new();
        for d in 160..195 {
            if !Path::new(&format!("/tmp/.X{d}-lock")).exists()
                && !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
            {
                if let Ok(mut ch) = Command::new("Xvfb")
                    .args([&format!(":{d}"), "-screen", "0", "800x600x24", "-noreset"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    let dl = Instant::now() + Duration::from_secs(3);
                    let mut ok = false;
                    while Instant::now() < dl {
                        if Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                            ok = true;
                            break;
                        }
                        if ch.try_wait().ok().flatten().is_some() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    if ok {
                        disp = format!(":{d}");
                        xvfb = Some(ch);
                        break;
                    }
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
            }
        }
        let Some(mut ch) = xvfb else {
            return;
        };

        let res = std::panic::catch_unwind(|| {
            let (conn, screen_num) = RustConnection::connect(Some(&disp)).unwrap();
            let depth = conn.setup().roots[screen_num].root_depth;
            let (win, gc) = create_popup_window(
                &conn,
                screen_num,
                0,
                0,
                320,
                240,
                EventMask::EXPOSURE,
            )
            .unwrap();
            let attrs = conn.get_window_attributes(win).unwrap().reply().unwrap();
            assert!(attrs.override_redirect);
            assert!(attrs.save_under);
            conn.map_window(win).unwrap();
            conn.sync().unwrap();

            let mut surf = ShmSurface::new(&conn);
            surf.ensure_size(&conn, 320, 240);
            for frame in 0u8..60 {
                // Deliberately flash white first then overwrite with target color:
                // if present() raced with next frame's clear(), Xorg would read white!
                surf.clear((255, 255, 255));
                let target = (20 + frame, 80, 180 - frame);
                surf.fill_rect(0, 0, 320, 240, target);
                surf.present(&conn, win, gc, depth).unwrap();
            }
            // Immediately mutate SHM after last present() and verify the window STILL holds frame 59!
            surf.clear((255, 255, 255));
            let img = conn
                .get_image(ImageFormat::Z_PIXMAP, win, 160, 120, 1, 1, !0u32)
                .unwrap()
                .reply()
                .unwrap();
            let (b, g, r) = (img.data[0], img.data[1], img.data[2]);
            assert_eq!(
                (r, g, b),
                (20 + 59, 80, 180 - 59),
                "SHM present raced with subsequent clear()!"
            );

            // Verify single-buffered present_rect auto-marks pending_sync and sync_if_pending clears it.
            surf.clear((12, 99, 210));
            surf.present_rect(&conn, win, gc, depth, 10, 10, 64, 64)
                .unwrap();
            if surf.uses_shm() {
                assert!(surf.needs_sync());
                assert!(surf.sync_if_pending(&conn).unwrap());
                assert!(!surf.needs_sync());
                assert!(!surf.sync_if_pending(&conn).unwrap());
            }

            // Verify enable_double_buffer() works cleanly on an already-allocated surface.
            surf.enable_double_buffer(&conn);
            assert!(surf.is_double_buffered());
            assert!(surf.is_allocated());

            // Verify ping-pong double-buffered mode: mutating the swapped backbuffer right after
            // present()+swap_buffers() without any post-present conn.sync() never tears frame 59!
            let mut dbl = ShmSurface::new_double_buffered(&conn);
            dbl.ensure_size(&conn, 320, 240);
            for frame in 0u8..60 {
                dbl.sync_before_draw(&conn).unwrap();
                dbl.clear((255, 255, 255));
                let target = (40 + frame, 110, 200 - frame);
                dbl.fill_rect(0, 0, 320, 240, target);
                dbl.present(&conn, win, gc, depth).unwrap();
                if dbl.uses_shm() {
                    assert!(dbl.needs_sync());
                }
                dbl.swap_buffers();
            }
            // Expose repair via present_rect right after swap_buffers() reads the front buffer
            // (Frame 59), not the stale previous backbuffer!
            dbl.present_rect(&conn, win, gc, depth, 0, 0, 320, 240)
                .unwrap();
            let _ = conn.flush();
            // Mutate the newly active backbuffer immediately with zero sync: front buffer is intact!
            dbl.clear((255, 255, 255));
            let img2 = conn
                .get_image(ImageFormat::Z_PIXMAP, win, 160, 120, 1, 1, !0u32)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!(
                (img2.data[2], img2.data[1], img2.data[0]),
                (40 + 59, 110, 200 - 59),
                "Double-buffered ping-pong SHM raced with backbuffer clear!"
            );
            dbl.sync_if_pending(&conn).unwrap();
            assert!(!dbl.needs_sync());
            dbl.release(&conn);
            surf.release(&conn);
        });

        unsafe {
            libc::kill(ch.id() as libc::pid_t, libc::SIGTERM);
        }
        let _ = ch.wait();
        if let Err(e) = res {
            std::panic::resume_unwind(e);
        }
    }

    #[test]
    fn test_popup_window_aux_enables_save_under_and_override_redirect() {
        let mask = EventMask::EXPOSURE | EventMask::POINTER_MOTION | EventMask::BUTTON_PRESS;
        let aux = popup_window_aux(mask);
        assert_eq!(aux.override_redirect, Some(1));
        assert_eq!(aux.save_under, Some(1));
        assert_eq!(aux.background_pixmap, Some(BackPixmap::NONE.into()));
        assert_eq!(aux.bit_gravity, Some(Gravity::NORTH_WEST));
        assert_eq!(aux.event_mask, Some(mask));
    }

    #[test]
    fn test_shm_surface_double_buffer_offscreen_swap_and_isolation() {
        let mut surf = ShmSurface::new_offscreen(16, 16);
        assert!(!surf.is_double_buffered());
        assert!(!surf.uses_shm());
        assert!(surf.is_allocated());
        assert_eq!(surf.active_buffer_index(), 0);
        assert_eq!(surf.front_buffer_index(), 0);
        assert!(!surf.needs_sync());

        // Single-buffered swap_buffers is a safe no-op.
        surf.clear((10, 20, 30));
        surf.swap_buffers();
        assert_eq!(surf.active_buffer_index(), 0);
        assert_eq!(&surf.pixels()[0..4], &[30, 20, 10, 255]);

        // Enabling double buffering allocates the second buffer cleanly without altering slot 0.
        surf.enable_double_buffer_offscreen();
        assert!(surf.is_double_buffered());
        assert!(surf.is_allocated());
        assert_eq!(surf.active_buffer_index(), 0);
        assert_eq!(&surf.pixels()[0..4], &[30, 20, 10, 255]);

        // Idempotent re-enable keeps both buffers intact.
        surf.enable_double_buffer_offscreen();
        assert_eq!(&surf.pixels()[0..4], &[30, 20, 10, 255]);

        // Swap to buffer 1 and paint a distinct color; buffer 0 must remain untouched.
        surf.swap_buffers();
        assert_eq!(surf.active_buffer_index(), 1);
        surf.clear((99, 88, 77));
        assert_eq!(&surf.pixels()[0..4], &[77, 88, 99, 255]);

        surf.swap_buffers();
        assert_eq!(surf.active_buffer_index(), 0);
        assert_eq!(&surf.pixels()[0..4], &[30, 20, 10, 255]);

        // Constructor directly in double-buffered offscreen mode also allocates both slots cleanly.
        let mut dbl = ShmSurface::new_double_buffered_offscreen(8, 8);
        assert!(dbl.is_double_buffered());
        assert!(dbl.is_allocated());
        dbl.clear((1, 2, 3));
        dbl.swap_buffers();
        assert_eq!(&dbl.pixels()[0..4], &[0, 0, 0, 0]);
        dbl.clear((4, 5, 6));
        dbl.swap_buffers();
        assert_eq!(&dbl.pixels()[0..4], &[3, 2, 1, 255]);
    }

    #[test]
    fn test_shm_surface_pending_sync_and_expose_slot_state_transitions() {
        let mut surf = ShmSurface::new_double_buffered_offscreen(32, 32);
        assert!(!surf.needs_sync());
        assert!(!surf.needs_draw_sync());
        assert_eq!(surf.rect_source_slot_index(), 0);

        // Simulate Frame 0 draw -> present on slot 0 -> swap to slot 1.
        surf.clear((12, 34, 56));
        assert_eq!(surf.rect_source_slot_index(), 0);
        surf.slots[0].pending_sync.store(true, Ordering::Release);
        surf.front_idx.set(0);
        surf.back_dirty.set(false);
        assert!(surf.needs_sync());
        assert!(surf.needs_draw_sync());

        surf.swap_buffers();
        assert_eq!(surf.active_buffer_index(), 1);
        assert_eq!(surf.front_buffer_index(), 0);
        // After swap before drawing, Expose repairs MUST read from front buffer (slot 0), not stale slot 1!
        assert_eq!(surf.rect_source_slot_index(), 0);
        // Active draw buffer (slot 1) is idle, so sync_before_draw skips stalling even while slot 0 is pending!
        assert!(surf.needs_sync());
        assert!(!surf.needs_draw_sync());

        // Simulate Frame 1 drawing into slot 1: dirty-rect present_rect now reads slot 1!
        surf.fill_rect(0, 0, 10, 10, (70, 80, 90));
        assert_eq!(surf.rect_source_slot_index(), 1);
        surf.slots[1].pending_sync.store(true, Ordering::Release);
        surf.front_idx.set(1);
        surf.back_dirty.set(false);

        // Swap back to slot 0: now BOTH needs_sync() and needs_draw_sync() are true (slot 0 was pending!).
        surf.swap_buffers();
        assert_eq!(surf.active_buffer_index(), 0);
        assert_eq!(surf.rect_source_slot_index(), 1);
        assert!(surf.needs_sync());
        assert!(surf.needs_draw_sync());

        // Sync barrier clears both slots cleanly.
        surf.clear_all_pending_sync();
        assert!(!surf.needs_sync());
        assert!(!surf.needs_draw_sync());
    }

    #[test]
    fn test_shm_surface_unrendered_flag_lifecycle_offscreen() {
        let mut surf = ShmSurface::new_offscreen(16, 16);
        assert!(surf.is_unrendered());

        surf.clear((10, 20, 30));
        assert!(!surf.is_unrendered());

        let mut surf_px = ShmSurface::new_offscreen(16, 16);
        assert!(surf_px.is_unrendered());
        surf_px.pixels_mut()[0..4].copy_from_slice(&[1, 2, 3, 255]);
        assert!(!surf_px.is_unrendered());

        let mut surf_rect = ShmSurface::new_offscreen(16, 16);
        assert!(surf_rect.is_unrendered());
        surf_rect.fill_rect(0, 0, 4, 4, (50, 60, 70));
        assert!(!surf_rect.is_unrendered());

        // Double-buffered slots track unrendered independently until each slot is painted.
        let mut dbl = ShmSurface::new_double_buffered_offscreen(16, 16);
        assert!(dbl.is_unrendered());
        dbl.clear((1, 2, 3));
        assert!(!dbl.is_unrendered());
        dbl.swap_buffers();
        assert!(dbl.is_unrendered());
        dbl.fill_rect(0, 0, 2, 2, (4, 5, 6));
        assert!(!dbl.is_unrendered());
        dbl.swap_buffers();
        assert!(!dbl.is_unrendered());
    }

    #[test]
    fn test_shm_surface_unrendered_resize_skips_black_blit() {
        use std::path::Path;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let mut xvfb = None;
        let mut disp = String::new();
        for d in 200..240 {
            if !Path::new(&format!("/tmp/.X{d}-lock")).exists()
                && !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
            {
                if let Ok(mut ch) = Command::new("Xvfb")
                    .args([&format!(":{d}"), "-screen", "0", "800x600x24", "-noreset"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    let dl = Instant::now() + Duration::from_secs(3);
                    let mut ok = false;
                    while Instant::now() < dl {
                        if Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                            ok = true;
                            break;
                        }
                        if ch.try_wait().ok().flatten().is_some() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    if ok {
                        disp = format!(":{d}");
                        xvfb = Some(ch);
                        break;
                    }
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
            }
        }
        let Some(mut ch) = xvfb else {
            return;
        };

        let res = std::panic::catch_unwind(|| {
            let (conn, screen_num) = RustConnection::connect(Some(&disp)).unwrap();
            let depth = conn.setup().roots[screen_num].root_depth;
            let (win, gc) = create_popup_window(
                &conn,
                screen_num,
                0,
                0,
                240,
                180,
                EventMask::EXPOSURE,
            )
            .unwrap();
            conn.map_window(win).unwrap();
            conn.sync().unwrap();

            // 1. ensure_size marks a freshly allocated surface as unrendered.
            let mut surf = ShmSurface::new(&conn);
            surf.ensure_size(&conn, 160, 120);
            assert!(surf.is_unrendered());

            // 2. clear() marks it rendered, and present() blits the color normally.
            surf.clear((123, 45, 67));
            assert!(!surf.is_unrendered());
            surf.present(&conn, win, gc, depth).unwrap();
            let img = conn
                .get_image(ImageFormat::Z_PIXMAP, win, 40, 40, 1, 1, !0u32)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!((img.data[2], img.data[1], img.data[0]), (123, 45, 67));

            // 3. ensure_size with the SAME (w, h) preserves rendered state.
            surf.ensure_size(&conn, 160, 120);
            assert!(!surf.is_unrendered());

            // 4. ensure_size with a NEW (w, h) marks it unrendered and prevents Expose present()
            //    from blitting a zeroed black frame before the next paint!
            surf.ensure_size(&conn, 200, 150);
            assert!(surf.is_unrendered());
            surf.present(&conn, win, gc, depth).unwrap();
            surf.present_rect(&conn, win, gc, depth, 0, 0, 200, 150)
                .unwrap();
            conn.sync().unwrap();
            let img_after = conn
                .get_image(ImageFormat::Z_PIXMAP, win, 40, 40, 1, 1, !0u32)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!(
                (img_after.data[2], img_after.data[1], img_after.data[0]),
                (123, 45, 67),
                "present() after resize blitted an unrendered black frame!"
            );

            // 5. pixels_mut() and fill_rect() clear unrendered and re-enable blitting.
            surf.pixels_mut()[0..4].copy_from_slice(&[1, 2, 3, 255]);
            assert!(!surf.is_unrendered());
            surf.ensure_size(&conn, 220, 160);
            assert!(surf.is_unrendered());
            surf.fill_rect(0, 0, 220, 160, (11, 22, 33));
            assert!(!surf.is_unrendered());
            surf.present(&conn, win, gc, depth).unwrap();
            let img_repainted = conn
                .get_image(ImageFormat::Z_PIXMAP, win, 40, 40, 1, 1, !0u32)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!(
                (img_repainted.data[2], img_repainted.data[1], img_repainted.data[0]),
                (11, 22, 33)
            );

            // 6. Double-buffered present_and_swap skips unrendered buffer without swapping or blitting black.
            let mut dbl = ShmSurface::new_double_buffered(&conn);
            dbl.ensure_size(&conn, 200, 150);
            assert!(dbl.is_unrendered());
            dbl.present_and_swap(&conn, win, gc, depth).unwrap();
            assert_eq!(dbl.active_buffer_index(), 0);
            assert!(dbl.is_unrendered());
            conn.sync().unwrap();
            let img_dbl_skip = conn
                .get_image(ImageFormat::Z_PIXMAP, win, 40, 40, 1, 1, !0u32)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!(
                (img_dbl_skip.data[2], img_dbl_skip.data[1], img_dbl_skip.data[0]),
                (11, 22, 33),
                "present_and_swap() blitted an unrendered black frame!"
            );
            dbl.clear((90, 100, 110));
            assert!(!dbl.is_unrendered());
            dbl.present_and_swap(&conn, win, gc, depth).unwrap();
            assert_eq!(dbl.active_buffer_index(), 1);
            assert!(dbl.is_unrendered());
            dbl.sync_if_pending(&conn).unwrap();
            let img_dbl_drawn = conn
                .get_image(ImageFormat::Z_PIXMAP, win, 40, 40, 1, 1, !0u32)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!(
                (img_dbl_drawn.data[2], img_dbl_drawn.data[1], img_dbl_drawn.data[0]),
                (90, 100, 110)
            );

            dbl.release(&conn);
            surf.release(&conn);
        });

        unsafe {
            libc::kill(ch.id() as libc::pid_t, libc::SIGTERM);
        }
        let _ = ch.wait();
        if let Err(e) = res {
            std::panic::resume_unwind(e);
        }
    }
}
