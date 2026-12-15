//! Reusable crisp HiDPI single-line text input widget with caret, selection, and clipboard.

use crate::theme_pal::{Palette, Rect};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::modern_ui;
use nfua_common_rs::shm_surface::{
    ShmSurface, XK_END, XK_HOME, XK_LEFT, XK_RIGHT,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use x11rb::protocol::xproto::Window;
use x11rb::rust_connection::RustConnection;

pub const XK_BACKSPACE: u32 = 0xff08;
pub const XK_DELETE: u32 = 0xffff;

#[derive(Debug, Clone, Default)]
pub struct TextField {
    pub text: String,
    pub placeholder: String,
    pub cursor: usize, // char index
    pub anchor: usize, // char index
    pub focused: bool,
    pub clear_enabled: bool,
}

impl TextField {
    pub fn new(placeholder: impl Into<String>, clear_enabled: bool) -> Self {
        Self {
            text: String::new(),
            placeholder: placeholder.into(),
            cursor: 0,
            anchor: 0,
            focused: false,
            clear_enabled,
        }
    }

    pub fn set_text(&mut self, s: impl Into<String>) {
        self.text = s.into();
        let len = self.char_len();
        self.cursor = len;
        self.anchor = len;
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.char_len();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = 0;
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    fn sel_range(&self) -> (usize, usize) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    fn byte_idx(&self, char_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn selected_text(&self) -> String {
        let (a, b) = self.sel_range();
        if a == b {
            return String::new();
        }
        let ba = self.byte_idx(a);
        let bb = self.byte_idx(b);
        self.text[ba..bb].to_string()
    }

    fn delete_selection(&mut self) -> bool {
        let (a, b) = self.sel_range();
        if a == b {
            return false;
        }
        let ba = self.byte_idx(a);
        let bb = self.byte_idx(b);
        self.text.replace_range(ba..bb, "");
        self.cursor = a;
        self.anchor = a;
        true
    }

    pub fn insert_str(&mut self, s: &str) {
        let clean: String = s.chars().filter(|&c| !c.is_control()).collect();
        if clean.is_empty() {
            return;
        }
        self.delete_selection();
        let b = self.byte_idx(self.cursor);
        self.text.insert_str(b, &clean);
        self.cursor += clean.chars().count();
        self.anchor = self.cursor;
    }

    pub fn clear_button_rect(&self, box_rect: Rect, scale: f32) -> Option<Rect> {
        if !self.clear_enabled || self.text.is_empty() {
            return None;
        }
        let sz = (16.0 * scale).round().max(12.0) as i32;
        let pad = (4.0 * scale).round() as i32;
        Some(Rect::new(
            box_rect.x + box_rect.w - sz - pad,
            box_rect.y + (box_rect.h - sz) / 2,
            sz,
            sz,
        ))
    }

    /// Handle click inside `box_rect`. Returns `true` if text changed (clear button clicked).
    pub fn handle_click(
        &mut self,
        box_rect: Rect,
        px: i32,
        py: i32,
        text_eng: &mut TextEngine,
        scale: f32,
        double_click: bool,
    ) -> bool {
        self.focused = true;
        if let Some(cr) = self.clear_button_rect(box_rect, scale) {
            if cr.contains(px, py) {
                self.clear();
                return true;
            }
        }
        if double_click {
            self.select_all();
            return false;
        }
        let pad_x = (6.0 * scale).round() as i32;
        let rel_x = (px - (box_rect.x + pad_x)).max(0);
        let layout = text_eng.layout_line(&self.text, 12.0, scale, FontRole::UiRegular);
        let mut best = 0usize;
        let mut best_dist = rel_x;
        for (i, g) in layout.glyphs.iter().enumerate() {
            let right = g.x_phys + g.advance_phys;
            let dist = (rel_x - right).abs();
            if dist <= best_dist {
                best_dist = dist;
                best = i + 1;
            }
        }
        self.cursor = best.min(self.char_len());
        self.anchor = self.cursor;
        false
    }

    /// Handle a key event when focused. Returns `true` if text was modified.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_key(
        &mut self,
        keysym: u32,
        shift: bool,
        ctrl: bool,
        conn: &RustConnection,
        win: Window,
        clip: &mut ClipboardManager,
    ) -> bool {
        if ctrl {
            let low = keysym_ascii_lower(keysym);
            match low {
                Some('a') => {
                    self.select_all();
                    return false;
                }
                Some('c') => {
                    let s = self.selected_text();
                    if !s.is_empty() {
                        clip.set_text(conn, win, s);
                    }
                    return false;
                }
                Some('x') => {
                    let s = self.selected_text();
                    if !s.is_empty() {
                        clip.set_text(conn, win, s);
                        return self.delete_selection();
                    }
                    return false;
                }
                Some('v') => {
                    if let Some(pasted) =
                        clip.read_text(conn, win, false, std::time::Duration::from_millis(200))
                    {
                        self.insert_str(&pasted);
                        return true;
                    }
                    return false;
                }
                _ => return false,
            }
        }

        match keysym {
            XK_LEFT => {
                if !shift && self.anchor != self.cursor {
                    let (a, _) = self.sel_range();
                    self.cursor = a;
                    self.anchor = a;
                } else if self.cursor > 0 {
                    self.cursor -= 1;
                    if !shift {
                        self.anchor = self.cursor;
                    }
                }
                false
            }
            XK_RIGHT => {
                let len = self.char_len();
                if !shift && self.anchor != self.cursor {
                    let (_, b) = self.sel_range();
                    self.cursor = b;
                    self.anchor = b;
                } else if self.cursor < len {
                    self.cursor += 1;
                    if !shift {
                        self.anchor = self.cursor;
                    }
                }
                false
            }
            XK_HOME => {
                self.cursor = 0;
                if !shift {
                    self.anchor = 0;
                }
                false
            }
            XK_END => {
                self.cursor = self.char_len();
                if !shift {
                    self.anchor = self.cursor;
                }
                false
            }
            XK_BACKSPACE => {
                if self.delete_selection() {
                    return true;
                }
                if self.cursor > 0 {
                    let a = self.byte_idx(self.cursor - 1);
                    let b = self.byte_idx(self.cursor);
                    self.text.replace_range(a..b, "");
                    self.cursor -= 1;
                    self.anchor = self.cursor;
                    return true;
                }
                false
            }
            XK_DELETE => {
                if self.delete_selection() {
                    return true;
                }
                if self.cursor < self.char_len() {
                    let a = self.byte_idx(self.cursor);
                    let b = self.byte_idx(self.cursor + 1);
                    self.text.replace_range(a..b, "");
                    return true;
                }
                false
            }
            _ => {
                if let Some(ch) = keysym_to_char(keysym) {
                    if !ch.is_control() {
                        let mut buf = [0u8; 4];
                        let s = ch.encode_utf8(&mut buf);
                        self.insert_str(s);
                        return true;
                    }
                }
                false
            }
        }
    }

    pub fn draw(
        &self,
        surf: &mut ShmSurface,
        text_eng: &mut TextEngine,
        pal: &Palette,
        rect: Rect,
        scale: f32,
        hovered: bool,
    ) {
        let r = pal.input_rad(rect.w, rect.h, scale);
        self.draw_with_radius(surf, text_eng, pal, rect, r, scale, hovered);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_with_radius(
        &self,
        surf: &mut ShmSurface,
        text_eng: &mut TextEngine,
        pal: &Palette,
        rect: Rect,
        radius: i32,
        scale: f32,
        hovered: bool,
    ) {
        let bdr = scale.round().max(1.0) as i32;
        let border_w = if self.focused {
            (1.5 * scale).round().max(1.0) as i32
        } else {
            bdr
        };
        let border_col = if self.focused {
            pal.accent
        } else if hovered {
            pal.cp_field_hover
        } else {
            pal.cp_field_border
        };
        modern_ui::fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, radius, pal.cp_field);
        modern_ui::stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, radius, border_w, border_col);

        let pad_x = if radius >= rect.h / 2 && rect.h > 0 {
            (10.0 * scale).round() as i32
        } else {
            (7.0 * scale).round() as i32
        };
        let clear_r = self.clear_button_rect(rect, scale);
        let right_lim = clear_r
            .map(|cr| cr.x - (2.0 * scale).round() as i32)
            .unwrap_or(rect.x + rect.w - pad_x);
        let text_x = rect.x + pad_x;
        let (_asc, _desc, lh) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);
        let baseline_y = text_eng.optical_baseline_y(rect.y, rect.h, 12.0, scale, FontRole::UiRegular);
        let bw = surf.width();
        let bh = surf.height();

        if self.text.is_empty() {
            if !self.placeholder.is_empty() {
                text_eng.draw_line_bgra(
                    surf.pixels_mut(),
                    bw,
                    bh,
                    text_x,
                    baseline_y,
                    right_lim,
                    &self.placeholder,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_dim,
                );
            }
        } else {
            text_eng.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                text_x,
                baseline_y,
                right_lim,
                &self.text,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_bar_text,
            );
            let (sel_a, sel_b) = self.sel_range();
            if self.focused && sel_a != sel_b {
                let pre = &self.text[..self.byte_idx(sel_a)];
                let mid = &self.text[self.byte_idx(sel_a)..self.byte_idx(sel_b)];
                let x0 = text_x + text_eng.measure_width(pre, 12.0, scale, FontRole::UiRegular);
                let sw = text_eng.measure_width(mid, 12.0, scale, FontRole::UiRegular);
                let sx0 = x0.max(text_x);
                let sx1 = (x0 + sw).min(right_lim);
                if sx1 > sx0 {
                    let sy = rect.y + (rect.h - lh) / 2;
                    surf.fill_rect(sx0, sy, sx1 - sx0, lh, pal.accent);
                    text_eng.draw_line_bgra(
                        surf.pixels_mut(),
                        bw,
                        bh,
                        x0,
                        baseline_y,
                        sx1,
                        mid,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.on_accent,
                    );
                }
            }
        }

        if self.focused {
            let pre = &self.text[..self.byte_idx(self.cursor)];
            let cx = text_x + text_eng.measure_width(pre, 12.0, scale, FontRole::UiRegular);
            if cx >= text_x && cx < right_lim {
                let cy = rect.y + (rect.h - lh) / 2;
                surf.fill_rect(cx, cy, bdr, lh.max(4), pal.cp_bar_text);
            }
        }

        if let Some(cr) = clear_r {
            let pad = (4.0 * scale).round().max(3.0) as i32;
            surf.draw_x_mark(cr.x, cr.y, cr.w, cr.h, pad, bdr, pal.cp_dim);
        }
    }
}

pub fn keysym_ascii_lower(sym: u32) -> Option<char> {
    if (0x20..=0x7e).contains(&sym) {
        char::from_u32(sym).map(|c| c.to_ascii_lowercase())
    } else {
        None
    }
}

/// `EuroSign` keysym (`keysymdef.h`), sent by layouts with a euro key.
const XK_EURO_SIGN: u32 = 0x20ac;

/// Keysym -> printable `char`: the shared NFUA decoder (Latin-1, Unicode keysyms and the legacy
/// X11 Cyrillic keysyms of the Ukrainian alphabet only) plus the legacy `EuroSign` keysym.
pub fn keysym_to_char(sym: u32) -> Option<char> {
    if sym == XK_EURO_SIGN {
        return Some('\u{20ac}');
    }
    nfua_common_rs::xkb::keysym_to_char(sym)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_textfield_edit_and_selection() {
        let mut tf = TextField::new("Search", true);
        tf.insert_str("Lato");
        assert_eq!(tf.text, "Lato");
        assert_eq!(tf.cursor, 4);
        tf.select_all();
        assert_eq!(tf.selected_text(), "Lato");
        tf.insert_str("Arial");
        assert_eq!(tf.text, "Arial");
        tf.clear();
        assert!(tf.text.is_empty());
        assert_eq!(tf.cursor, 0);
    }

    #[test]
    fn test_legacy_cyrillic_keysyms_map_to_ukrainian_letters() {
        // Keysyms the XKB "ua" layout actually sends.
        let cases = [
            (0x06c1, 'а'),
            (0x06e1, 'А'),
            (0x06c0, 'ю'),
            (0x06a4, 'є'),
            (0x06b4, 'Є'),
            (0x06a6, 'і'),
            (0x06b6, 'І'),
            (0x06a7, 'ї'),
            (0x06b7, 'Ї'),
            (0x06ad, 'ґ'),
            (0x06bd, 'Ґ'),
            (0x06b0, '№'),
            (0x06de, 'ч'),
            (0x06db, 'ш'),
            (0x20ac, '€'),
            (0x0100_20ac, '€'),
        ];
        for (sym, want) in cases {
            assert_eq!(keysym_to_char(sym), Some(want), "keysym {sym:#06x}");
        }
        assert_eq!(keysym_to_char(0x06a0), None);
        let mut tf = TextField::new("Preview text...", true);
        for sym in [0x06bd_u32, 0x06c5, 0x06c4, 0x06da, 0x06d8] {
            tf.insert_str(&keysym_to_char(sym).unwrap().to_string());
        }
        assert_eq!(tf.text, "Ґедзь");
    }

    #[test]
    fn test_no_russian_only_letters_are_typed() {
        // Zero-Russian rule: the legacy keysyms of letters outside the Ukrainian alphabet
        // (ё ы э ъ and their capitals) never produce text.
        for sym in [0x06a3_u32, 0x06b3, 0x06d9, 0x06f9, 0x06dc, 0x06fc, 0x06df, 0x06ff] {
            assert_eq!(keysym_to_char(sym), None, "keysym {sym:#06x}");
        }
    }

    #[test]
    fn test_shared_keymap_follows_group_shift_caps_and_altgr() {
        use nfua_common_rs::xkb::CoreKeymap;
        // Keycode 10 = "g" key on a US + Ukrainian keymap (g G | п П); keycode 11 = "u" key with
        // AltGr+г = ґ in group 2 levels 3/4 (packed into columns 4/5 as the server does).
        let km = CoreKeymap::from_parts(
            10,
            6,
            vec![
                0x67, 0x47, 0x06d0, 0x06f0, 0, 0, //
                0x75, 0x55, 0x06c7, 0x06e7, 0x06ad, 0x06bd,
            ],
        );
        let g1: u16 = 1 << 13;
        assert_eq!(km.text_char(10, 0), Some('g'));
        assert_eq!(km.text_char(10, 0x1), Some('G'));
        assert_eq!(km.text_char(10, g1), Some('п'));
        assert_eq!(km.text_char(10, g1 | 0x1), Some('П'));
        assert_eq!(km.text_char(10, g1 | 0x2), Some('П'), "Caps Lock uppercases");
        assert_eq!(km.text_char(10, g1 | 0x3), Some('п'), "Caps + Shift = lower");
        assert_eq!(km.text_char(11, g1 | 0x80), Some('ґ'), "AltGr level 3");
        assert_eq!(km.text_char(11, g1 | 0x81), Some('Ґ'), "Shift+AltGr level 4");
        // Unknown keycodes and an empty keymap never panic.
        assert_eq!(km.lookup(9, 0), 0);
        assert_eq!(km.lookup(255, g1), 0);
        assert_eq!(CoreKeymap::default().lookup(10, 0), 0);
    }
}
