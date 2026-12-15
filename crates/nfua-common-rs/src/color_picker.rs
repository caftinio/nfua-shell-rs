//! Interactive Pure-Rust HSV + Rainbow Hue + RGB + `#rrggbb` Hex Color Picker dialog.
//!
//! Shared across NFUA OS Settings and Personalization (`Background -> Solid Color -> Custom color...`,
//! `Colors -> Accent / Window frames / Taskbar -> Custom color...`, etc.).
//!
//! Features:
//! - Interactive 2D Saturation × Value (HSV) palette square with clamped off-bounds drag
//! - Interactive full-spectrum 0°..360° vertical Rainbow Hue slider bar (+ wheel nudging)
//! - Live side-by-side `Current` vs `New` preview swatch (clicking `Current` reverts)
//! - Two-way live-synced `#rrggbb` Hex input (typing/pasting immediately updates HSV + RGB + swatch)
//! - Interactive `R`, `G`, `B` (0..255) gradient mini-sliders + editable numeric inputs
//! - Full `100/125/150/175/200%` edge-snapped HiDPI, Light + Dark themes, Classic 90° + Modern Soft
//! - Zero idle wakeups (`poll(..., -1)`) and zero external dependencies.

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::clipboard::ClipboardManager;
use crate::i18n::{self, MsgKey};
use crate::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use crate::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_TAB, XK_UP,
};
use crate::text::{FontRole, TextEngine};
use crate::theme;
use crate::window_geom;
use crate::xcursor::{CursorKind, CursorManager};

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_KP_HOME: u32 = 0xff95;
const XK_KP_LEFT: u32 = 0xff96;
const XK_KP_UP: u32 = 0xff97;
const XK_KP_RIGHT: u32 = 0xff98;
const XK_KP_DOWN: u32 = 0xff99;
const XK_KP_END: u32 = 0xff9c;
const XK_KP_DELETE: u32 = 0xff9f;

/// Logical dialog width in 100%-scale pixels.
pub const DIALOG_LOGICAL_W: i32 = 500;
/// Logical dialog height in 100%-scale pixels.
pub const DIALOG_LOGICAL_H: i32 = 336;

/// Axis-aligned rectangle in physical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PickerRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl PickerRect {
    #[inline]
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[inline]
fn edge(logical: i32, scale: f32) -> i32 {
    (logical as f32 * scale).round() as i32
}

#[inline]
fn snap_rect(lx: i32, ly: i32, lw: i32, lh: i32, scale: f32) -> PickerRect {
    let x0 = edge(lx, scale);
    let y0 = edge(ly, scale);
    let x1 = edge(lx + lw, scale);
    let y1 = edge(ly + lh, scale);
    PickerRect::new(x0, y0, (x1 - x0).max(1), (y1 - y0).max(1))
}

#[inline]
fn tok_radius(tok: &ModernTokens, logical_r: i32, w: i32, h: i32, scale: f32) -> i32 {
    if tok.r_card == 0 && tok.r_pill == 0 {
        0
    } else {
        ModernTokens::radius_px(logical_r, w, h, scale)
    }
}

// ---------------------------------------------------------------------------
// Pure HSV <-> RGB <-> Hex Math
// ---------------------------------------------------------------------------

/// Convert HSV (`h` in `0.0..=360.0`, `s` in `0.0..=1.0`, `v` in `0.0..=1.0`) to 8-bit RGB.
pub fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let h = if h.is_finite() {
        let m = h.rem_euclid(360.0);
        if m >= 360.0 { 0.0 } else { m }
    } else {
        0.0
    };
    let s = if s.is_finite() { s.clamp(0.0, 1.0) } else { 0.0 };
    let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };

    let c = v * s;
    let sector = h / 60.0;
    let x = c * (1.0 - ((sector % 2.0) - 1.0).abs());
    let m = v - c;

    let (r1, g1, b1) = if sector < 1.0 {
        (c, x, 0.0)
    } else if sector < 2.0 {
        (x, c, 0.0)
    } else if sector < 3.0 {
        (0.0, c, x)
    } else if sector < 4.0 {
        (0.0, x, c)
    } else if sector < 5.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };

    let to_u8 = |f: f32| ((f + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    (to_u8(r1), to_u8(g1), to_u8(b1))
}

/// Convert 8-bit RGB to HSV (`h` in `0.0..360.0`, `s` in `0.0..=1.0`, `v` in `0.0..=1.0`).
pub fn rgb_to_hsv(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;

    let h = if delta <= 1e-6 {
        0.0
    } else if (max - rf).abs() <= 1e-6 {
        60.0 * (((gf - bf) / delta).rem_euclid(6.0))
    } else if (max - gf).abs() <= 1e-6 {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };

    let s = if max <= 1e-6 { 0.0 } else { delta / max };
    let v = max;
    (h.rem_euclid(360.0), s.clamp(0.0, 1.0), v.clamp(0.0, 1.0))
}

/// Format an 8-bit RGB tuple as lowercase `#rrggbb`.
pub fn rgb_to_hex(r: u8, g: u8, b: u8) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Parse `#rrggbb` or `rrggbb` (case-insensitive, trimmed) into `(r, g, b)`.
pub fn parse_hex_rgb(s: &str) -> Option<(u8, u8, u8)> {
    let t = s.trim();
    let hex = t.strip_prefix('#').unwrap_or(t);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some((r, g, b))
}

// ---------------------------------------------------------------------------
// Interactive State & Text Field Selection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerField {
    Hex,
    R,
    G,
    B,
}

impl PickerField {
    fn next(self) -> Self {
        match self {
            Self::Hex => Self::R,
            Self::R => Self::G,
            Self::G => Self::B,
            Self::B => Self::Hex,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Hex => Self::B,
            Self::R => Self::Hex,
            Self::G => Self::R,
            Self::B => Self::G,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragTarget {
    None,
    SvSquare,
    HueBar,
    RgbSlider(usize),
    TextSelect(PickerField),
}

#[derive(Debug, Clone)]
struct FieldSelection {
    cursor: usize,
    anchor: usize,
    last_click_at: Option<Instant>,
    last_click_ci: usize,
}

impl FieldSelection {
    fn at_end(text: &str) -> Self {
        let len = text.chars().count();
        Self {
            cursor: len,
            anchor: len,
            last_click_at: None,
            last_click_ci: 0,
        }
    }

    fn clamp(&mut self, text: &str) {
        let len = text.chars().count();
        self.cursor = self.cursor.min(len);
        self.anchor = self.anchor.min(len);
    }

    fn has_selection(&self, text: &str) -> bool {
        let len = text.chars().count();
        self.cursor.min(len) != self.anchor.min(len)
    }

    fn range(&self, text: &str) -> (usize, usize) {
        let len = text.chars().count();
        let a = self.anchor.min(len);
        let c = self.cursor.min(len);
        (a.min(c), a.max(c))
    }

    fn select_all(&mut self, text: &str) {
        self.anchor = 0;
        self.cursor = text.chars().count();
    }

    fn selected_text<'a>(&self, text: &'a str) -> &'a str {
        let (a, b) = self.range(text);
        if a == b {
            return "";
        }
        let ba = byte_idx(text, a);
        let bb = byte_idx(text, b);
        &text[ba..bb]
    }

    fn delete_selection(&mut self, text: &mut String, min_keep: usize) -> bool {
        let (a, b) = self.range(text);
        let a = a.max(min_keep);
        if a >= b {
            self.anchor = self.cursor;
            return false;
        }
        let ba = byte_idx(text, a);
        let bb = byte_idx(text, b);
        text.replace_range(ba..bb, "");
        self.cursor = a;
        self.anchor = a;
        true
    }

    fn click_at(&mut self, text: &str, ci: usize, shift: bool, now: Instant) {
        let len = text.chars().count();
        let ci = ci.min(len);
        let is_double = self
            .last_click_at
            .is_some_and(|t| now.duration_since(t) <= Duration::from_millis(400))
            && self.last_click_ci.abs_diff(ci) <= 1;
        self.last_click_at = Some(now);
        self.last_click_ci = ci;
        if is_double && !shift {
            self.select_all(text);
            return;
        }
        self.cursor = ci;
        if !shift {
            self.anchor = ci;
        }
    }

    fn drag_to(&mut self, text: &str, ci: usize) {
        self.cursor = ci.min(text.chars().count());
    }

    fn move_left(&mut self, text: &str, shift: bool) {
        self.clamp(text);
        if !shift && self.has_selection(text) {
            let (a, _) = self.range(text);
            self.cursor = a;
            self.anchor = a;
            return;
        }
        if self.cursor > 0 {
            self.cursor -= 1;
        }
        if !shift {
            self.anchor = self.cursor;
        }
    }

    fn move_right(&mut self, text: &str, shift: bool) {
        self.clamp(text);
        let len = text.chars().count();
        if !shift && self.has_selection(text) {
            let (_, b) = self.range(text);
            self.cursor = b;
            self.anchor = b;
            return;
        }
        if self.cursor < len {
            self.cursor += 1;
        }
        if !shift {
            self.anchor = self.cursor;
        }
    }

    fn move_home(&mut self, shift: bool) {
        self.cursor = 0;
        if !shift {
            self.anchor = 0;
        }
    }

    fn move_end(&mut self, text: &str, shift: bool) {
        self.cursor = text.chars().count();
        if !shift {
            self.anchor = self.cursor;
        }
    }

    fn backspace(&mut self, text: &mut String, min_keep: usize) -> bool {
        if self.has_selection(text) {
            return self.delete_selection(text, min_keep);
        }
        self.clamp(text);
        if self.cursor <= min_keep {
            return false;
        }
        let target = self.cursor - 1;
        let ba = byte_idx(text, target);
        let bb = byte_idx(text, self.cursor);
        text.replace_range(ba..bb, "");
        self.cursor = target;
        self.anchor = target;
        true
    }

    fn delete_forward(&mut self, text: &mut String, min_keep: usize) -> bool {
        if self.has_selection(text) {
            return self.delete_selection(text, min_keep);
        }
        self.clamp(text);
        let len = text.chars().count();
        if self.cursor < min_keep || self.cursor >= len {
            return false;
        }
        let ba = byte_idx(text, self.cursor);
        let bb = byte_idx(text, self.cursor + 1);
        text.replace_range(ba..bb, "");
        self.anchor = self.cursor;
        true
    }

    fn insert_chars(&mut self, text: &mut String, ins: &str, max_len: usize, min_keep: usize) -> bool {
        let mut changed = false;
        if self.has_selection(text) {
            changed |= self.delete_selection(text, min_keep);
        }
        self.clamp(text);
        if self.cursor < min_keep {
            self.cursor = min_keep.min(text.chars().count());
            self.anchor = self.cursor;
        }
        let cur_len = text.chars().count();
        let avail = max_len.saturating_sub(cur_len);
        if avail == 0 || ins.is_empty() {
            return changed;
        }
        let to_insert: String = ins.chars().take(avail).collect();
        if to_insert.is_empty() {
            return changed;
        }
        let added = to_insert.chars().count();
        let b = byte_idx(text, self.cursor);
        text.insert_str(b, &to_insert);
        self.cursor += added;
        self.anchor = self.cursor;
        true
    }
}

#[inline]
fn byte_idx(s: &str, char_i: usize) -> usize {
    s.char_indices()
        .nth(char_i)
        .map_or(s.len(), |(b, _)| b)
}

/// Complete interactive state of the NFUA OS Color Picker dialog.
#[derive(Debug, Clone)]
pub struct ColorPickerState {
    pub initial_rgb: (u8, u8, u8),
    /// Current HSV `(hue 0..360, sat 0..=1, val 0..=1)`.
    pub hsv: (f32, f32, f32),
    /// Current 8-bit RGB.
    pub rgb: (u8, u8, u8),
    pub hex_input: String,
    pub hex_valid: bool,
    pub r_input: String,
    pub g_input: String,
    pub b_input: String,
    pub focus: PickerField,
    sel: FieldSelection,
    pub drag: DragTarget,
    pub hover_btn: u8,
    pub pressed_btn: u8,
    pub hover_revert: bool,
}

impl ColorPickerState {
    pub fn new(initial_hex: &str) -> Self {
        let rgb = parse_hex_rgb(initial_hex).unwrap_or((0x00, 0x78, 0xd7));
        let hsv = rgb_to_hsv(rgb.0, rgb.1, rgb.2);
        let hex_input = rgb_to_hex(rgb.0, rgb.1, rgb.2);
        let sel = FieldSelection::at_end(&hex_input);
        Self {
            initial_rgb: rgb,
            hsv,
            rgb,
            hex_input,
            hex_valid: true,
            r_input: rgb.0.to_string(),
            g_input: rgb.1.to_string(),
            b_input: rgb.2.to_string(),
            focus: PickerField::Hex,
            sel,
            drag: DragTarget::None,
            hover_btn: 0,
            pressed_btn: 0,
            hover_revert: false,
        }
    }

    /// Return normalized `#rrggbb` when valid (OK enabled), or `None` when the user is mid-edit on invalid Hex.
    pub fn valid_hex(&self) -> Option<String> {
        if self.hex_valid {
            Some(rgb_to_hex(self.rgb.0, self.rgb.1, self.rgb.2))
        } else {
            None
        }
    }

    fn sync_text_from_rgb(&mut self) {
        self.hex_input = rgb_to_hex(self.rgb.0, self.rgb.1, self.rgb.2);
        self.hex_valid = true;
        self.r_input = self.rgb.0.to_string();
        self.g_input = self.rgb.1.to_string();
        self.b_input = self.rgb.2.to_string();
        let active_len = self.focused_str().chars().count();
        self.sel.cursor = active_len;
        self.sel.anchor = active_len;
    }

    /// Set saturation & value from pointer coordinates inside (or clamped outside) `sv_rect`.
    pub fn set_sv_from_point(&mut self, sv_rect: PickerRect, mx: i32, my: i32) {
        let denom_x = (sv_rect.w - 1).max(1) as f32;
        let denom_y = (sv_rect.h - 1).max(1) as f32;
        let s = ((mx - sv_rect.x) as f32 / denom_x).clamp(0.0, 1.0);
        let v = (1.0 - (my - sv_rect.y) as f32 / denom_y).clamp(0.0, 1.0);
        self.hsv.1 = s;
        self.hsv.2 = v;
        self.rgb = hsv_to_rgb(self.hsv.0, self.hsv.1, self.hsv.2);
        self.sync_text_from_rgb();
    }

    /// Set hue (`0..360`) from pointer Y coordinate inside (or clamped outside) `hue_rect`.
    pub fn set_hue_from_y(&mut self, hue_rect: PickerRect, my: i32) {
        let denom_y = (hue_rect.h - 1).max(1) as f32;
        let frac = ((my - hue_rect.y) as f32 / denom_y).clamp(0.0, 1.0);
        self.hsv.0 = (frac * 360.0).min(359.999);
        self.rgb = hsv_to_rgb(self.hsv.0, self.hsv.1, self.hsv.2);
        self.sync_text_from_rgb();
    }

    /// Nudge hue by `delta_deg` degrees (wraps cleanly around `0..360`).
    pub fn nudge_hue(&mut self, delta_deg: f32) {
        self.hsv.0 = (self.hsv.0 + delta_deg).rem_euclid(360.0);
        self.rgb = hsv_to_rgb(self.hsv.0, self.hsv.1, self.hsv.2);
        self.sync_text_from_rgb();
    }

    /// Set RGB channel (`0=R, 1=G, 2=B`) from pointer X inside (or clamped outside) `slider_rect`.
    pub fn set_rgb_channel_from_x(&mut self, ch: usize, slider_rect: PickerRect, mx: i32) {
        let denom_x = (slider_rect.w - 1).max(1) as f32;
        let frac = ((mx - slider_rect.x) as f32 / denom_x).clamp(0.0, 1.0);
        let val = (frac * 255.0).round() as u8;
        self.set_rgb_channel(ch, val, true);
    }

    /// Update one RGB channel (`0=R, 1=G, 2=B`) and sync HSV + Hex (+ optionally channel text).
    pub fn set_rgb_channel(&mut self, ch: usize, val: u8, update_channel_text: bool) {
        match ch {
            0 => self.rgb.0 = val,
            1 => self.rgb.1 = val,
            _ => self.rgb.2 = val,
        }
        self.sync_hsv_from_rgb_preserving_hue();
        self.hex_input = rgb_to_hex(self.rgb.0, self.rgb.1, self.rgb.2);
        self.hex_valid = true;
        if update_channel_text {
            self.r_input = self.rgb.0.to_string();
            self.g_input = self.rgb.1.to_string();
            self.b_input = self.rgb.2.to_string();
            if self.focus == PickerField::Hex {
                let len = self.hex_input.chars().count();
                self.sel.cursor = len;
                self.sel.anchor = len;
            }
        }
    }

    /// Revert to the original color when clicking the `Current` swatch.
    pub fn revert_to_initial(&mut self) {
        self.rgb = self.initial_rgb;
        self.sync_hsv_from_rgb_preserving_hue();
        self.sync_text_from_rgb();
    }

    fn sync_hsv_from_rgb_preserving_hue(&mut self) {
        let (r, g, b) = self.rgb;
        let (h, s, v) = rgb_to_hsv(r, g, b);
        if r == g && g == b {
            // Preserve current hue when moving onto grayscale/black/white.
            self.hsv = (self.hsv.0, 0.0, v);
        } else {
            self.hsv = (h, s, v);
        }
    }

    /// Re-parse `hex_input` and sync RGB, HSV, and R/G/B strings if valid.
    pub fn apply_hex_input(&mut self) {
        if let Some(rgb) = parse_hex_rgb(&self.hex_input) {
            self.rgb = rgb;
            self.sync_hsv_from_rgb_preserving_hue();
            self.r_input = rgb.0.to_string();
            self.g_input = rgb.1.to_string();
            self.b_input = rgb.2.to_string();
            self.hex_valid = true;
        } else {
            self.hex_valid = false;
        }
    }

    /// Re-parse the active R/G/B numeric string (`0..=255`) and sync HSV + Hex.
    pub fn apply_rgb_text_input(&mut self, field: PickerField) {
        let ch = match field {
            PickerField::R => 0,
            PickerField::G => 1,
            PickerField::B => 2,
            PickerField::Hex => return,
        };
        let raw = match ch {
            0 => self.r_input.as_str(),
            1 => self.g_input.as_str(),
            _ => self.b_input.as_str(),
        };
        if raw.is_empty() {
            return;
        }
        if let Ok(parsed) = raw.parse::<u16>() {
            let clamped = parsed.min(255) as u8;
            if parsed > 255 {
                let s = clamped.to_string();
                match ch {
                    0 => self.r_input = s,
                    1 => self.g_input = s,
                    _ => self.b_input = s,
                }
                self.sel.cursor = 3;
                self.sel.anchor = 3;
            }
            self.set_rgb_channel(ch, clamped, false);
        }
    }

    /// Normalize any empty R/G/B text field back to its current numeric value when leaving focus.
    pub fn normalize_rgb_fields(&mut self) {
        if self.r_input.is_empty() {
            self.r_input = self.rgb.0.to_string();
        }
        if self.g_input.is_empty() {
            self.g_input = self.rgb.1.to_string();
        }
        if self.b_input.is_empty() {
            self.b_input = self.rgb.2.to_string();
        }
    }

    fn set_focus(&mut self, next: PickerField, select_all: bool) {
        if self.focus != next {
            self.normalize_rgb_fields();
            self.focus = next;
        }
        let len = self.focused_str().chars().count();
        if select_all {
            self.sel.anchor = 0;
            self.sel.cursor = len;
        } else {
            self.sel.anchor = len;
            self.sel.cursor = len;
        }
    }

    fn focused_str(&self) -> &str {
        match self.focus {
            PickerField::Hex => &self.hex_input,
            PickerField::R => &self.r_input,
            PickerField::G => &self.g_input,
            PickerField::B => &self.b_input,
        }
    }

    fn focused_str_mut(&mut self) -> &mut String {
        match self.focus {
            PickerField::Hex => &mut self.hex_input,
            PickerField::R => &mut self.r_input,
            PickerField::G => &mut self.g_input,
            PickerField::B => &mut self.b_input,
        }
    }

    fn field_str(&self, field: PickerField) -> &str {
        match field {
            PickerField::Hex => &self.hex_input,
            PickerField::R => &self.r_input,
            PickerField::G => &self.g_input,
            PickerField::B => &self.b_input,
        }
    }
}

// ---------------------------------------------------------------------------
// HiDPI Edge-Snapped Layout & Rendering
// ---------------------------------------------------------------------------

/// Edge-snapped physical-pixel hit regions for the Color Picker dialog.
#[derive(Debug, Clone, Copy)]
pub struct PickerLayout {
    pub card_r: PickerRect,
    pub sv_r: PickerRect,
    pub hue_r: PickerRect,
    pub cur_sw_r: PickerRect,
    pub new_sw_r: PickerRect,
    pub hex_r: PickerRect,
    pub rgb_sliders: [PickerRect; 3],
    pub rgb_inputs: [PickerRect; 3],
    pub ok_r: PickerRect,
    pub cancel_r: PickerRect,
    pub footer_y: i32,
}

pub fn compute_layout(w: i32, h: i32, text: &mut TextEngine, scale: f32) -> PickerLayout {
    let pad = edge(14, scale);
    let footer_h = edge(50, scale);
    let footer_y = h - footer_h;

    let card_r = PickerRect::new(pad, pad, (w - pad * 2).max(1), (footer_y - pad * 2).max(1));

    // Left column: 224x224 SV square + 12px gap + 22x224 Hue rainbow bar
    let sv_r = snap_rect(28, 28, 224, 224, scale);
    let hue_r = snap_rect(264, 28, 22, 224, scale);

    // Right column (lx = 302..472, width 170):
    // 1. Split Current | New swatch (y = 46..90)
    let sw_lx = 302;
    let sw_half_w = 85;
    let cur_sw_r = snap_rect(sw_lx, 46, sw_half_w, 44, scale);
    let new_sw_r = snap_rect(sw_lx + sw_half_w, 46, sw_half_w, 44, scale);

    // 2. Hex input box (y = 119..149)
    let hex_r = snap_rect(302, 119, 170, 30, scale);

    // 3. R / G / B rows (y = 160, 192, 224; each height 26, gap 6)
    let mut rgb_sliders = [PickerRect::default(); 3];
    let mut rgb_inputs = [PickerRect::default(); 3];
    for i in 0..3 {
        let ry = 160 + (i as i32) * 32;
        rgb_sliders[i] = snap_rect(326, ry, 88, 26, scale);
        rgb_inputs[i] = snap_rect(420, ry, 52, 26, scale);
    }

    // Footer buttons (OK / Cancel)
    let ok_lbl = i18n::t(MsgKey::Ok);
    let cancel_lbl = i18n::t(MsgKey::Cancel);
    let btn_w = text
        .measure_width(ok_lbl, 11.5, scale, FontRole::UiBold)
        .max(text.measure_width(cancel_lbl, 11.5, scale, FontRole::UiRegular))
        + edge(28, scale);
    let btn_w = btn_w.clamp(edge(88, scale), edge(144, scale));
    let btn_h = edge(30, scale);
    let btn_y = footer_y + (footer_h - btn_h) / 2;
    let cancel_r = PickerRect::new(w - pad - btn_w, btn_y, btn_w, btn_h);
    let ok_r = PickerRect::new(cancel_r.x - edge(8, scale) - btn_w, btn_y, btn_w, btn_h);

    PickerLayout {
        card_r,
        sv_r,
        hue_r,
        cur_sw_r,
        new_sw_r,
        hex_r,
        rgb_sliders,
        rgb_inputs,
        ok_r,
        cancel_r,
        footer_y,
    }
}

/// Deterministic render of the Color Picker dialog into `surf`.
pub fn render_color_picker_into(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &ColorPickerState,
    scale: f32,
    tok: &ModernTokens,
) -> PickerLayout {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let lay = compute_layout(w, h, text, scale);
    let t1 = edge(1, scale).max(1);
    let t2 = edge(2, scale).max(2);

    surf.fill_rect(0, 0, w, h, tok.canvas);
    draw_card(surf, lay.card_r.x, lay.card_r.y, lay.card_r.w, lay.card_r.h, scale, tok);

    // 1. 2D Saturation x Value gradient square
    draw_sv_square(surf, lay.sv_r, st.hsv.0);
    surf.stroke_rect(lay.sv_r.x, lay.sv_r.y, lay.sv_r.w, lay.sv_r.h, t1, tok.border_strong);

    // Crosshair indicator on SV square (outer dark ring + inner white ring)
    let cx = lay.sv_r.x + (st.hsv.1.clamp(0.0, 1.0) * (lay.sv_r.w - 1).max(1) as f32).round() as i32;
    let cy = lay.sv_r.y
        + ((1.0 - st.hsv.2.clamp(0.0, 1.0)) * (lay.sv_r.h - 1).max(1) as f32).round() as i32;
    draw_sv_crosshair(surf, lay.sv_r, cx, cy, scale);

    // 2. Vertical 0..360 Rainbow Hue bar
    draw_hue_bar(surf, lay.hue_r);
    surf.stroke_rect(lay.hue_r.x, lay.hue_r.y, lay.hue_r.w, lay.hue_r.h, t1, tok.border_strong);

    // Hue thumb indicator
    let hy = lay.hue_r.y
        + ((st.hsv.0.rem_euclid(360.0) / 360.0) * (lay.hue_r.h - 1).max(1) as f32).round() as i32;
    draw_hue_thumb(surf, lay.hue_r, hy, scale, tok);

    // 3. Split Current | New Preview Swatch + Captions
    let (ca, _, _) = text.line_metrics(10.5, scale, FontRole::UiRegular);
    let cap_y = edge(28, scale) + ca;
    surf.draw_text(
        text,
        lay.cur_sw_r.x,
        cap_y,
        lay.cur_sw_r.x + lay.cur_sw_r.w - edge(4, scale),
        i18n::tr("Current"),
        10.5,
        scale,
        FontRole::UiRegular,
        if st.hover_revert { tok.accent } else { tok.muted },
    );
    surf.draw_text(
        text,
        lay.new_sw_r.x + edge(4, scale),
        cap_y,
        lay.new_sw_r.x + lay.new_sw_r.w,
        i18n::tr("New"),
        10.5,
        scale,
        FontRole::UiRegular,
        tok.muted,
    );

    let sw_total_w = lay.cur_sw_r.w + lay.new_sw_r.w;
    let sw_rad = tok_radius(tok, tok.r_input.min(6), sw_total_w, lay.cur_sw_r.h, scale);
    if sw_rad == 0 {
        surf.fill_rect(lay.cur_sw_r.x, lay.cur_sw_r.y, lay.cur_sw_r.w, lay.cur_sw_r.h, st.initial_rgb);
        surf.fill_rect(lay.new_sw_r.x, lay.new_sw_r.y, lay.new_sw_r.w, lay.new_sw_r.h, st.rgb);
        surf.fill_rect(lay.new_sw_r.x, lay.new_sw_r.y, t1, lay.new_sw_r.h, tok.border_strong);
        surf.stroke_rect(lay.cur_sw_r.x, lay.cur_sw_r.y, sw_total_w, lay.cur_sw_r.h, t1, tok.border_strong);
    } else {
        // Fill full rounded rect with new color, then clip left half to initial color
        fill_rounded_rect(surf, lay.cur_sw_r.x, lay.cur_sw_r.y, sw_total_w, lay.cur_sw_r.h, sw_rad, st.rgb);
        fill_left_half_rounded(surf, lay.cur_sw_r.x, lay.cur_sw_r.y, lay.cur_sw_r.w, lay.cur_sw_r.h, sw_rad, st.initial_rgb);
        surf.fill_rect(lay.new_sw_r.x, lay.new_sw_r.y, t1, lay.new_sw_r.h, tok.border_strong);
        stroke_rounded_rect(surf, lay.cur_sw_r.x, lay.cur_sw_r.y, sw_total_w, lay.cur_sw_r.h, sw_rad, t1, tok.border_strong);
    }
    if st.hover_revert {
        surf.stroke_rect(lay.cur_sw_r.x, lay.cur_sw_r.y, lay.cur_sw_r.w, lay.cur_sw_r.h, t2, tok.accent);
    }

    // 4. Hex input label & editable box
    let (ha, _, _) = text.line_metrics(10.5, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        lay.hex_r.x,
        edge(101, scale) + ha,
        lay.hex_r.x + lay.hex_r.w,
        "Hex",
        10.5,
        scale,
        FontRole::UiBold,
        if st.hex_valid { tok.muted } else { tok.danger },
    );
    draw_input_box(
        surf,
        text,
        lay.hex_r,
        &st.hex_input,
        st.focus == PickerField::Hex,
        !st.hex_valid,
        &st.sel,
        12.0,
        tok,
        scale,
    );

    // 5. R / G / B interactive sliders + editable numeric boxes
    let ch_labels = ["R", "G", "B"];
    let ch_fields = [PickerField::R, PickerField::G, PickerField::B];
    let ch_vals = [st.rgb.0, st.rgb.1, st.rgb.2];
    let ch_texts = [&st.r_input, &st.g_input, &st.b_input];
    let (la, _, llh) = text.line_metrics(11.5, scale, FontRole::UiBold);

    for i in 0..3 {
        let sl_r = lay.rgb_sliders[i];
        let in_r = lay.rgb_inputs[i];
        let lbl_x = edge(302, scale);
        let lbl_y = sl_r.y + (sl_r.h - llh) / 2 + la;
        surf.draw_text(
            text,
            lbl_x,
            lbl_y,
            sl_r.x - edge(2, scale),
            ch_labels[i],
            11.5,
            scale,
            FontRole::UiBold,
            tok.text,
        );

        draw_rgb_slider(surf, sl_r, st.rgb, i, ch_vals[i], scale, tok);
        draw_input_box(
            surf,
            text,
            in_r,
            ch_texts[i],
            st.focus == ch_fields[i],
            false,
            &st.sel,
            11.5,
            tok,
            scale,
        );
    }

    // 6. Pinned bottom footer bar with OK / Cancel
    surf.fill_rect(0, lay.footer_y, w, h - lay.footer_y, tok.sidebar);
    surf.fill_rect(0, lay.footer_y, w, t1, tok.border);

    draw_dialog_button(
        surf,
        text,
        lay.ok_r,
        i18n::t(MsgKey::Ok),
        tok,
        scale,
        st.hover_btn == 1,
        true,
        st.hex_valid,
    );
    draw_dialog_button(
        surf,
        text,
        lay.cancel_r,
        i18n::t(MsgKey::Cancel),
        tok,
        scale,
        st.hover_btn == 2,
        false,
        true,
    );

    lay
}

fn draw_sv_square(surf: &mut ShmSurface, r: PickerRect, hue: f32) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = r.x.max(0).min(bw);
    let y0 = r.y.max(0).min(bh);
    let x1 = (r.x + r.w).max(0).min(bw);
    let y1 = (r.y + r.h).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    // Pure hue color at (s=1, v=1) — bilinear blend with white (s=0) & black (v=0) is exact HSV!
    let (hr, hg, hb) = hsv_to_rgb(hue, 1.0, 1.0);
    let hr_f = hr as f32;
    let hg_f = hg as f32;
    let hb_f = hb as f32;

    let inv_w = 1.0 / (r.w - 1).max(1) as f32;
    let inv_h = 1.0 / (r.h - 1).max(1) as f32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();

    for py in y0..y1 {
        let v = (1.0 - (py - r.y) as f32 * inv_h).clamp(0.0, 1.0);
        let white_v = 255.0 * v;
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let s = ((px - r.x) as f32 * inv_w).clamp(0.0, 1.0);
            let inv_s = 1.0 - s;
            let cr = (white_v * inv_s + hr_f * s * v).round().clamp(0.0, 255.0) as u8;
            let cg = (white_v * inv_s + hg_f * s * v).round().clamp(0.0, 255.0) as u8;
            let cb = (white_v * inv_s + hb_f * s * v).round().clamp(0.0, 255.0) as u8;
            let off = (row_off + px as usize) * 4;
            buf[off] = cb;
            buf[off + 1] = cg;
            buf[off + 2] = cr;
            buf[off + 3] = 255;
        }
    }
}

fn draw_sv_crosshair(surf: &mut ShmSurface, bounds: PickerRect, cx: i32, cy: i32, scale: f32) {
    let rad_outer = edge(6, scale).max(4);
    let rad_inner = edge(4, scale).max(2);
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let min_x = bounds.x.max(0);
    let max_x = (bounds.x + bounds.w).min(bw);
    let min_y = bounds.y.max(0);
    let max_y = (bounds.y + bounds.h).min(bh);
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();

    let r_out_sq = (rad_outer * rad_outer) as f32;
    let r_mid_sq = ((rad_outer - edge(1, scale).max(1)).max(1).pow(2)) as f32;
    let r_in_sq = (rad_inner * rad_inner) as f32;

    for dy in -rad_outer..=rad_outer {
        let py = cy + dy;
        if py < min_y || py >= max_y {
            continue;
        }
        let row_off = (py as usize) * stride;
        for dx in -rad_outer..=rad_outer {
            let px = cx + dx;
            if px < min_x || px >= max_x {
                continue;
            }
            let d2 = (dx * dx + dy * dy) as f32;
            if d2 <= r_out_sq && d2 >= r_in_sq {
                let col = if d2 >= r_mid_sq {
                    [0u8, 0u8, 0u8, 255u8]
                } else {
                    [255u8, 255u8, 255u8, 255u8]
                };
                let off = (row_off + px as usize) * 4;
                buf[off..off + 4].copy_from_slice(&col);
            }
        }
    }
}

fn draw_hue_bar(surf: &mut ShmSurface, r: PickerRect) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = r.x.max(0).min(bw);
    let y0 = r.y.max(0).min(bh);
    let x1 = (r.x + r.w).max(0).min(bw);
    let y1 = (r.y + r.h).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let inv_h = 360.0 / (r.h - 1).max(1) as f32;
    let stride = surf.width() as usize;
    let row_bytes = (x1 - x0) as usize * 4;
    let buf = surf.pixels_mut();

    for py in y0..y1 {
        let h = ((py - r.y) as f32 * inv_h).clamp(0.0, 359.999);
        let (cr, cg, cb) = hsv_to_rgb(h, 1.0, 1.0);
        let off = ((py as usize) * stride + x0 as usize) * 4;
        crate::simd::fill_bgra(&mut buf[off..off + row_bytes], [cb, cg, cr, 255]);
    }
}

fn draw_hue_thumb(surf: &mut ShmSurface, r: PickerRect, hy: i32, scale: f32, tok: &ModernTokens) {
    let pad_x = edge(3, scale).max(2);
    let thumb_h = edge(6, scale).max(4);
    let tx = r.x - pad_x;
    let tw = r.w + pad_x * 2;
    let ty = (hy - thumb_h / 2).clamp(r.y - edge(1, scale), r.y + r.h - thumb_h + edge(1, scale));
    let t1 = edge(1, scale).max(1);
    let rad = tok_radius(tok, 3, tw, thumb_h, scale);
    fill_rounded_rect(surf, tx, ty, tw, thumb_h, rad, (255, 255, 255));
    stroke_rounded_rect(surf, tx, ty, tw, thumb_h, rad, t1, (20, 22, 26));
}

fn draw_rgb_slider(
    surf: &mut ShmSurface,
    r: PickerRect,
    rgb: (u8, u8, u8),
    ch: usize,
    val: u8,
    scale: f32,
    tok: &ModernTokens,
) {
    let track_h = edge(8, scale).max(6);
    let track_y = r.y + (r.h - track_h) / 2;
    let track_r = PickerRect::new(r.x, track_y, r.w, track_h);
    let t1 = edge(1, scale).max(1);

    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = track_r.x.max(0).min(bw);
    let y0 = track_r.y.max(0).min(bh);
    let x1 = (track_r.x + track_r.w).max(0).min(bw);
    let y1 = (track_r.y + track_r.h).max(0).min(bh);

    if x0 < x1 && y0 < y1 {
        let inv_w = 255.0 / (track_r.w - 1).max(1) as f32;
        let stride = surf.width() as usize;
        let buf = surf.pixels_mut();
        for px in x0..x1 {
            let v = ((px - track_r.x) as f32 * inv_w).round().clamp(0.0, 255.0) as u8;
            let (cr, cg, cb) = match ch {
                0 => (v, rgb.1, rgb.2),
                1 => (rgb.0, v, rgb.2),
                _ => (rgb.0, rgb.1, v),
            };
            let pat = [cb, cg, cr, 255];
            for py in y0..y1 {
                let off = ((py as usize) * stride + px as usize) * 4;
                buf[off..off + 4].copy_from_slice(&pat);
            }
        }
    }
    surf.stroke_rect(track_r.x, track_r.y, track_r.w, track_r.h, t1, tok.border_strong);

    // Slider thumb
    let thumb_w = edge(6, scale).max(4);
    let thumb_h = edge(14, scale).max(10);
    let kx = r.x + ((val as f32 / 255.0) * (r.w - 1).max(1) as f32).round() as i32;
    let tx = (kx - thumb_w / 2).clamp(r.x - t1, r.x + r.w - thumb_w + t1);
    let ty = r.y + (r.h - thumb_h) / 2;
    let rad = tok_radius(tok, 3, thumb_w, thumb_h, scale);
    fill_rounded_rect(surf, tx, ty, thumb_w, thumb_h, rad, (255, 255, 255));
    stroke_rounded_rect(surf, tx, ty, thumb_w, thumb_h, rad, t1, (20, 22, 26));
}

fn fill_left_half_rounded(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    rad: i32,
    rgb: (u8, u8, u8),
) {
    // Draw a rounded rect covering the left half plus radius overlap, then square off the right edge.
    let r = rad.min(w).min(h / 2);
    fill_rounded_rect(surf, x, y, w, h, r, rgb);
    if r > 0 && w > r {
        surf.fill_rect(x + w - r, y, r, h, rgb);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_input_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: PickerRect,
    value: &str,
    focused: bool,
    invalid: bool,
    sel: &FieldSelection,
    pt: f32,
    tok: &ModernTokens,
    scale: f32,
) {
    let t1 = edge(1, scale).max(1);
    let t2 = edge(2, scale).max(2);
    let rad = tok_radius(tok, tok.r_input.min(6), r.w, r.h, scale);
    let bg = if tok.is_light { (255, 255, 255) } else { tok.card2 };
    let border = if invalid {
        tok.danger
    } else if focused {
        tok.accent
    } else {
        tok.border_strong
    };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    stroke_rounded_rect(
        surf,
        r.x,
        r.y,
        r.w,
        r.h,
        rad,
        if focused || invalid { t2 } else { t1 },
        border,
    );

    let tx = r.x + edge(8, scale);
    let max_x = r.x + r.w - edge(6, scale);
    let (a, _, lh) = text.line_metrics(pt, scale, FontRole::UiRegular);
    let ty = r.y + (r.h - lh) / 2;

    if focused && sel.has_selection(value) {
        let (sa, sb) = sel.range(value);
        let pre = &value[..byte_idx(value, sa)];
        let mid = &value[byte_idx(value, sa)..byte_idx(value, sb)];
        let sx = tx + text.measure_width(pre, pt, scale, FontRole::UiRegular);
        let sw = text.measure_width(mid, pt, scale, FontRole::UiRegular).max(t2);
        let hl_w = sw.min((max_x - sx).max(0));
        if hl_w > 0 {
            surf.fill_rect(sx, ty, hl_w, lh, tok.accent_soft);
        }
    }

    surf.draw_text(
        text,
        tx,
        ty + a,
        max_x,
        value,
        pt,
        scale,
        FontRole::UiRegular,
        tok.text,
    );

    if focused {
        let ci = sel.cursor.min(value.chars().count());
        let pre = &value[..byte_idx(value, ci)];
        let cx = (tx + text.measure_width(pre, pt, scale, FontRole::UiRegular)).min(max_x);
        let cw = edge(1, scale).max(1);
        surf.fill_rect(cx, ty + edge(1, scale), cw, (lh - edge(2, scale)).max(4), tok.text);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_dialog_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: PickerRect,
    label: &str,
    tok: &ModernTokens,
    scale: f32,
    hovered: bool,
    primary: bool,
    enabled: bool,
) {
    let t1 = edge(1, scale).max(1);
    let rad = tok_radius(tok, tok.r_pill.min(8), r.w, r.h, scale);
    let (bg, fg, border) = if !enabled {
        (tok.card2, tok.muted, tok.border)
    } else if primary {
        let bg = if hovered {
            mix_rgb(tok.accent, (255, 255, 255), 0.14)
        } else {
            tok.accent
        };
        (bg, theme::contrast_ink(bg), bg)
    } else {
        let bg = if hovered { tok.hover } else { tok.card2 };
        (bg, tok.text, tok.border_strong)
    };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, t1, border);

    let role = if primary { FontRole::UiBold } else { FontRole::UiRegular };
    let tw = text.measure_width(label, 11.5, scale, role);
    let (a, _, lh) = text.line_metrics(11.5, scale, role);
    let tx = r.x + (r.w - tw) / 2;
    let ty = r.y + (r.h - lh) / 2 + a;
    surf.draw_text(text, tx.max(r.x + edge(4, scale)), ty, r.x + r.w - edge(4, scale), label, 11.5, scale, role, fg);
}

fn char_index_from_x(
    text: &mut TextEngine,
    value: &str,
    pt: f32,
    tx: i32,
    mx: i32,
    scale: f32,
) -> usize {
    if mx <= tx {
        return 0;
    }
    let rel = mx - tx;
    let mut prev_w = 0;
    for (ci, (bi, ch)) in value.char_indices().enumerate() {
        let end = bi + ch.len_utf8();
        let w = text.measure_width(&value[..end], pt, scale, FontRole::UiRegular);
        if rel < (prev_w + w) / 2 {
            return ci;
        }
        prev_w = w;
    }
    value.chars().count()
}

// ---------------------------------------------------------------------------
// Native X11 Modal Event Loop
// ---------------------------------------------------------------------------

/// Open the interactive NFUA OS Color Picker modal dialog and return normalized `#rrggbb` on OK.
#[allow(clippy::too_many_arguments)]
pub fn show_color_picker_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    title: &str,
    initial_hex: &str,
    tok: &ModernTokens,
    repaint_parent: &mut dyn FnMut(),
) -> Option<String> {
    let screen = &conn.setup().roots[screen_num];
    let w_req = edge(DIALOG_LOGICAL_W, scale) as u32;
    let h_req = edge(DIALOG_LOGICAL_H, scale) as u32;
    let cx = (screen.width_in_pixels as i32 - w_req as i32) / 2;
    let cy = (screen.height_in_pixels as i32 - h_req as i32) / 2;
    let (x, y, cw, ch) = window_geom::clamp_client_to_workarea(
        conn, screen_num, cx, cy, w_req, h_req, w_req, h_req,
    );
    let Ok(zfw) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        cw,
        ch,
        cw,
        ch,
        Some((cw, ch)),
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::STRUCTURE_NOTIFY,
    ) else {
        return None;
    };
    let win = zfw.window;
    let gc = zfw.gc;
    let depth = zfw.depth;
    let wm_delete = zfw.wm_delete_window;
    window_geom::set_window_title(conn, win, title);
    window_geom::set_wm_class(conn, win, "nfua-color-picker", "NfuaColorPickerDialog");
    if parent != 0 {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[parent],
        );
    }

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut clipboard = ClipboardManager::new(conn).ok();
    let mut cursors = CursorManager::new(conn, screen_num, scale);

    let mut st = ColorPickerState::new(initial_hex);
    let mut mapped = false;
    let mut need_draw = true;
    let mut result: Option<String> = None;

    'dlg: loop {
        let lay = if need_draw {
            need_draw = false;
            let l = render_color_picker_into(&mut surf, text, &st, scale, tok);
            let _ = surf.present(conn, win, gc, depth);
            if !mapped {
                let _ = conn.map_window(win);
                let _ = surf.present(conn, win, gc, depth);
                mapped = true;
            }
            let _ = conn.flush();
            l
        } else {
            compute_layout(cw as i32, ch as i32, text, scale)
        };

        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(ex) => {
                    if ex.window == win {
                        let _ = surf.present(conn, win, gc, depth);
                        let _ = conn.flush();
                    } else if parent != 0 && ex.window == parent {
                        repaint_parent();
                    }
                }
                Event::ClientMessage(cm)
                    if cm.window == win && cm.data.as_data32()[0] == wm_delete =>
                {
                    break 'dlg;
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref cm) = clipboard {
                        cm.handle_selection_request(conn, &req);
                    }
                }
                Event::MotionNotify(m) if m.event == win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let lmb = (u16::from(m.state) & 256) != 0;
                    if st.drag != DragTarget::None {
                        if !lmb {
                            st.drag = DragTarget::None;
                        } else {
                            match st.drag {
                                DragTarget::SvSquare => {
                                    st.set_sv_from_point(lay.sv_r, mx, my);
                                    need_draw = true;
                                }
                                DragTarget::HueBar => {
                                    st.set_hue_from_y(lay.hue_r, my);
                                    need_draw = true;
                                }
                                DragTarget::RgbSlider(ch) => {
                                    st.set_rgb_channel_from_x(ch, lay.rgb_sliders[ch], mx);
                                    need_draw = true;
                                }
                                DragTarget::TextSelect(field) => {
                                    let (rect, pt) = match field {
                                        PickerField::Hex => (lay.hex_r, 12.0),
                                        PickerField::R => (lay.rgb_inputs[0], 11.5),
                                        PickerField::G => (lay.rgb_inputs[1], 11.5),
                                        PickerField::B => (lay.rgb_inputs[2], 11.5),
                                    };
                                    let ci = char_index_from_x(
                                        text,
                                        st.field_str(field),
                                        pt,
                                        rect.x + edge(8, scale),
                                        mx,
                                        scale,
                                    );
                                    if st.sel.cursor != ci {
                                        let s = st.field_str(field).to_string();
                                        st.sel.drag_to(&s, ci);
                                        need_draw = true;
                                    }
                                }
                                DragTarget::None => {}
                            }
                            continue;
                        }
                    }

                    let nh = if lay.ok_r.contains(mx, my) {
                        1
                    } else if lay.cancel_r.contains(mx, my) {
                        2
                    } else {
                        0
                    };
                    let nrev = lay.cur_sw_r.contains(mx, my);
                    let cursor = if lay.sv_r.contains(mx, my) {
                        CursorKind::Crosshair
                    } else if lay.hex_r.contains(mx, my)
                        || lay.rgb_inputs.iter().any(|r| r.contains(mx, my))
                    {
                        CursorKind::Text
                    } else if lay.hue_r.contains(mx, my)
                        || lay.rgb_sliders.iter().any(|r| r.contains(mx, my))
                        || nrev
                        || nh != 0
                    {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    };
                    cursors.set(conn, win, cursor);
                    if nh != st.hover_btn || nrev != st.hover_revert {
                        st.hover_btn = nh;
                        st.hover_revert = nrev;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(b) if b.event == win => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    let shift = (u16::from(b.state) & 1) != 0;
                    if b.detail == 4 || b.detail == 5 {
                        // Mouse wheel nudging over Hue bar or RGB fields/sliders
                        let dir: i32 = if b.detail == 4 { 1 } else { -1 };
                        if lay.hue_r.contains(mx, my) {
                            let step = if shift { 10.0 } else { 3.0 };
                            st.nudge_hue(if dir > 0 { -step } else { step });
                            need_draw = true;
                        } else {
                            let step = if shift { 10 } else { 1 };
                            for i in 0..3 {
                                if lay.rgb_sliders[i].contains(mx, my)
                                    || lay.rgb_inputs[i].contains(mx, my)
                                {
                                    let cur = match i {
                                        0 => st.rgb.0,
                                        1 => st.rgb.1,
                                        _ => st.rgb.2,
                                    } as i32;
                                    let nv = (cur + dir * step).clamp(0, 255) as u8;
                                    st.set_rgb_channel(i, nv, true);
                                    need_draw = true;
                                    break;
                                }
                            }
                        }
                        continue;
                    }
                    if b.detail != 1 {
                        continue;
                    }
                    st.pressed_btn = 0;
                    if lay.sv_r.contains(mx, my) {
                        st.normalize_rgb_fields();
                        st.drag = DragTarget::SvSquare;
                        st.set_sv_from_point(lay.sv_r, mx, my);
                        need_draw = true;
                    } else if lay.hue_r.contains(mx, my) {
                        st.normalize_rgb_fields();
                        st.drag = DragTarget::HueBar;
                        st.set_hue_from_y(lay.hue_r, my);
                        need_draw = true;
                    } else if let Some(ch) =
                        (0..3).find(|&i| lay.rgb_sliders[i].contains(mx, my))
                    {
                        st.normalize_rgb_fields();
                        st.drag = DragTarget::RgbSlider(ch);
                        st.set_rgb_channel_from_x(ch, lay.rgb_sliders[ch], mx);
                        need_draw = true;
                    } else if lay.cur_sw_r.contains(mx, my) {
                        st.revert_to_initial();
                        need_draw = true;
                    } else if lay.hex_r.contains(mx, my) {
                        st.set_focus(PickerField::Hex, false);
                        let ci = char_index_from_x(
                            text,
                            &st.hex_input,
                            12.0,
                            lay.hex_r.x + edge(8, scale),
                            mx,
                            scale,
                        );
                        let s = st.hex_input.clone();
                        st.sel.click_at(&s, ci, shift, Instant::now());
                        st.drag = DragTarget::TextSelect(PickerField::Hex);
                        need_draw = true;
                    } else if let Some(ch) =
                        (0..3).find(|&i| lay.rgb_inputs[i].contains(mx, my))
                    {
                        let field = [PickerField::R, PickerField::G, PickerField::B][ch];
                        st.set_focus(field, false);
                        let s = st.field_str(field).to_string();
                        let ci = char_index_from_x(
                            text,
                            &s,
                            11.5,
                            lay.rgb_inputs[ch].x + edge(8, scale),
                            mx,
                            scale,
                        );
                        st.sel.click_at(&s, ci, shift, Instant::now());
                        st.drag = DragTarget::TextSelect(field);
                        need_draw = true;
                    } else if lay.ok_r.contains(mx, my) {
                        st.pressed_btn = 1;
                    } else if lay.cancel_r.contains(mx, my) {
                        st.pressed_btn = 2;
                    }
                }
                Event::ButtonRelease(b) if b.event == win && b.detail == 1 => {
                    if st.drag != DragTarget::None {
                        st.drag = DragTarget::None;
                        need_draw = true;
                        continue;
                    }
                    let was = std::mem::take(&mut st.pressed_btn);
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if was == 1 && lay.ok_r.contains(mx, my) {
                        if let Some(norm) = st.valid_hex() {
                            result = Some(norm);
                            break 'dlg;
                        }
                    } else if was == 2 && lay.cancel_r.contains(mx, my) {
                        break 'dlg;
                    }
                }
                Event::KeyPress(k) if k.event == win => {
                    let kc = k.detail;
                    let st_bits = u16::from(k.state);
                    let shift = (st_bits & 1) != 0;
                    let ctrl = (st_bits & 4) != 0;
                    let sym0 = pkeys.group0_keysym(kc);
                    let sym_s = pkeys.shifted_keysym(kc, shift);

                    if pkeys.is_keycode(kc, XK_ESCAPE) {
                        break 'dlg;
                    } else if pkeys.is_keycode(kc, XK_RETURN) || sym0 == XK_KP_ENTER {
                        st.normalize_rgb_fields();
                        if let Some(norm) = st.valid_hex() {
                            result = Some(norm);
                            break 'dlg;
                        }
                    } else if pkeys.is_keycode(kc, XK_TAB) {
                        let next = if shift { st.focus.prev() } else { st.focus.next() };
                        st.set_focus(next, true);
                        need_draw = true;
                    } else if ctrl && (sym0 == u32::from(b'a') || sym0 == u32::from(b'A')) {
                        let s = st.focused_str().to_string();
                        st.sel.select_all(&s);
                        need_draw = true;
                    } else if ctrl && (sym0 == u32::from(b'c') || sym0 == u32::from(b'C')) {
                        if let Some(ref mut cm) = clipboard {
                            let s = st.focused_str();
                            let sel_s = st.sel.selected_text(s);
                            cm.set_text(
                                conn,
                                win,
                                if sel_s.is_empty() {
                                    s.to_string()
                                } else {
                                    sel_s.to_string()
                                },
                            );
                        }
                    } else if ctrl && (sym0 == u32::from(b'x') || sym0 == u32::from(b'X')) {
                        let min_keep = usize::from(st.focus == PickerField::Hex);
                        let sel_copy = st.sel.selected_text(st.focused_str()).to_string();
                        if !sel_copy.is_empty() {
                            if let Some(ref mut cm) = clipboard {
                                cm.set_text(conn, win, sel_copy);
                            }
                            let mut sel = st.sel.clone();
                            let changed = sel.delete_selection(st.focused_str_mut(), min_keep);
                            st.sel = sel;
                            if changed {
                                sync_after_text_edit(&mut st);
                                need_draw = true;
                            }
                        }
                    } else if ctrl && (sym0 == u32::from(b'v') || sym0 == u32::from(b'V')) {
                        if let Some(ref mut cm) = clipboard {
                            if let Some(pasted) =
                                cm.read_text(conn, win, false, Duration::from_millis(150))
                            {
                                if handle_paste(&mut st, &pasted) {
                                    need_draw = true;
                                }
                            }
                        }
                    } else if pkeys.is_keycode(kc, XK_LEFT) || sym0 == XK_KP_LEFT {
                        let s = st.focused_str().to_string();
                        st.sel.move_left(&s, shift);
                        need_draw = true;
                    } else if pkeys.is_keycode(kc, XK_RIGHT) || sym0 == XK_KP_RIGHT {
                        let s = st.focused_str().to_string();
                        st.sel.move_right(&s, shift);
                        need_draw = true;
                    } else if pkeys.is_keycode(kc, XK_HOME) || sym0 == XK_KP_HOME {
                        st.sel.move_home(shift);
                        need_draw = true;
                    } else if pkeys.is_keycode(kc, XK_END) || sym0 == XK_KP_END {
                        let s = st.focused_str().to_string();
                        st.sel.move_end(&s, shift);
                        need_draw = true;
                    } else if (pkeys.is_keycode(kc, XK_UP) || sym0 == XK_KP_UP)
                        && st.focus != PickerField::Hex
                    {
                        nudge_rgb_field(&mut st, if shift { 10 } else { 1 });
                        need_draw = true;
                    } else if (pkeys.is_keycode(kc, XK_DOWN) || sym0 == XK_KP_DOWN)
                        && st.focus != PickerField::Hex
                    {
                        nudge_rgb_field(&mut st, if shift { -10 } else { -1 });
                        need_draw = true;
                    } else if sym0 == XK_BACKSPACE {
                        let min_keep = usize::from(st.focus == PickerField::Hex);
                        let mut sel = st.sel.clone();
                        let changed = sel.backspace(st.focused_str_mut(), min_keep);
                        st.sel = sel;
                        if changed {
                            sync_after_text_edit(&mut st);
                            need_draw = true;
                        }
                    } else if pkeys.is_keycode(kc, XK_DELETE) || sym0 == XK_KP_DELETE {
                        let min_keep = usize::from(st.focus == PickerField::Hex);
                        let mut sel = st.sel.clone();
                        let changed = sel.delete_forward(st.focused_str_mut(), min_keep);
                        st.sel = sel;
                        if changed {
                            sync_after_text_edit(&mut st);
                            need_draw = true;
                        }
                    } else if !ctrl && handle_char_input(&mut st, sym_s) {
                        need_draw = true;
                    }
                }
                _ => {}
            }
        }
        if need_draw {
            continue;
        }
        // Zero idle wakeups: sleep until the X11 socket becomes readable.
        let xfd = conn.stream().as_raw_fd();
        let mut pfd = libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut pfd, 1, -1);
        }
    }

    cursors.release(conn);
    surf.release(conn);
    let _ = conn.destroy_window(win);
    let _ = conn.free_gc(gc);
    let _ = conn.flush();
    result
}

fn sync_after_text_edit(st: &mut ColorPickerState) {
    match st.focus {
        PickerField::Hex => st.apply_hex_input(),
        PickerField::R | PickerField::G | PickerField::B => st.apply_rgb_text_input(st.focus),
    }
}

fn nudge_rgb_field(st: &mut ColorPickerState, delta: i32) {
    let ch = match st.focus {
        PickerField::R => 0,
        PickerField::G => 1,
        PickerField::B => 2,
        PickerField::Hex => return,
    };
    let cur = match ch {
        0 => st.rgb.0,
        1 => st.rgb.1,
        _ => st.rgb.2,
    } as i32;
    let nv = (cur + delta).clamp(0, 255) as u8;
    st.set_rgb_channel(ch, nv, true);
    let len = st.focused_str().chars().count();
    st.sel.cursor = len;
    st.sel.anchor = len;
}

fn handle_paste(st: &mut ColorPickerState, pasted: &str) -> bool {
    match st.focus {
        PickerField::Hex => {
            let clean: String = pasted
                .chars()
                .filter(char::is_ascii_hexdigit)
                .map(|c| c.to_ascii_lowercase())
                .collect();
            if clean.is_empty() {
                return false;
            }
            if clean.len() == 6 {
                st.hex_input = format!("#{clean}");
                st.sel.cursor = 7;
                st.sel.anchor = 7;
                st.apply_hex_input();
                return true;
            }
            if !st.hex_input.starts_with('#') {
                st.hex_input.insert(0, '#');
                st.sel.cursor = (st.sel.cursor + 1).min(st.hex_input.len());
                st.sel.anchor = st.sel.cursor;
            }
            let mut sel = st.sel.clone();
            let changed = sel.insert_chars(&mut st.hex_input, &clean, 7, 1);
            st.sel = sel;
            if changed {
                st.apply_hex_input();
            }
            changed
        }
        PickerField::R | PickerField::G | PickerField::B => {
            let clean: String = pasted.chars().filter(char::is_ascii_digit).collect();
            if clean.is_empty() {
                return false;
            }
            let mut sel = st.sel.clone();
            let changed = sel.insert_chars(st.focused_str_mut(), &clean, 3, 0);
            st.sel = sel;
            if changed {
                st.apply_rgb_text_input(st.focus);
            }
            changed
        }
    }
}

fn handle_char_input(st: &mut ColorPickerState, sym_s: u32) -> bool {
    match st.focus {
        PickerField::Hex => {
            let ch = match sym_s {
                0x23 => Some('#'),
                0x30..=0x39 => Some((sym_s as u8) as char),
                0xffb0..=0xffb9 => Some((b'0' + (sym_s - 0xffb0) as u8) as char),
                0x41..=0x46 => Some(((sym_s as u8) + 32) as char),
                0x61..=0x66 => Some((sym_s as u8) as char),
                _ => None,
            };
            let Some(c) = ch else {
                return false;
            };
            if c == '#' {
                if !st.hex_input.starts_with('#') && st.hex_input.len() < 7 {
                    st.hex_input.insert(0, '#');
                    st.sel.cursor = (st.sel.cursor + 1).min(st.hex_input.len());
                    st.sel.anchor = st.sel.cursor;
                    st.apply_hex_input();
                    return true;
                }
                return false;
            }
            if !st.hex_input.starts_with('#') {
                st.hex_input.insert(0, '#');
                st.sel.cursor = (st.sel.cursor + 1).min(st.hex_input.len());
                st.sel.anchor = st.sel.cursor;
            }
            let mut buf = [0u8; 4];
            let s = c.encode_utf8(&mut buf);
            let mut sel = st.sel.clone();
            let changed = sel.insert_chars(&mut st.hex_input, s, 7, 1);
            st.sel = sel;
            if changed {
                st.apply_hex_input();
            }
            changed
        }
        PickerField::R | PickerField::G | PickerField::B => {
            let ch = match sym_s {
                0x30..=0x39 => Some((sym_s as u8) as char),
                0xffb0..=0xffb9 => Some((b'0' + (sym_s - 0xffb0) as u8) as char),
                _ => None,
            };
            let Some(c) = ch else {
                return false;
            };
            let mut buf = [0u8; 4];
            let s = c.encode_utf8(&mut buf);
            let mut sel = st.sel.clone();
            let changed = sel.insert_chars(st.focused_str_mut(), s, 3, 0);
            st.sel = sel;
            if changed {
                st.apply_rgb_text_input(st.focus);
            }
            changed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modern_ui::ModernPaletteId;

    #[test]
    fn hsv_rgb_roundtrip_primaries_and_arbitrary() {
        let samples: &[(u8, u8, u8)] = &[
            (255, 0, 0),
            (0, 255, 0),
            (0, 0, 255),
            (255, 255, 0),
            (0, 255, 255),
            (255, 0, 255),
            (0, 0, 0),
            (255, 255, 255),
            (128, 128, 128),
            (0x00, 0x78, 0xd7),
            (0x38, 0x98, 0xff),
            (0xe8, 0x11, 0x23),
            (0x10, 0x7c, 0x10),
            (0x9a, 0x42, 0xc7),
            (0xf2, 0x8b, 0x20),
        ];
        for &(r, g, b) in samples {
            let (h, s, v) = rgb_to_hsv(r, g, b);
            assert!((0.0..360.0).contains(&h), "hue out of range: {h}");
            assert!((0.0..=1.0).contains(&s), "sat out of range: {s}");
            assert!((0.0..=1.0).contains(&v), "val out of range: {v}");
            let (r2, g2, b2) = hsv_to_rgb(h, s, v);
            assert!(
                r.abs_diff(r2) <= 1 && g.abs_diff(g2) <= 1 && b.abs_diff(b2) <= 1,
                "roundtrip mismatch for ({r},{g},{b}) -> ({h},{s},{v}) -> ({r2},{g2},{b2})"
            );
        }
    }

    #[test]
    fn hsv_boundary_and_nan_clamping() {
        assert_eq!(hsv_to_rgb(0.0, 1.0, 1.0), (255, 0, 0));
        assert_eq!(hsv_to_rgb(360.0, 1.0, 1.0), (255, 0, 0));
        assert_eq!(hsv_to_rgb(-60.0, 1.0, 1.0), (255, 0, 255));
        assert_eq!(hsv_to_rgb(120.0, 2.5, 1.5), (0, 255, 0));
        assert_eq!(hsv_to_rgb(240.0, -0.5, 1.0), (255, 255, 255));
        assert_eq!(hsv_to_rgb(180.0, 1.0, -1.0), (0, 0, 0));
        assert_eq!(hsv_to_rgb(f32::NAN, f32::NAN, f32::NAN), (0, 0, 0));
    }

    #[test]
    fn hex_parsing_and_invalid_handling() {
        assert_eq!(parse_hex_rgb("#0078d7"), Some((0x00, 0x78, 0xd7)));
        assert_eq!(parse_hex_rgb("  #FFAA00 "), Some((0xff, 0xaa, 0x00)));
        assert_eq!(parse_hex_rgb("123456"), Some((0x12, 0x34, 0x56)));
        assert_eq!(parse_hex_rgb("#fff"), None);
        assert_eq!(parse_hex_rgb("#zzzzzz"), None);
        assert_eq!(parse_hex_rgb("#1234567"), None);
        assert_eq!(parse_hex_rgb(""), None);
        assert_eq!(rgb_to_hex(0x0a, 0xbc, 0xef), "#0abcef");
    }

    #[test]
    fn two_way_sync_sv_hue_hex_rgb_and_grayscale_hue_preservation() {
        let mut st = ColorPickerState::new("#0078d7");
        assert_eq!(st.rgb, (0x00, 0x78, 0xd7));
        assert_eq!(st.valid_hex().as_deref(), Some("#0078d7"));

        // Drag SV square out-of-bounds top-left (white) -> clamps to (255, 255, 255) & preserves hue!
        let old_hue = st.hsv.0;
        let sv = PickerRect::new(28, 28, 224, 224);
        st.set_sv_from_point(sv, -100, -50);
        assert_eq!(st.rgb, (255, 255, 255));
        assert_eq!(st.hex_input, "#ffffff");
        assert!((st.hsv.0 - old_hue).abs() < 1e-3, "hue must be preserved on white");

        // Drag SV square out-of-bounds bottom-right (black) -> clamps to (0, 0, 0) & preserves hue!
        st.set_sv_from_point(sv, 999, 999);
        assert_eq!(st.rgb, (0, 0, 0));
        assert_eq!(st.hex_input, "#000000");
        assert!((st.hsv.0 - old_hue).abs() < 1e-3, "hue must be preserved on black");

        // Drag SV to top-right (s=1, v=1) and Hue bar to top (red)
        st.set_sv_from_point(sv, sv.x + sv.w + 50, sv.y - 20);
        let hue_r = PickerRect::new(264, 28, 22, 224);
        st.set_hue_from_y(hue_r, hue_r.y - 40);
        assert_eq!(st.rgb, (255, 0, 0));
        assert_eq!(st.hex_input, "#ff0000");
        assert_eq!((&st.r_input[..], &st.g_input[..], &st.b_input[..]), ("255", "0", "0"));

        // Type invalid hex -> marks invalid without corrupting RGB
        st.hex_input = "#ff0".into();
        st.apply_hex_input();
        assert!(!st.hex_valid);
        assert_eq!(st.valid_hex(), None);
        assert_eq!(st.rgb, (255, 0, 0));

        // Paste valid hex -> syncs RGB + HSV
        assert!(handle_paste(&mut st, "#107c10"));
        assert!(st.hex_valid);
        assert_eq!(st.rgb, (0x10, 0x7c, 0x10));
        assert_eq!((&st.r_input[..], &st.g_input[..], &st.b_input[..]), ("16", "124", "16"));

        // Edit RGB channel > 255 -> clamps to 255
        st.focus = PickerField::R;
        st.r_input = "999".into();
        st.apply_rgb_text_input(PickerField::R);
        assert_eq!(st.rgb.0, 255);
        assert_eq!(st.r_input, "255");
        assert_eq!(st.hex_input, "#ff7c10");

        // Revert to initial
        st.revert_to_initial();
        assert_eq!(st.rgb, (0x00, 0x78, 0xd7));
        assert_eq!(st.hex_input, "#0078d7");
    }

    #[test]
    fn render_across_all_scales_themes_and_styles() {
        let mut text = TextEngine::new(None).expect("TextEngine");
        let mut st = ColorPickerState::new("#0078d7");
        st.hex_input = "#e85d04".into();
        st.apply_hex_input();

        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            for is_light in [false, true] {
                for classic in [false, true] {
                    let mut tok = ModernTokens::for_palette(
                        ModernPaletteId::TitaniumNeon,
                        is_light,
                        "#3898ff",
                    );
                    if classic {
                        tok.r_window = 0;
                        tok.r_card = 0;
                        tok.r_input = 0;
                        tok.r_tile = 0;
                        tok.r_pill = 0;
                    }
                    let w = edge(DIALOG_LOGICAL_W, scale) as u32;
                    let h = edge(DIALOG_LOGICAL_H, scale) as u32;
                    let mut surf = ShmSurface::new_offscreen(w, h);
                    let lay = render_color_picker_into(&mut surf, &mut text, &st, scale, &tok);

                    assert!(lay.sv_r.w > 0 && lay.sv_r.h > 0);
                    assert!(lay.hue_r.w > 0 && lay.hue_r.h > 0);
                    assert!(lay.ok_r.x + lay.ok_r.w < lay.cancel_r.x);
                    assert!(lay.cancel_r.x + lay.cancel_r.w <= w as i32);

                    // Verify Current vs New swatch pixels are distinct and accurate
                    let px_at = |x: i32, y: i32| -> (u8, u8, u8) {
                        let off = ((y as usize) * (w as usize) + (x as usize)) * 4;
                        let p = surf.pixels();
                        (p[off + 2], p[off + 1], p[off])
                    };
                    let cur_px = px_at(
                        lay.cur_sw_r.x + lay.cur_sw_r.w / 2,
                        lay.cur_sw_r.y + lay.cur_sw_r.h / 2,
                    );
                    let new_px = px_at(
                        lay.new_sw_r.x + lay.new_sw_r.w / 2,
                        lay.new_sw_r.y + lay.new_sw_r.h / 2,
                    );
                    assert_eq!(cur_px, (0x00, 0x78, 0xd7));
                    assert_eq!(new_px, (0xe8, 0x5d, 0x04));

                    // Verify Hue bar top (red) vs mid (cyan) are distinct
                    let hue_top = px_at(lay.hue_r.x + lay.hue_r.w / 2, lay.hue_r.y + 2);
                    let hue_mid = px_at(
                        lay.hue_r.x + lay.hue_r.w / 2,
                        lay.hue_r.y + lay.hue_r.h / 2,
                    );
                    assert_ne!(hue_top, hue_mid);
                }
            }
        }
    }

    #[test]
    #[ignore = "live Xvfb proof capture (run under hidden DISPLAY >= :100)"]
    fn render_live_xvfb_proof_pngs() {
        let out_dir = std::path::PathBuf::from("/tmp/t98-color-picker");
        std::fs::create_dir_all(&out_dir).expect("mkdir /tmp/t98-color-picker");

        let (conn, screen_num) = RustConnection::connect(None).expect("connect hidden Xvfb");
        let mut text = TextEngine::new(None).expect("TextEngine");
        let scale = 2.0f32;
        let w = edge(DIALOG_LOGICAL_W, scale) as u32;
        let h = edge(DIALOG_LOGICAL_H, scale) as u32;

        let mut st = ColorPickerState::new("#0078d7");
        st.hex_input = "#e85d04".into();
        st.apply_hex_input();

        for (is_light, fname) in [(false, "picker-dark-200.png"), (true, "picker-light-200.png")] {
            let tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, is_light, "#3898ff");
            let zfw = window_geom::create_zero_flicker_window(
                &conn,
                screen_num,
                100,
                100,
                w,
                h,
                w,
                h,
                Some((w, h)),
                EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY,
            )
            .expect("create_zero_flicker_window");
            let mut surf = ShmSurface::new(&conn);
            surf.ensure_size(&conn, w, h);
            render_color_picker_into(&mut surf, &mut text, &st, scale, &tok);
            let _ = conn.map_window(zfw.window);
            let _ = surf.present(&conn, zfw.window, zfw.gc, zfw.depth);
            let _ = conn.flush();
            if let Ok(c) = conn.get_input_focus() {
                let _ = c.reply();
            }

            // Read back real pixels from X11 window to prove live Xvfb rendering
            let img = conn
                .get_image(
                    x11rb::protocol::xproto::ImageFormat::Z_PIXMAP,
                    zfw.window,
                    0,
                    0,
                    w as u16,
                    h as u16,
                    !0u32,
                )
                .expect("get_image")
                .reply()
                .expect("get_image reply");
            assert_eq!(img.data.len(), (w * h * 4) as usize);

            let mut out_surf = ShmSurface::new_offscreen(w, h);
            out_surf.pixels_mut().copy_from_slice(&img.data);
            for px in out_surf.pixels_mut().as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
            out_surf.save_png(&out_dir.join(fname)).expect("save_png");

            surf.release(&conn);
            let _ = conn.destroy_window(zfw.window);
            let _ = conn.free_gc(zfw.gc);
            let _ = conn.flush();
        }
    }
}
