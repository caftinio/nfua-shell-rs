//! Dual-mode Renderer & Layout Engine for `nfua-clipboard-rs`.
//!
//! - **Classic (`UiStyle::Classic`)**: crisp sharp-framed popup geometry, palette,
//!   rounded cards, focus ring, header, filter bar, thumbnails, file rows, pin &
//!   more glyphs, quick-paste `1..9` hints, dynamic height, and hoverable scrollbar.
//! - **Modern (`UiStyle::Modern`, `C6 — Titanium Neon`)**: `14 lpx` rounded floating
//!   container, sleek bold header with compact search & `All | Pinned | Images` filter
//!   pills and `Clear all` / `Restore` full-pill button, elevated `12 lpx` clip cards
//!   with left accent bar, type & pinned pills, relative timestamps, and inline rounded
//!   `Pin` / `Delete (×)` / `More (⋯)` action pills.

use std::borrow::Cow;

fn slot_label(n: usize) -> Cow<'static, str> {
    const SLOTS: [&str; 9] = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];
    if (1..=9).contains(&n) {
        Cow::Borrowed(SLOTS[n - 1])
    } else {
        Cow::Owned(n.to_string())
    }
}

fn file_card_note(extra: usize, cut: bool) -> Option<Cow<'static, str>> {
    let more_word = i18n::tr("More").to_lowercase();
    let cut_word = i18n::tr("Cut").to_lowercase();
    match (extra > 0, cut) {
        (true, true) => Some(Cow::Owned(format!("+ {extra} {more_word}  ·  {cut_word}"))),
        (true, false) => Some(Cow::Owned(format!("+ {extra} {more_word}"))),
        (false, true) => Some(Cow::Owned(cut_word)),
        (false, false) => None,
    }
}

use std::collections::HashMap;
use std::time::{Duration, Instant};
#[cfg(test)]
use std::fs;

use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::store::{decode_png_thumb, ClipItem, ClipStore, DecodedThumb, ItemKind};

// Classic logical geometry constants
pub const POPUP_W: i32 = 360;
pub const POPUP_MAX_H: i32 = 520;
pub const PAD: i32 = 12;
pub const HEAD_H: i32 = 46;
pub const GAP: i32 = 6;
pub const CP_X: i32 = 12;
pub const CP_Y: i32 = 11;
pub const MORE: i32 = 32;
pub const TEXT_LINES: usize = 3;
pub const THUMB_MAX_H: i32 = 120;
pub const FILE_ROWS: usize = 3;
pub const ROW_H: i32 = 22;
pub const ICON_SZ: i32 = 16;
pub const SCROLL_W: i32 = 4;
pub const SB_WIDE: i32 = 8;
pub const SB_MARGIN: i32 = 2;
pub const BOTTOM_INSET: i32 = 6;
pub const SB_ZONE: i32 = 18;
pub const DRAG_START: i32 = 6;

// Modern (C6 — Titanium Neon) logical geometry constants
pub const MOD_POPUP_W: i32 = 384;
pub const MOD_POPUP_MAX_H: i32 = 560;
pub const MOD_TITLE_H: i32 = 44;
pub const MOD_SEARCH_H: i32 = 30;
pub const MOD_TAB_H: i32 = 24;
pub const MOD_HEAD_H: i32 = 114;
pub const MOD_GAP: i32 = 8;
pub const MOD_CP_L: i32 = 14;
pub const MOD_CP_R: i32 = 12;
pub const MOD_CP_T: i32 = 8;
pub const MOD_CP_B: i32 = 10;
pub const MOD_META_H: i32 = 22;
pub const MOD_META_GAP: i32 = 6;
pub const MOD_BTN_W: i32 = 24;
pub const MOD_BTN_H: i32 = 22;
pub const MOD_BTN_GAP: i32 = 4;
pub const MOD_BOTTOM_INSET: i32 = 10;

#[derive(Debug, Clone, Copy)]
pub struct ClipPalette {
    pub win: (u8, u8, u8),
    pub frame: (u8, u8, u8),
    pub card: (u8, u8, u8),
    pub card_hover: (u8, u8, u8),
    pub card_down: (u8, u8, u8),
    pub btn_hover: (u8, u8, u8),
    pub btn_down: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub dim: (u8, u8, u8),
    pub focus: (u8, u8, u8),
    pub scroll: (u8, u8, u8),
    pub sb_track: (u8, u8, u8),
    pub sb_hover: (u8, u8, u8),
    pub sb_drag: (u8, u8, u8),
    pub disabled: (u8, u8, u8),
    pub thumb_bg: (u8, u8, u8),
}

pub fn palette(light: bool) -> ClipPalette {
    if light {
        ClipPalette {
            win: (0xf0, 0xf0, 0xf0),
            frame: (0xad, 0xad, 0xad),
            card: (0xff, 0xff, 0xff),
            card_hover: (0xe5, 0xf3, 0xff),
            card_down: (0xcc, 0xe8, 0xff),
            btn_hover: (0xe1, 0xe1, 0xe1),
            btn_down: (0xcd, 0xcd, 0xcd),
            text: (0x00, 0x00, 0x00),
            dim: (0x57, 0x57, 0x57),
            focus: (0x00, 0x00, 0x00),
            scroll: (0x9a, 0x9a, 0x9a),
            sb_track: (0xe6, 0xe6, 0xe6),
            sb_hover: (0x6e, 0x6e, 0x6e),
            sb_drag: (0x4d, 0x4d, 0x4d),
            disabled: (0x6d, 0x6d, 0x6d),
            thumb_bg: (0xe1, 0xe1, 0xe1),
        }
    } else {
        ClipPalette {
            win: (0x20, 0x20, 0x20),
            frame: (0x4a, 0x4a, 0x4a),
            card: (0x2d, 0x2d, 0x2d),
            card_hover: (0x39, 0x39, 0x39),
            card_down: (0x45, 0x45, 0x45),
            btn_hover: (0x4f, 0x4f, 0x4f),
            btn_down: (0x5c, 0x5c, 0x5c),
            text: (0xff, 0xff, 0xff),
            dim: (0xa6, 0xa6, 0xa6),
            focus: (0xff, 0xff, 0xff),
            scroll: (0x8a, 0x8a, 0x8a),
            sb_track: (0x2b, 0x2b, 0x2b),
            sb_hover: (0xa6, 0xa6, 0xa6),
            sb_drag: (0xd0, 0xd0, 0xd0),
            disabled: (0x6d, 0x6d, 0x6d),
            thumb_bg: (0x3a, 0x3a, 0x3a),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl IRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    pub const fn right(self) -> i32 {
        self.x + self.w
    }

    pub const fn bottom(self) -> i32 {
        self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterTab {
    All,
    Pinned,
    Images,
    Files,
}

impl FilterTab {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => i18n::tr("All"),
            Self::Pinned => i18n::tr("Pinned"),
            Self::Images => i18n::tr("Images"),
            Self::Files => i18n::tr("Files"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    Clear,
    SearchBox,
    SearchClear,
    Tab(FilterTab),
    Scrollbar,
    Card(usize),
    Pin(usize),
    Delete(usize),
    More(usize),
}

/// Full native single-line text editing & mouse selection state for filter boxes.
#[derive(Debug, Clone, Default)]
pub struct FilterEditState {
    pub cursor: usize,
    pub anchor: Option<usize>,
    pub dragging: bool,
    last_click: Option<(Instant, i32, u8)>,
}

impl FilterEditState {
    pub fn reset(&mut self) {
        self.cursor = 0;
        self.anchor = None;
        self.dragging = false;
        self.last_click = None;
    }

    pub fn byte_idx(text: &str, char_idx: usize) -> usize {
        text.char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(text.len())
    }

    pub fn sel_range(&self, text: &str) -> Option<(usize, usize)> {
        let len = text.chars().count();
        let a = self.anchor?.min(len);
        let c = self.cursor.min(len);
        if a == c {
            None
        } else {
            Some((a.min(c), a.max(c)))
        }
    }

    pub fn selected_text(&self, text: &str) -> Option<String> {
        let (s, e) = self.sel_range(text)?;
        Some(text[Self::byte_idx(text, s)..Self::byte_idx(text, e)].to_string())
    }

    pub fn select_all(&mut self, text: &str) {
        let len = text.chars().count();
        self.anchor = if len > 0 { Some(0) } else { None };
        self.cursor = len;
    }

    pub fn delete_selection(&mut self, text: &mut String) -> bool {
        if let Some((s, e)) = self.sel_range(text) {
            let bs = Self::byte_idx(text, s);
            let be = Self::byte_idx(text, e);
            text.replace_range(bs..be, "");
            self.cursor = s;
            self.anchor = None;
            true
        } else {
            self.anchor = None;
            false
        }
    }

    pub fn insert_str(&mut self, text: &mut String, s: &str) -> bool {
        let clean: String = s.chars().filter(|c| !c.is_control()).collect();
        let had_sel = self.delete_selection(text);
        if clean.is_empty() {
            return had_sel;
        }
        let len = text.chars().count();
        let pos = self.cursor.min(len);
        let b = Self::byte_idx(text, pos);
        text.insert_str(b, &clean);
        self.cursor = pos + clean.chars().count();
        self.anchor = None;
        true
    }

    pub fn backspace(&mut self, text: &mut String) -> bool {
        if self.delete_selection(text) {
            return true;
        }
        let len = text.chars().count();
        let pos = self.cursor.min(len);
        if pos > 0 {
            let bs = Self::byte_idx(text, pos - 1);
            let be = Self::byte_idx(text, pos);
            text.replace_range(bs..be, "");
            self.cursor = pos - 1;
            self.anchor = None;
            true
        } else {
            false
        }
    }

    pub fn delete_forward(&mut self, text: &mut String) -> bool {
        if self.delete_selection(text) {
            return true;
        }
        let len = text.chars().count();
        let pos = self.cursor.min(len);
        if pos < len {
            let bs = Self::byte_idx(text, pos);
            let be = Self::byte_idx(text, pos + 1);
            text.replace_range(bs..be, "");
            self.anchor = None;
            true
        } else {
            false
        }
    }

    pub fn move_cursor(&mut self, text: &str, next: usize, shift: bool) {
        let len = text.chars().count();
        let cur = self.cursor.min(len);
        if shift {
            if self.anchor.is_none() {
                self.anchor = Some(cur);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = next.min(len);
    }

    pub fn move_left(&mut self, text: &str, shift: bool) {
        if !shift {
            if let Some((s, _)) = self.sel_range(text) {
                self.cursor = s;
                self.anchor = None;
                return;
            }
        }
        let cur = self.cursor.min(text.chars().count());
        self.move_cursor(text, cur.saturating_sub(1), shift);
    }

    pub fn move_right(&mut self, text: &str, shift: bool) {
        if !shift {
            if let Some((_, e)) = self.sel_range(text) {
                self.cursor = e;
                self.anchor = None;
                return;
            }
        }
        let cur = self.cursor.min(text.chars().count());
        self.move_cursor(text, cur + 1, shift);
    }

    pub fn move_home(&mut self, text: &str, shift: bool) {
        self.move_cursor(text, 0, shift);
    }

    pub fn move_end(&mut self, text: &str, shift: bool) {
        let len = text.chars().count();
        self.move_cursor(text, len, shift);
    }

    pub fn word_bounds_at(text: &str, idx: usize) -> (usize, usize) {
        let chars: Vec<char> = text.chars().collect();
        let n = chars.len();
        if n == 0 {
            return (0, 0);
        }
        let pos = idx.min(n - 1);
        let cls_of = |c: char| -> u8 {
            if c.is_alphanumeric() || c == '_' {
                0
            } else if c.is_whitespace() {
                1
            } else {
                2
            }
        };
        let cls = cls_of(chars[pos]);
        let mut start = pos;
        while start > 0 && cls_of(chars[start - 1]) == cls {
            start -= 1;
        }
        let mut end = pos + 1;
        while end < n && cls_of(chars[end]) == cls {
            end += 1;
        }
        (start, end)
    }

    /// Horizontal pixel scroll offset so `cursor` stays inside `max_w`.
    pub fn scroll_x(
        text: &str,
        cursor: usize,
        max_w: i32,
        eng: &mut TextEngine,
        lpx: f32,
        scale: f32,
    ) -> i32 {
        let len = text.chars().count();
        let cur = cursor.min(len);
        let cw = eng.measure_width(&text[..Self::byte_idx(text, cur)], lpx, scale, FontRole::UiRegular);
        let avail = (max_w - sc(4, scale)).max(8);
        if cw > avail {
            cw - avail
        } else {
            0
        }
    }

    pub fn char_index_at_x(
        text: &str,
        rel_x: i32,
        scroll_x: i32,
        eng: &mut TextEngine,
        lpx: f32,
        scale: f32,
    ) -> usize {
        let target_x = rel_x + scroll_x;
        let len = text.chars().count();
        let mut best = 0usize;
        let mut best_dist = target_x.abs();
        for i in 1..=len {
            let prefix = &text[..Self::byte_idx(text, i)];
            let w = eng.measure_width(prefix, lpx, scale, FontRole::UiRegular);
            let d = (target_x - w).abs();
            if d <= best_dist {
                best_dist = d;
                best = i;
            }
        }
        best
    }

    pub fn mouse_press_at(
        &mut self,
        text: &str,
        idx: usize,
        rel_x: i32,
        scale: f32,
        shift: bool,
        now: Instant,
    ) {
        let len = text.chars().count();
        let idx = idx.min(len);
        let slop = (8.0 * scale).round().max(4.0) as i32;
        let count = if !shift {
            match self.last_click {
                Some((t, prev_x, prev_count))
                    if now.saturating_duration_since(t) <= Duration::from_millis(400)
                        && (rel_x - prev_x).abs() <= slop =>
                {
                    (prev_count % 3) + 1
                }
                _ => 1,
            }
        } else {
            1
        };
        self.last_click = Some((now, rel_x, count));

        if shift {
            self.move_cursor(text, idx, true);
            self.dragging = true;
            return;
        }
        match count {
            2 if !text.is_empty() => {
                let (s, e) = Self::word_bounds_at(text, idx);
                self.anchor = Some(s);
                self.cursor = e;
                self.dragging = false;
            }
            3 if !text.is_empty() => {
                self.select_all(text);
                self.dragging = false;
            }
            _ => {
                self.cursor = idx;
                self.anchor = Some(idx);
                self.dragging = true;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mouse_press_x(
        &mut self,
        text: &str,
        rel_x: i32,
        max_w: i32,
        eng: &mut TextEngine,
        lpx: f32,
        scale: f32,
        shift: bool,
        now: Instant,
    ) {
        let sx = Self::scroll_x(text, self.cursor, max_w, eng, lpx, scale);
        let idx = Self::char_index_at_x(text, rel_x, sx, eng, lpx, scale);
        self.mouse_press_at(text, idx, rel_x, scale, shift, now);
    }

    pub fn mouse_drag_x(
        &mut self,
        text: &str,
        rel_x: i32,
        max_w: i32,
        eng: &mut TextEngine,
        lpx: f32,
        scale: f32,
    ) -> bool {
        if !self.dragging {
            return false;
        }
        let sx = Self::scroll_x(text, self.cursor, max_w, eng, lpx, scale);
        let idx = Self::char_index_at_x(text, rel_x, sx, eng, lpx, scale);
        if idx != self.cursor {
            self.cursor = idx;
            true
        } else {
            false
        }
    }

    pub fn mouse_release(&mut self) {
        self.dragging = false;
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
    }
}

/// Draw single-line filter text with selection highlight fill, contrasting selected ink, and caret.
#[allow(clippy::too_many_arguments)]
pub fn draw_filter_text_with_sel(
    surface: &mut ShmSurface,
    eng: &mut TextEngine,
    tx: i32,
    box_y: i32,
    box_h: i32,
    right_x: i32,
    text: &str,
    cursor: usize,
    sel: Option<(usize, usize)>,
    lpx: f32,
    scale: f32,
    text_col: (u8, u8, u8),
    accent_col: (u8, u8, u8),
    on_accent_col: (u8, u8, u8),
    caret_col: (u8, u8, u8),
) {
    let max_w = (right_x - tx).max(sc(12, scale));
    let clip = IRect::new(tx, box_y, max_w, box_h);
    let sx = FilterEditState::scroll_x(text, cursor, max_w, eng, lpx, scale);
    let draw_x = tx - sx;
    let (_, _, lh) = eng.line_metrics(lpx, scale, FontRole::UiRegular);
    let base_y = eng.optical_baseline_y(box_y, box_h, lpx, scale, FontRole::UiRegular);

    if let Some((sel_s, sel_e)) = sel {
        let len = text.chars().count();
        let ss = sel_s.min(len);
        let se = sel_e.min(len);
        let bs = FilterEditState::byte_idx(text, ss);
        let be = FilterEditState::byte_idx(text, se);
        let pre = &text[..bs];
        let mid = &text[bs..be];
        let post = &text[be..];
        let w_pre = eng.measure_width(pre, lpx, scale, FontRole::UiRegular);
        let w_mid = eng.measure_width(mid, lpx, scale, FontRole::UiRegular);
        let sel_x0 = (draw_x + w_pre).max(tx);
        let sel_x1 = (draw_x + w_pre + w_mid).min(right_x);
        let sel_h = (lh + sc(4, scale)).min(box_h - sc(4, scale)).max(sc(12, scale));
        if sel_x1 > sel_x0 {
            surface.fill_rect(
                sel_x0,
                box_y + (box_h - sel_h) / 2,
                sel_x1 - sel_x0,
                sel_h,
                accent_col,
            );
        }
        if !pre.is_empty() {
            draw_text_clipped(
                surface,
                eng,
                draw_x,
                base_y,
                right_x,
                pre,
                lpx,
                scale,
                FontRole::UiRegular,
                text_col,
                clip,
            );
        }
        if !mid.is_empty() {
            draw_text_clipped(
                surface,
                eng,
                draw_x + w_pre,
                base_y,
                right_x,
                mid,
                lpx,
                scale,
                FontRole::UiRegular,
                on_accent_col,
                clip,
            );
        }
        if !post.is_empty() {
            draw_text_clipped(
                surface,
                eng,
                draw_x + w_pre + w_mid,
                base_y,
                right_x,
                post,
                lpx,
                scale,
                FontRole::UiRegular,
                text_col,
                clip,
            );
        }
    } else if !text.is_empty() {
        draw_text_clipped(
            surface,
            eng,
            draw_x,
            base_y,
            right_x,
            text,
            lpx,
            scale,
            FontRole::UiRegular,
            text_col,
            clip,
        );
    }

    let len = text.chars().count();
    let cur = cursor.min(len);
    let cw = eng.measure_width(
        &text[..FilterEditState::byte_idx(text, cur)],
        lpx,
        scale,
        FontRole::UiRegular,
    );
    let caret_w = sc(1, scale).max(1);
    let caret_x = (draw_x + cw).clamp(tx, (right_x - caret_w).max(tx));
    let caret_h = (lh + sc(2, scale)).min(box_h - sc(6, scale)).max(sc(12, scale));
    surface.fill_rect(
        caret_x,
        box_y + (box_h - caret_h) / 2,
        caret_w,
        caret_h,
        caret_col,
    );
}

#[derive(Debug, Clone)]
pub struct LayoutCard {
    pub item_idx: usize,
    /// Unscrolled Y in physical pixels (starting from `head_h`).
    pub y: i32,
    /// Card height in physical pixels.
    pub h: i32,
    pub lines: Vec<String>,
    pub thumb_w: u32,
    pub thumb_h: u32,
}

#[derive(Debug, Clone)]
pub struct PopupLayout {
    pub width: i32,
    pub height: i32,
    pub head_h: i32,
    pub content_h: i32,
    pub scale: f32,
    pub modern: bool,
    pub cards: Vec<LayoutCard>,
    pub header_label: &'static str,
    pub header_is_restore: bool,
    pub header_enabled: bool,
    pub clear_rect: IRect,
    pub search_rect: IRect,
    pub search_clear_rect: Option<IRect>,
    pub tab_rects: Vec<(FilterTab, IRect)>,
}

#[derive(Debug, Default)]
pub struct ThumbCache {
    entries: HashMap<String, Option<DecodedThumb>>,
}

impl ThumbCache {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn prune(&mut self, store: &ClipStore) {
        let keep: std::collections::HashSet<&str> =
            store.items.iter().map(|i| i.id.as_str()).collect();
        self.entries.retain(|k, _| keep.contains(k.as_str()));
    }

    pub fn get_or_load(&mut self, store: &ClipStore, item: &ClipItem) -> Option<&DecodedThumb> {
        if item.kind != ItemKind::Image {
            return None;
        }
        if !self.entries.contains_key(&item.id) {
            if self.entries.len() >= 32 {
                self.entries.clear();
            }
            // The small thumbnail first; a stored picture only when it fits the decode budget.
            let decoded = store
                .thumb_bytes(item)
                .or_else(|| store.preview_source(item))
                .and_then(|bytes| decode_png_thumb(&bytes));
            self.entries.insert(item.id.clone(), decoded);
        }
        self.entries.get(&item.id).and_then(|o| o.as_ref())
    }
}

#[inline]
pub fn sc(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

/// Exact thumbnail physical dimensions matching `popup.py::_thumb_size`:
/// `k = min(max_w_log / w, THUMB_MAX_H / h, 1.0 / scale)` -> `phys = round(log * scale)`.
pub fn thumb_phys_size(item_w: u32, item_h: u32, max_w_phys: i32, scale: f32) -> (u32, u32) {
    let w = item_w.max(1) as f32;
    let h = item_h.max(1) as f32;
    let max_w_log = (max_w_phys as f32 / scale).max(8.0);
    let k = (max_w_log / w)
        .min(THUMB_MAX_H as f32 / h)
        .min(1.0 / scale.max(1.0));
    let log_w = (w * k).floor().max(8.0);
    let log_h = (h * k).floor().max(8.0);
    (
        (log_w * scale).round().max(8.0) as u32,
        (log_h * scale).round().max(8.0) as u32,
    )
}

/// Elide `text` from the left (`…tail`) so its width fits `max_w_phys`.
#[allow(dead_code)]
pub fn elide_left(
    eng: &mut TextEngine,
    text: &str,
    max_w_phys: i32,
    fpx: f32,
    scale: f32,
    role: FontRole,
) -> String {
    if max_w_phys <= 0 || text.is_empty() {
        return String::new();
    }
    if eng.measure_width(text, fpx, scale, role) <= max_w_phys {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    for start in 1..chars.len() {
        let mut cand = String::from("…");
        cand.extend(&chars[start..]);
        if eng.measure_width(&cand, fpx, scale, role) <= max_w_phys {
            return cand;
        }
    }
    "…".into()
}

/// Elide `text` in the middle (`head…tail`) so its width fits `max_w_phys`.
pub fn elide_middle(
    eng: &mut TextEngine,
    text: &str,
    max_w_phys: i32,
    fpx: f32,
    scale: f32,
    role: FontRole,
) -> String {
    if max_w_phys <= 0 || text.is_empty() {
        return String::new();
    }
    if eng.measure_width(text, fpx, scale, role) <= max_w_phys {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 2 {
        return eng.elide_right(text, max_w_phys, fpx, scale, role);
    }
    let mut best = String::from("…");
    let mut lo = 1usize;
    let mut hi = chars.len() - 1;
    while lo <= hi {
        let mid = (lo + hi) / 2;
        let left_n = mid.div_ceil(2);
        let right_n = mid - left_n;
        let mut cand = String::with_capacity(mid + 3);
        cand.extend(&chars[..left_n]);
        cand.push('…');
        cand.extend(&chars[chars.len() - right_n..]);
        if eng.measure_width(&cand, fpx, scale, role) <= max_w_phys {
            best = cand;
            lo = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        }
    }
    best
}

/// Wrap up to `max_lines` matching `popup.py::text_lines` (word-boundary-or-anywhere,
/// last line elided right when more content or later paragraphs follow).
pub fn wrap_card_lines(
    eng: &mut TextEngine,
    text: &str,
    max_w_phys: i32,
    fpx: f32,
    scale: f32,
    max_lines: usize,
) -> Vec<String> {
    let norm = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ");
    let trimmed = norm.trim();
    if trimmed.is_empty() {
        return vec![String::new()];
    }
    let paras: Vec<&str> = trimmed.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(max_lines);

    for (pi, &raw_para) in paras.iter().enumerate() {
        if out.len() >= max_lines {
            break;
        }
        let para: String = raw_para.chars().take(2000).collect();
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut rest = para.as_str();
        while !rest.is_empty() {
            if out.len() + 1 == max_lines {
                let later = pi + 1 < paras.len();
                let cand = if later {
                    format!("{} …", rest.trim_end())
                } else {
                    rest.to_string()
                };
                out.push(eng.elide_right(&cand, max_w_phys, fpx, scale, FontRole::UiRegular));
                return out;
            }
            if eng.measure_width(rest, fpx, scale, FontRole::UiRegular) <= max_w_phys {
                out.push(rest.trim_end().to_string());
                break;
            }
            // Find the longest prefix fitting `max_w_phys`, preferring a word boundary.
            let char_offsets: Vec<usize> = rest.char_indices().map(|(i, _)| i).collect();
            let mut lo = 1usize;
            let mut hi = char_offsets.len();
            let mut fit = 1usize;
            while lo <= hi {
                let mid = (lo + hi) / 2;
                let byte_end = if mid < char_offsets.len() {
                    char_offsets[mid]
                } else {
                    rest.len()
                };
                if eng.measure_width(&rest[..byte_end], fpx, scale, FontRole::UiRegular)
                    <= max_w_phys
                {
                    fit = mid;
                    lo = mid + 1;
                } else {
                    if mid == 0 {
                        break;
                    }
                    hi = mid - 1;
                }
            }
            let fit_byte = if fit < char_offsets.len() {
                char_offsets[fit]
            } else {
                rest.len()
            };
            let chunk = &rest[..fit_byte];
            // Back up to last whitespace boundary inside `chunk` if one exists
            let split_byte = chunk
                .rfind(|c: char| c.is_whitespace())
                .filter(|&idx| idx > 0)
                .map(|idx| idx + chunk[idx..].chars().next().map_or(1, char::len_utf8))
                .unwrap_or(fit_byte);
            out.push(rest[..split_byte].trim_end().to_string());
            rest = rest[split_byte..].trim_start();
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

impl PopupLayout {
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        store: &ClipStore,
        filter: &str,
        tab: FilterTab,
        text: &mut Option<TextEngine>,
        scale: f32,
        workarea_h_phys: i32,
        modern: bool,
    ) -> Self {
        let base_width = sc(if modern { MOD_POPUP_W } else { POPUP_W }, scale);
        let pad = sc(PAD, scale);
        let head_h = sc(if modern { MOD_HEAD_H } else { HEAD_H }, scale);
        let gap = sc(if modern { MOD_GAP } else { GAP }, scale);
        let cp_x = sc(CP_X, scale);
        let cp_y = sc(CP_Y, scale);
        let more_sz = sc(MORE, scale);

        let (header_label, header_is_restore, header_enabled) = if store.has_unpinned() {
            (i18n::tr("Clear all"), false, true)
        } else if store.is_restorable() {
            (i18n::tr("Restore"), true, true)
        } else {
            (i18n::tr("Clear all"), false, false)
        };

        let (width, clear_w, tab_items, clear_h) = if modern {
            let clear_text_w = text
                .as_mut()
                .map(|e| e.measure_width(header_label, 12.0, scale, FontRole::UiBold))
                .unwrap_or_else(|| sc(52, scale));
            let clear_w = clear_text_w + sc(22, scale);
            let clear_h = sc(26, scale);
            let title_text_w = text
                .as_mut()
                .map(|e| e.measure_width(i18n::tr("Clipboard"), 15.5, scale, FontRole::UiBold))
                .unwrap_or_else(|| sc(76, scale));
            let head_need_w = pad + sc(2, scale) + title_text_w + sc(48, scale) + clear_w + pad;
            let has_files =
                tab == FilterTab::Files || store.items.iter().any(|i| i.kind == ItemKind::Files);
            let mut tabs = vec![FilterTab::All, FilterTab::Pinned, FilterTab::Images];
            if has_files {
                tabs.push(FilterTab::Files);
            }
            let mut tab_items = Vec::with_capacity(tabs.len());
            let mut tabs_total_w = pad * 2;
            for (ti, t) in tabs.into_iter().enumerate() {
                let lw = text
                    .as_mut()
                    .map(|e| e.measure_width(t.label(), 11.5, scale, FontRole::UiBold))
                    .unwrap_or_else(|| sc(36, scale));
                let tw_tab = lw + sc(22, scale);
                if ti > 0 {
                    tabs_total_w += sc(6, scale);
                }
                tabs_total_w += tw_tab;
                tab_items.push((t, tw_tab));
            }
            let w = base_width.max(head_need_w).max(tabs_total_w);
            (w, clear_w, tab_items, clear_h)
        } else {
            let clear_text_w = text
                .as_mut()
                .map(|e| e.measure_width(header_label, 13.0, scale, FontRole::UiRegular))
                .unwrap_or_else(|| sc(56, scale));
            let clear_w = clear_text_w + sc(20, scale);
            let title_text_w = text
                .as_mut()
                .map(|e| e.measure_width(i18n::tr("Clipboard"), 15.0, scale, FontRole::UiRegular))
                .unwrap_or_else(|| sc(74, scale));
            let head_need_w = pad + sc(2, scale) + title_text_w + sc(16, scale) + clear_w + pad;
            (base_width.max(head_need_w), clear_w, Vec::new(), head_h - sc(18, scale))
        };

        let cw = width - 2 * pad;
        let tw = if modern {
            (cw - sc(MOD_CP_L + MOD_CP_R, scale)).max(sc(60, scale))
        } else {
            (cw - cp_x - more_sz - sc(4, scale)).max(sc(40, scale))
        };

        let (clear_rect, search_rect, search_clear_rect, tab_rects) = if modern {
            let title_h = sc(MOD_TITLE_H, scale);
            let cr = IRect::new(
                width - pad - clear_w,
                (title_h - clear_h) / 2,
                clear_w,
                clear_h,
            );
            let sr = IRect::new(pad, title_h, width - 2 * pad, sc(MOD_SEARCH_H, scale));
            let scr = if !filter.is_empty() {
                let sz = sc(20, scale);
                Some(IRect::new(
                    sr.right() - sz - sc(5, scale),
                    sr.y + (sr.h - sz) / 2,
                    sz,
                    sz,
                ))
            } else {
                None
            };
            let ty = title_h + sc(MOD_SEARCH_H + 8, scale);
            let th = sc(MOD_TAB_H, scale);
            let mut tx = pad;
            let mut trects = Vec::with_capacity(tab_items.len());
            for (t, tw_tab) in tab_items {
                trects.push((t, IRect::new(tx, ty, tw_tab, th)));
                tx += tw_tab + sc(6, scale);
            }
            (cr, sr, scr, trects)
        } else {
            let cr = IRect::new(
                width - pad - clear_w + sc(6, scale),
                sc(9, scale),
                clear_w,
                clear_h,
            );
            let sr = if !filter.is_empty() {
                IRect::new(pad, 0, (cr.x - pad - sc(4, scale)).max(0), head_h)
            } else {
                IRect::new(0, 0, 0, 0)
            };
            (cr, sr, None, Vec::new())
        };

        let body_fpx = if modern { 13.5 } else { 14.0 };
        let text_ls = text
            .as_mut()
            .map(|e| e.line_metrics(body_fpx, scale, FontRole::UiRegular).2)
            .unwrap_or_else(|| sc(16, scale));
        let small_ls = text
            .as_mut()
            .map(|e| e.line_metrics(12.0, scale, FontRole::UiRegular).2)
            .unwrap_or_else(|| sc(14, scale));
        let meta_block = sc(MOD_CP_T + MOD_META_H + MOD_META_GAP, scale);
        let mod_bot = sc(MOD_CP_B, scale);
        let min_card_h = if modern {
            meta_block + sc(22, scale) + mod_bot
        } else {
            more_sz + sc(8, scale)
        };

        let active_tab = if modern { tab } else { FilterTab::All };
        let ordered: Vec<usize> = store
            .ordered_indices(filter)
            .into_iter()
            .filter(|&idx| match active_tab {
                FilterTab::All => true,
                FilterTab::Pinned => store.items[idx].pinned,
                FilterTab::Images => store.items[idx].kind == ItemKind::Image,
                FilterTab::Files => store.items[idx].kind == ItemKind::Files,
            })
            .collect();
        let mut cards = Vec::with_capacity(ordered.len());
        let mut y = head_h + if modern { sc(6, scale) } else { 0 };

        for item_idx in ordered {
            let it = &store.items[item_idx];
            let (lines, h, thumb_w, thumb_h) = match it.kind {
                ItemKind::Text => {
                    let lines = if let Some(eng) = text.as_mut() {
                        wrap_card_lines(eng, &it.preview, tw, body_fpx, scale, TEXT_LINES)
                    } else {
                        vec![it.preview.clone()]
                    };
                    let body_h = (lines.len().max(1) as i32) * text_ls;
                    let ch = if modern {
                        (meta_block + body_h + mod_bot).max(min_card_h)
                    } else {
                        (cp_y * 2 + body_h).max(min_card_h)
                    };
                    (lines, ch, 0, 0)
                }
                ItemKind::Image => {
                    let (dw, dh) = thumb_phys_size(it.w, it.h, tw, scale);
                    let ch = if modern {
                        meta_block + dh as i32 + mod_bot
                    } else {
                        cp_y * 2 + dh as i32
                    };
                    (Vec::new(), ch, dw, dh)
                }
                ItemKind::Files => {
                    let rows = it.files.len().min(FILE_ROWS) as i32;
                    let mut ch = if modern {
                        meta_block + rows * sc(ROW_H, scale) + mod_bot
                    } else {
                        cp_y * 2 + rows * sc(ROW_H, scale)
                    };
                    if it.files.len() > FILE_ROWS || it.cut {
                        ch += small_ls + sc(2, scale);
                    }
                    ch = ch.max(min_card_h);
                    (Vec::new(), ch, 0, 0)
                }
            };
            cards.push(LayoutCard {
                item_idx,
                y,
                h,
                lines,
                thumb_w,
                thumb_h,
            });
            y += h + gap;
        }

        let content_h = if cards.is_empty() {
            head_h + sc(if modern { 150 } else { 110 }, scale)
        } else if modern {
            y - gap + pad + sc(4, scale)
        } else {
            y - gap + pad
        };
        let max_h = sc(if modern { MOD_POPUP_MAX_H } else { POPUP_MAX_H }, scale)
            .min((workarea_h_phys - sc(16, scale)).max(sc(160, scale)));
        let height = content_h.min(max_h);

        Self {
            width,
            height,
            head_h,
            content_h,
            scale,
            modern,
            cards,
            header_label,
            header_is_restore,
            header_enabled,
            clear_rect,
            search_rect,
            search_clear_rect,
            tab_rects,
        }
    }

    pub fn viewport(&self) -> IRect {
        let inset = sc(if self.modern { MOD_BOTTOM_INSET } else { BOTTOM_INSET }, self.scale);
        let border = sc(1, self.scale).max(1);
        IRect::new(
            border,
            self.head_h,
            (self.width - 2 * border).max(1),
            (self.height - self.head_h - border - inset).max(1),
        )
    }

    pub fn max_scroll(&self) -> i32 {
        (self.content_h - self.height).max(0)
    }

    pub fn card_rect(&self, card_idx: usize, scroll: i32) -> Option<IRect> {
        let c = self.cards.get(card_idx)?;
        let pad = sc(PAD, self.scale);
        Some(IRect::new(pad, c.y - scroll, self.width - 2 * pad, c.h))
    }

    pub fn more_rect(&self, rc: IRect) -> IRect {
        if self.modern {
            let bw = sc(MOD_BTN_W, self.scale);
            let bh = sc(MOD_BTN_H, self.scale);
            IRect::new(
                rc.right() - sc(8, self.scale) - bw,
                rc.y + sc(MOD_CP_T - 1, self.scale),
                bw,
                bh,
            )
        } else {
            let more_sz = sc(MORE, self.scale);
            IRect::new(
                rc.right() - more_sz - sc(4, self.scale),
                rc.y + sc(4, self.scale),
                more_sz,
                more_sz,
            )
        }
    }

    pub fn delete_rect(&self, rc: IRect) -> IRect {
        let mr = self.more_rect(rc);
        let bw = sc(MOD_BTN_W, self.scale);
        let gap = sc(MOD_BTN_GAP, self.scale);
        IRect::new(mr.x - gap - bw, mr.y, bw, mr.h)
    }

    pub fn pin_rect(&self, rc: IRect) -> IRect {
        let dr = self.delete_rect(rc);
        let bw = sc(MOD_BTN_W, self.scale);
        let gap = sc(MOD_BTN_GAP, self.scale);
        IRect::new(dr.x - gap - bw, dr.y, bw, dr.h)
    }

    pub fn scrollbar(&self, scroll: i32, active: bool) -> Option<VScrollbar> {
        let ms = self.max_scroll();
        if ms <= 0 {
            return None;
        }
        let w = sc(if active { SB_WIDE } else { SCROLL_W }, self.scale);
        let border = sc(1, self.scale).max(1);
        let margin = sc(SB_MARGIN, self.scale);
        let vp = self.viewport();
        let track_x = self.width - border - margin - w;
        let track_y = vp.y + sc(2, self.scale);
        let track_h = (vp.h - sc(4, self.scale)).max(sc(16, self.scale));
        let view_span = (self.height - self.head_h).max(1);
        let total_span = (self.content_h - self.head_h).max(1);
        let min_thumb = VScrollbar::min_thumb_px(w, track_h)
            .max(sc(32, self.scale))
            .min(track_h);
        let min_hit = sc(SB_ZONE, self.scale).max(16);
        VScrollbar::compute(
            track_x,
            track_y,
            w,
            track_h,
            view_span,
            total_span,
            scroll,
            min_thumb,
            min_hit,
        )
    }

    pub fn scrollbar_rects(&self, scroll: i32, active: bool) -> Option<(IRect, IRect)> {
        let sb = self.scrollbar(scroll, active)?;
        Some((
            IRect::new(sb.track_x, sb.track_y, sb.track_w, sb.track_h),
            IRect::new(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h),
        ))
    }

    pub fn visible_indices(&self, scroll: i32) -> Vec<usize> {
        let vp = self.viewport();
        let pad4 = sc(4, self.scale);
        self.cards
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                let top = c.y - scroll;
                if top + c.h > vp.y + pad4 && top < vp.bottom() - pad4 {
                    Some(i)
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn hit_test(&self, px: i32, py: i32, scroll: i32) -> Option<HitTarget> {
        if py < self.head_h {
            if self.clear_rect.contains(px, py) {
                return Some(HitTarget::Clear);
            }
            if self.modern {
                if self.search_clear_rect.is_some_and(|r| r.contains(px, py)) {
                    return Some(HitTarget::SearchClear);
                }
                if self.search_rect.contains(px, py) {
                    return Some(HitTarget::SearchBox);
                }
                for &(tab, tr) in &self.tab_rects {
                    if tr.contains(px, py) {
                        return Some(HitTarget::Tab(tab));
                    }
                }
            } else if self.search_rect.w > 0 && self.search_rect.contains(px, py) {
                return Some(HitTarget::SearchBox);
            }
            return None;
        }
        if self.max_scroll() > 0 && px >= self.width - sc(SB_ZONE, self.scale) {
            return Some(HitTarget::Scrollbar);
        }
        if !self.viewport().contains(px, py) {
            return None;
        }
        for i in 0..self.cards.len() {
            if let Some(rc) = self.card_rect(i, scroll) {
                if rc.contains(px, py) {
                    if self.modern {
                        if self.more_rect(rc).contains(px, py) {
                            return Some(HitTarget::More(i));
                        }
                        if self.delete_rect(rc).contains(px, py) {
                            return Some(HitTarget::Delete(i));
                        }
                        if self.pin_rect(rc).contains(px, py) {
                            return Some(HitTarget::Pin(i));
                        }
                    } else if self.more_rect(rc).contains(px, py) {
                        return Some(HitTarget::More(i));
                    }
                    return Some(HitTarget::Card(i));
                }
            }
        }
        None
    }

    /// Card index showing the store item with this id, if it passes the current filter.
    pub fn card_for_item_id(&self, store: &ClipStore, id: &str) -> Option<usize> {
        self.cards
            .iter()
            .position(|c| store.items.get(c.item_idx).is_some_and(|it| it.id == id))
    }

    pub fn ensure_visible_scroll(&self, card_idx: usize, cur_scroll: i32) -> i32 {
        let Some(c) = self.cards.get(card_idx) else {
            return cur_scroll;
        };
        let gap = sc(if self.modern { MOD_GAP } else { GAP }, self.scale);
        let top = c.y - gap;
        let bottom = c.y + c.h + sc(PAD, self.scale);
        let mut s = cur_scroll;
        if top - s < self.head_h {
            s = top - self.head_h;
        } else if bottom - s > self.height {
            s = bottom - self.height;
        }
        s.clamp(0, self.max_scroll())
    }
}

// ---------------------------------------------------------------------------
// Crisp AA Pixel Primitives (Rounded Rectangles + Vector Glyphs)
// ---------------------------------------------------------------------------

#[inline]
#[allow(clippy::too_many_arguments)]
fn blend_px(buf: &mut [u8], stride: usize, bw: i32, bh: i32, x: i32, y: i32, rgb: (u8, u8, u8), alpha: u8) {
    if alpha == 0 || x < 0 || y < 0 || x >= bw || y >= bh {
        return;
    }
    let off = ((y as usize) * stride + x as usize) * 4;
    if off + 3 >= buf.len() {
        return;
    }
    if alpha == 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
    } else {
        let a = u32::from(alpha);
        let inv = 255 - a;
        buf[off] = ((u32::from(rgb.2) * a + u32::from(buf[off]) * inv + 127) / 255) as u8;
        buf[off + 1] = ((u32::from(rgb.1) * a + u32::from(buf[off + 1]) * inv + 127) / 255) as u8;
        buf[off + 2] = ((u32::from(rgb.0) * a + u32::from(buf[off + 2]) * inv + 127) / 255) as u8;
        buf[off + 3] = 255;
    }
}

/// Signed distance to a rounded rectangle centered at `(cx, cy)` with half-extents `(hx, hy)` and corner radius `r`.
#[inline]
fn rounded_rect_sdf(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let out = (qx.max(0.0).hypot(qy.max(0.0))) - r;
    let ins = qx.max(qy).min(0.0);
    out + ins
}

fn fill_rounded_rect_clipped(
    surface: &mut ShmSurface,
    rc: IRect,
    radius: f32,
    rgb: (u8, u8, u8),
    clip: IRect,
) {
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let x0 = rc.x.max(clip.x).max(0);
    let y0 = rc.y.max(clip.y).max(0);
    let x1 = rc.right().min(clip.right()).min(bw);
    let y1 = rc.bottom().min(clip.bottom()).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let r = radius.min(rc.w as f32 * 0.5).min(rc.h as f32 * 0.5).max(0.0);
    let cx = rc.x as f32 + rc.w as f32 * 0.5;
    let cy = rc.y as f32 + rc.h as f32 * 0.5;
    let hx = rc.w as f32 * 0.5;
    let hy = rc.h as f32 * 0.5;
    let r_i = r.ceil() as i32 + 1;
    let stride = surface.width() as usize;
    let buf = surface.pixels_mut();

    for py in y0..y1 {
        let in_corner_y = py < rc.y + r_i || py >= rc.bottom() - r_i;
        if !in_corner_y {
            let row_off = ((py as usize) * stride + x0 as usize) * 4;
            let n = (x1 - x0) as usize;
            let pat = [rgb.2, rgb.1, rgb.0, 255u8];
            for i in 0..n {
                let off = row_off + i * 4;
                buf[off..off + 4].copy_from_slice(&pat);
            }
            continue;
        }
        let fy = py as f32 + 0.5;
        for px in x0..x1 {
            if px >= rc.x + r_i && px < rc.right() - r_i {
                blend_px(buf, stride, bw, bh, px, py, rgb, 255);
            } else {
                let d = rounded_rect_sdf(px as f32 + 0.5, fy, cx, cy, hx, hy, r);
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    blend_px(buf, stride, bw, bh, px, py, rgb, (cov * 255.0).round() as u8);
                }
            }
        }
    }
}

fn stroke_rounded_rect_clipped(
    surface: &mut ShmSurface,
    rc: IRect,
    radius: f32,
    stroke_w: f32,
    rgb: (u8, u8, u8),
    clip: IRect,
) {
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let pad = stroke_w.ceil() as i32 + 1;
    let x0 = (rc.x - pad).max(clip.x).max(0);
    let y0 = (rc.y - pad).max(clip.y).max(0);
    let x1 = (rc.right() + pad).min(clip.right()).min(bw);
    let y1 = (rc.bottom() + pad).min(clip.bottom()).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let cx = rc.x as f32 + rc.w as f32 * 0.5;
    let cy = rc.y as f32 + rc.h as f32 * 0.5;
    let hx = rc.w as f32 * 0.5;
    let hy = rc.h as f32 * 0.5;
    let half_w = stroke_w * 0.5;
    let r = radius.min(hx).min(hy).max(0.0);
    let corner = (r.ceil() as i32).max(pad) + 2;
    let inner_x0 = rc.x + corner;
    let inner_x1 = rc.right() - corner;
    let inner_y0 = rc.y + corner;
    let inner_y1 = rc.bottom() - corner;
    let stride = surface.width() as usize;
    let buf = surface.pixels_mut();

    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let in_mid_y = py >= inner_y0 && py < inner_y1;
        if in_mid_y && inner_x0 < inner_x1 {
            // Left vertical edge only
            for px in x0..inner_x0.min(x1) {
                let d = rounded_rect_sdf(px as f32 + 0.5, fy, cx, cy, hx, hy, r).abs() - half_w;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    blend_px(buf, stride, bw, bh, px, py, rgb, (cov * 255.0).round() as u8);
                }
            }
            // Right vertical edge only
            for px in inner_x1.max(x0)..x1 {
                let d = rounded_rect_sdf(px as f32 + 0.5, fy, cx, cy, hx, hy, r).abs() - half_w;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    blend_px(buf, stride, bw, bh, px, py, rgb, (cov * 255.0).round() as u8);
                }
            }
            continue;
        }
        for px in x0..x1 {
            let d = rounded_rect_sdf(px as f32 + 0.5, fy, cx, cy, hx, hy, r).abs() - half_w;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(buf, stride, bw, bh, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

fn draw_aa_circle(
    surface: &mut ShmSurface,
    cx: f32,
    cy: f32,
    r: f32,
    rgb: (u8, u8, u8),
    clip: IRect,
) {
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let x0 = ((cx - r - 1.5).floor() as i32).max(clip.x).max(0);
    let y0 = ((cy - r - 1.5).floor() as i32).max(clip.y).max(0);
    let x1 = ((cx + r + 1.5).ceil() as i32).min(clip.right()).min(bw);
    let y1 = ((cy + r + 1.5).ceil() as i32).min(clip.bottom()).min(bh);
    let stride = surface.width() as usize;
    let buf = surface.pixels_mut();
    for py in y0..y1 {
        let dy = py as f32 + 0.5 - cy;
        for px in x0..x1 {
            let dx = px as f32 + 0.5 - cx;
            let cov = (r + 0.5 - dx.hypot(dy)).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(buf, stride, bw, bh, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

fn draw_aa_ring(
    surface: &mut ShmSurface,
    cx: f32,
    cy: f32,
    r: f32,
    thickness: f32,
    rgb: (u8, u8, u8),
    clip: IRect,
) {
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let pad = r + thickness + 1.5;
    let x0 = ((cx - pad).floor() as i32).max(clip.x).max(0);
    let y0 = ((cy - pad).floor() as i32).max(clip.y).max(0);
    let x1 = ((cx + pad).ceil() as i32).min(clip.right()).min(bw);
    let y1 = ((cy + pad).ceil() as i32).min(clip.bottom()).min(bh);
    let half_t = thickness * 0.5;
    let stride = surface.width() as usize;
    let buf = surface.pixels_mut();
    for py in y0..y1 {
        let dy = py as f32 + 0.5 - cy;
        for px in x0..x1 {
            let dx = px as f32 + 0.5 - cx;
            let d = (dx.hypot(dy) - r).abs() - half_t;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(buf, stride, bw, bh, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_aa_segment(
    surface: &mut ShmSurface,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    thickness: f32,
    rgb: (u8, u8, u8),
    clip: IRect,
) {
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let pad = thickness + 1.5;
    let x0 = (ax.min(bx) - pad).floor() as i32;
    let y0 = (ay.min(by) - pad).floor() as i32;
    let x1 = (ax.max(bx) + pad).ceil() as i32;
    let y1 = (ay.max(by) + pad).ceil() as i32;
    let x0 = x0.max(clip.x).max(0);
    let y0 = y0.max(clip.y).max(0);
    let x1 = x1.min(clip.right()).min(bw);
    let y1 = y1.min(clip.bottom()).min(bh);
    let vx = bx - ax;
    let vy = by - ay;
    let len2 = (vx * vx + vy * vy).max(1e-6);
    let half_t = thickness * 0.5;
    let stride = surface.width() as usize;
    let buf = surface.pixels_mut();
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let t = (((fx - ax) * vx + (fy - ay) * vy) / len2).clamp(0.0, 1.0);
            let dx = fx - (ax + t * vx);
            let dy = fy - (ay + t * vy);
            let d = dx.hypot(dy) - half_t;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_px(buf, stride, bw, bh, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// Three crisp horizontal dots (`...`) matching `nav-more.svg` centered at `(cx, cy)`.
fn draw_more_glyph(surface: &mut ShmSurface, cx: f32, cy: f32, scale: f32, rgb: (u8, u8, u8), clip: IRect) {
    let r = (0.85 * scale).max(0.9);
    let step = 3.6 * scale;
    draw_aa_circle(surface, cx - step, cy, r, rgb, clip);
    draw_aa_circle(surface, cx, cy, r, rgb, clip);
    draw_aa_circle(surface, cx + step, cy, r, rgb, clip);
}

/// Upright outline pushpin matching `act-pin.svg` in `py_dark.png`/`py_light.png`.
/// Vertical centre of the pin mark under the "..." button.  Tall cards keep it 14 logical px
/// below the button; one-line cards (40 logical px) have no room there, so the mark sits at
/// the bottom of the card instead of spilling into the gap and under the next card.
pub fn pin_mark_cy(rc: IRect, mr: IRect, scale: f32) -> f32 {
    let below_button = mr.bottom() as f32 + 14.0 * scale;
    let inside_card = rc.bottom() as f32 - 10.0 * scale;
    below_button.min(inside_card)
}

fn draw_pin_glyph(surface: &mut ShmSurface, cx: f32, cy: f32, scale: f32, rgb: (u8, u8, u8), clip: IRect) {
    let t = (0.85 * scale).max(0.9);
    let top_y = cy - 4.8 * scale;
    let mid_y = cy + 0.2 * scale;
    let flange_y = cy + 1.4 * scale;
    let tip_y = cy + 5.2 * scale;
    let top_hw = 2.6 * scale;
    let neck_hw = 1.6 * scale;
    let flange_hw = 3.5 * scale;
    // Top cap
    draw_aa_segment(surface, cx - top_hw, top_y, cx + top_hw, top_y, t, rgb, clip);
    // Tapered body sides
    draw_aa_segment(surface, cx - neck_hw, top_y, cx - neck_hw, mid_y, t, rgb, clip);
    draw_aa_segment(surface, cx + neck_hw, top_y, cx + neck_hw, mid_y, t, rgb, clip);
    draw_aa_segment(surface, cx - neck_hw, mid_y, cx - flange_hw, flange_y, t, rgb, clip);
    draw_aa_segment(surface, cx + neck_hw, mid_y, cx + flange_hw, flange_y, t, rgb, clip);
    // Wide base flange
    draw_aa_segment(surface, cx - flange_hw, flange_y, cx + flange_hw, flange_y, t, rgb, clip);
    // Vertical needle down
    draw_aa_segment(surface, cx, flange_y, cx, tip_y, t, rgb, clip);
}

/// Crisp magnifying glass matching `G_SEARCH` in header filter mode.
fn draw_search_glyph(surface: &mut ShmSurface, cx: f32, cy: f32, scale: f32, rgb: (u8, u8, u8), clip: IRect) {
    let t = (1.3 * scale).max(1.0);
    let r = 4.0 * scale;
    let ox = cx - 1.2 * scale;
    let oy = cy - 1.2 * scale;
    draw_aa_ring(surface, ox, oy, r, t, rgb, clip);
    let off = r * 0.72;
    draw_aa_segment(
        surface,
        ox + off,
        oy + off,
        cx + 4.8 * scale,
        cy + 4.8 * scale,
        t,
        rgb,
        clip,
    );
}

/// Crisp outline document icon with folded top-right corner (16 logical px) matching `py_dark.png`.
fn draw_file_glyph(surface: &mut ShmSurface, x: i32, y: i32, size: i32, scale: f32, rgb: (u8, u8, u8), clip: IRect) {
    let t = (1.2 * scale).max(1.0);
    let x0 = x as f32 + 2.5 * scale;
    let y0 = y as f32 + 1.0 * scale;
    let x1 = (x + size) as f32 - 2.5 * scale;
    let y1 = (y + size) as f32 - 1.0 * scale;
    let fold = 3.6 * scale;
    // Left, bottom, right (below fold), top (left of fold)
    draw_aa_segment(surface, x0, y0, x0, y1, t, rgb, clip);
    draw_aa_segment(surface, x0, y1, x1, y1, t, rgb, clip);
    draw_aa_segment(surface, x1, y1, x1, y0 + fold, t, rgb, clip);
    draw_aa_segment(surface, x0, y0, x1 - fold, y0, t, rgb, clip);
    // Fold diagonal + inner corner
    draw_aa_segment(surface, x1 - fold, y0, x1, y0 + fold, t, rgb, clip);
    draw_aa_segment(surface, x1 - fold, y0, x1 - fold, y0 + fold, t, rgb, clip);
    draw_aa_segment(surface, x1 - fold, y0 + fold, x1, y0 + fold, t, rgb, clip);
}

/// Crisp outline folder icon (16 logical px) for directory entries in Files cards.
fn draw_folder_glyph(surface: &mut ShmSurface, x: i32, y: i32, size: i32, scale: f32, rgb: (u8, u8, u8), clip: IRect) {
    let t = (1.2 * scale).max(1.0);
    let x0 = x as f32 + 1.2 * scale;
    let y0 = y as f32 + 2.5 * scale;
    let x1 = (x + size) as f32 - 1.2 * scale;
    let y1 = (y + size) as f32 - 2.0 * scale;
    let tab_x = x0 + 5.0 * scale;
    let tab_y = y0 + 2.2 * scale;
    draw_aa_segment(surface, x0, y0, x0, y1, t, rgb, clip);
    draw_aa_segment(surface, x0, y1, x1, y1, t, rgb, clip);
    draw_aa_segment(surface, x1, y1, x1, tab_y, t, rgb, clip);
    draw_aa_segment(surface, x0, y0, tab_x, y0, t, rgb, clip);
    draw_aa_segment(surface, tab_x, y0, tab_x + 1.8 * scale, tab_y, t, rgb, clip);
    draw_aa_segment(surface, tab_x + 1.8 * scale, tab_y, x1, tab_y, t, rgb, clip);
}

/// Crisp anti-aliased `×` icon centered at `(cx, cy)` for inline delete / search-clear pills.
fn draw_close_glyph(
    surface: &mut ShmSurface,
    cx: f32,
    cy: f32,
    half_lpx: f32,
    scale: f32,
    rgb: (u8, u8, u8),
    clip: IRect,
) {
    let t = (1.3 * scale).max(1.0);
    let d = half_lpx * scale;
    draw_aa_segment(surface, cx - d, cy - d, cx + d, cy + d, t, rgb, clip);
    draw_aa_segment(surface, cx + d, cy - d, cx - d, cy + d, t, rgb, clip);
}

/// Crisp outline clipboard icon centered at `(cx, cy)` for Modern empty states.
fn draw_clipboard_glyph(
    surface: &mut ShmSurface,
    cx: f32,
    cy: f32,
    scale: f32,
    rgb: (u8, u8, u8),
    clip: IRect,
) {
    let t = (1.3 * scale).max(1.0);
    let bw = 12.0 * scale;
    let bh = 14.0 * scale;
    let x0 = cx - bw * 0.5;
    let x1 = cx + bw * 0.5;
    let y0 = cy - bh * 0.5 + 1.5 * scale;
    let y1 = cy + bh * 0.5 + 1.5 * scale;
    let cw = 5.6 * scale;
    let ch = 3.0 * scale;
    let cx0 = cx - cw * 0.5;
    let cx1 = cx + cw * 0.5;
    let cy0 = y0 - ch * 0.5;
    let cy1 = y0 + ch * 0.5;
    // Top clip
    draw_aa_segment(surface, cx0, cy0, cx1, cy0, t, rgb, clip);
    draw_aa_segment(surface, cx0, cy1, cx1, cy1, t, rgb, clip);
    draw_aa_segment(surface, cx0, cy0, cx0, cy1, t, rgb, clip);
    draw_aa_segment(surface, cx1, cy0, cx1, cy1, t, rgb, clip);
    // Board outline
    draw_aa_segment(surface, x0, y0, cx0 - 1.0 * scale, y0, t, rgb, clip);
    draw_aa_segment(surface, cx1 + 1.0 * scale, y0, x1, y0, t, rgb, clip);
    draw_aa_segment(surface, x0, y0, x0, y1, t, rgb, clip);
    draw_aa_segment(surface, x1, y0, x1, y1, t, rgb, clip);
    draw_aa_segment(surface, x0, y1, x1, y1, t, rgb, clip);
    // Two interior lines
    let lx0 = x0 + 2.8 * scale;
    let lx1 = x1 - 2.8 * scale;
    draw_aa_segment(surface, lx0, y0 + 5.2 * scale, lx1, y0 + 5.2 * scale, t, rgb, clip);
    draw_aa_segment(
        surface,
        lx0,
        y0 + 8.6 * scale,
        lx0 + (lx1 - lx0) * 0.68,
        y0 + 8.6 * scale,
        t,
        rgb,
        clip,
    );
}

/// Format an item's Unix timestamp as a concise relative string (`Just now`, `3m ago`, `2h ago`, `4d ago`).
pub fn format_relative_time(item_time: f64, now_secs: f64) -> String {
    if item_time <= 0.0 || now_secs <= 0.0 {
        return String::new();
    }
    let diff = (now_secs - item_time).max(0.0);
    if diff < 45.0 {
        i18n::tr("Just now").into()
    } else if diff < 3600.0 {
        let mins = ((diff / 60.0).round() as u64).max(1);
        format!("{mins}m ago")
    } else if diff < 86_400.0 {
        let hrs = (diff / 3600.0).floor() as u64;
        format!("{hrs}h ago")
    } else if diff < 86_400.0 * 30.0 {
        let days = (diff / 86_400.0).floor() as u64;
        format!("{days}d ago")
    } else {
        let months = ((diff / (86_400.0 * 30.0)).floor() as u64).max(1);
        format!("{months}mo ago")
    }
}

/// Draw text strictly clipped vertically to `[clip.y, clip.bottom())`.
#[allow(clippy::too_many_arguments)]
fn draw_text_clipped(
    surface: &mut ShmSurface,
    eng: &mut TextEngine,
    origin_x: i32,
    baseline_y: i32,
    clip_max_x: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color_rgb: (u8, u8, u8),
    clip: IRect,
) {
    let bw = surface.width();
    let bh = surface.height() as i32;
    let y0 = clip.y.max(0).min(bh);
    let y1 = clip.bottom().max(y0).min(bh);
    if y0 >= y1 || bw == 0 {
        return;
    }
    let sub_h = (y1 - y0) as u32;
    let row_bytes = (bw as usize) * 4;
    let start = (y0 as usize) * row_bytes;
    let end = (y1 as usize) * row_bytes;
    let buf = surface.pixels_mut();
    if end <= buf.len() {
        eng.draw_line_bgra(
            &mut buf[start..end],
            bw,
            sub_h,
            origin_x,
            baseline_y - y0,
            clip_max_x.min(clip.right()),
            text,
            logical_px,
            scale,
            role,
            color_rgb,
        );
    }
}

pub struct RenderState<'a> {
    pub store: &'a ClipStore,
    pub layout: &'a PopupLayout,
    pub filter: &'a str,
    pub filter_cursor: usize,
    pub filter_sel: Option<(usize, usize)>,
    pub tab: FilterTab,
    pub selected: usize,
    pub kb_focus: bool,
    pub scroll: i32,
    pub hover: Option<HitTarget>,
    pub pressed: Option<HitTarget>,
    pub sb_hover: bool,
    pub sb_drag: bool,
    pub light: bool,
    pub modern: bool,
    pub accent: &'a str,
    pub now_secs: f64,
}

/// Paint the entire clipboard flyout into `surface` (zero-flicker MIT-SHM full frame).
pub fn render_popup(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    thumbs: &mut ThumbCache,
    _icons: &mut IconLoader,
    st: &RenderState<'_>,
) {
    if st.modern {
        render_popup_modern(surface, text, thumbs, st);
        return;
    }
    let pal = palette(st.light);
    let scale = st.layout.scale;
    let pw = surface.width() as i32;
    let ph = surface.height() as i32;
    let full = IRect::new(0, 0, pw, ph);
    let vp = st.layout.viewport();
    let head_h = sc(HEAD_H, scale);
    let pad = sc(PAD, scale);
    let cp_x = sc(CP_X, scale);
    let cp_y = sc(CP_Y, scale);
    let more_sz = sc(MORE, scale);

    surface.clear(pal.win);

    // 1. Scrollable viewport content (cards or empty state)
    if st.layout.cards.is_empty() {
        if let Some(eng) = text.as_mut() {
            let msg = if st.filter.is_empty() {
                i18n::tr("Nothing here yet")
            } else {
                i18n::tr("No matches")
            };
            let mw = eng.measure_width(msg, 15.0, scale, FontRole::UiRegular);
            let tx = pad + ((pw - 2 * pad - mw) / 2).max(0);
            let ty = eng.optical_baseline_y(
                head_h + sc(22, scale),
                sc(26, scale),
                15.0,
                scale,
                FontRole::UiRegular,
            );
            draw_text_clipped(
                surface,
                eng,
                tx,
                ty,
                pw - pad,
                msg,
                15.0,
                scale,
                FontRole::UiRegular,
                pal.text,
                vp,
            );
            if st.filter.is_empty() {
                let sub = i18n::tr("Copy text, pictures or files and they show up here.");
                let sub_lines = wrap_card_lines(eng, sub, pw - 2 * pad, 12.0, scale, 2);
                let (s_asc, _, s_lh) = eng.line_metrics(12.0, scale, FontRole::UiRegular);
                for (li, ln) in sub_lines.iter().enumerate() {
                    let lw = eng.measure_width(ln, 12.0, scale, FontRole::UiRegular);
                    let sx = pad + ((pw - 2 * pad - lw) / 2).max(0);
                    let sy = head_h + sc(54, scale) + (li as i32) * s_lh + s_asc;
                    draw_text_clipped(
                        surface,
                        eng,
                        sx,
                        sy,
                        pw - pad,
                        ln,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.dim,
                        vp,
                    );
                }
            }
        }
    } else {
        let vis_list = st.layout.visible_indices(st.scroll);
        let mut vis_hint: HashMap<usize, usize> = HashMap::new();
        for (slot, &ci) in vis_list.iter().take(9).enumerate() {
            vis_hint.insert(ci, slot + 1);
        }

        for (i, card) in st.layout.cards.iter().enumerate() {
            let Some(rc) = st.layout.card_rect(i, st.scroll) else {
                continue;
            };
            if rc.bottom() <= vp.y || rc.y >= vp.bottom() {
                continue;
            }
            let Some(it) = st.store.items.get(card.item_idx) else {
                continue;
            };

            let hov = matches!(st.hover, Some(HitTarget::Card(j)) | Some(HitTarget::More(j)) if j == i);
            let down = st.pressed == Some(HitTarget::Card(i)) && st.hover == Some(HitTarget::Card(i));
            let card_bg = if down {
                pal.card_down
            } else if hov {
                pal.card_hover
            } else {
                pal.card
            };

            // Rounded card background (4 logical px radius)
            fill_rounded_rect_clipped(surface, rc, 4.0 * scale, card_bg, vp);

            // Keyboard focus ring (2.0 logical px stroke, inset 1 logical px, radius 3.5 logical)
            if i == st.selected && st.kb_focus {
                let inset = sc(1, scale).max(1);
                let frc = IRect::new(
                    rc.x + inset,
                    rc.y + inset,
                    (rc.w - 2 * inset).max(1),
                    (rc.h - 2 * inset).max(1),
                );
                stroke_rounded_rect_clipped(surface, frc, 3.5 * scale, 2.0 * scale, pal.focus, vp);
            }

            let mr = st.layout.more_rect(rc);
            let x0 = rc.x + cp_x;
            let y0 = rc.y + cp_y;
            let tw = (rc.w - cp_x - more_sz - sc(4, scale)).max(sc(40, scale));

            match it.kind {
                ItemKind::Text => {
                    if let Some(eng) = text.as_mut() {
                        let (asc, _, ls) = eng.line_metrics(14.0, scale, FontRole::UiRegular);
                        for (n, line) in card.lines.iter().enumerate() {
                            draw_text_clipped(
                                surface,
                                eng,
                                x0,
                                y0 + (n as i32) * ls + asc,
                                x0 + tw,
                                line,
                                14.0,
                                scale,
                                FontRole::UiRegular,
                                pal.text,
                                vp,
                            );
                        }
                    }
                }
                ItemKind::Image => {
                    let dw = card.thumb_w;
                    let dh = card.thumb_h;
                    if let Some(decoded) = thumbs.get_or_load(st.store, it) {
                        // Clip thumbnail to viewport cleanly by painting directly if inside viewport,
                        // or cropping rows to vp.
                        let tx0 = x0;
                        let ty0 = y0;
                        if ty0 >= vp.y && ty0 + dh as i32 <= vp.bottom() {
                            surface.blit_bgra_scaled(
                                &decoded.bgra,
                                decoded.w,
                                decoded.h,
                                tx0,
                                ty0,
                                dw,
                                dh,
                                decoded.has_alpha,
                            );
                        } else {
                            // Partial vertical clip: copy scaled into temporary slice rows inside vp
                            blit_bgra_clipped(
                                surface,
                                &decoded.bgra,
                                decoded.w,
                                decoded.h,
                                tx0,
                                ty0,
                                dw,
                                dh,
                                decoded.has_alpha,
                                vp,
                            );
                        }
                    } else {
                        let rx0 = x0.max(vp.x);
                        let ry0 = y0.max(vp.y);
                        let rx1 = (x0 + dw as i32).min(vp.right());
                        let ry1 = (y0 + dh as i32).min(vp.bottom());
                        if rx0 < rx1 && ry0 < ry1 {
                            surface.fill_rect(rx0, ry0, rx1 - rx0, ry1 - ry0, pal.thumb_bg);
                        }
                    }
                }
                ItemKind::Files => {
                    let row_h = sc(ROW_H, scale);
                    let icon_px = sc(ICON_SZ, scale);
                    let text_x = x0 + icon_px + sc(8, scale);
                    let text_w = (tw - icon_px - sc(8, scale)).max(sc(20, scale));
                    for (n, path) in it.files.iter().take(FILE_ROWS).enumerate() {
                        let ry = y0 + (n as i32) * row_h;
                        let iy = ry + (row_h - icon_px) / 2;
                        if path.ends_with('/') {
                            draw_folder_glyph(surface, x0, iy, icon_px, scale, pal.dim, vp);
                        } else {
                            draw_file_glyph(surface, x0, iy, icon_px, scale, pal.dim, vp);
                        }
                        let base = path
                            .trim_end_matches('/')
                            .rsplit('/')
                            .next()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(path.as_str());
                        if let Some(eng) = text.as_mut() {
                            let elided =
                                elide_middle(eng, base, text_w, 14.0, scale, FontRole::UiRegular);
                            let base_y =
                                eng.optical_baseline_y(ry, row_h, 14.0, scale, FontRole::UiRegular);
                            draw_text_clipped(
                                surface,
                                eng,
                                text_x,
                                base_y,
                                text_x + text_w,
                                &elided,
                                14.0,
                                scale,
                                FontRole::UiRegular,
                                pal.text,
                                vp,
                            );
                        }
                    }
                    let extra = it.files.len().saturating_sub(FILE_ROWS);
                    if let Some(joined) = file_card_note(extra, it.cut) {
                        if let Some(eng) = text.as_mut() {
                            let (asc, _, _) = eng.line_metrics(12.0, scale, FontRole::UiRegular);
                            let ny = y0
                                + (it.files.len().min(FILE_ROWS) as i32) * row_h
                                + sc(2, scale)
                                + asc;
                            draw_text_clipped(
                                surface,
                                eng,
                                text_x,
                                ny,
                                text_x + text_w,
                                &joined,
                                12.0,
                                scale,
                                FontRole::UiRegular,
                                pal.dim,
                                vp,
                            );
                        }
                    }
                }
            }

            // "..." button
            if st.hover == Some(HitTarget::More(i)) {
                let bg = if st.pressed == Some(HitTarget::More(i)) {
                    pal.btn_down
                } else {
                    pal.btn_hover
                };
                let rx0 = mr.x.max(vp.x);
                let ry0 = mr.y.max(vp.y);
                let rx1 = mr.right().min(vp.right());
                let ry1 = mr.bottom().min(vp.bottom());
                if rx0 < rx1 && ry0 < ry1 {
                    surface.fill_rect(rx0, ry0, rx1 - rx0, ry1 - ry0, bg);
                }
            }
            let mcx = mr.x as f32 + mr.w as f32 * 0.5;
            let mcy = mr.y as f32 + mr.h as f32 * 0.5;
            draw_more_glyph(surface, mcx, mcy, scale, pal.text, vp);

            // Pin icon below "..." when pinned
            if it.pinned {
                draw_pin_glyph(surface, mcx, pin_mark_cy(rc, mr, scale), scale, pal.dim, vp);
            }

            // Quick-paste number hint (1..9) in bottom-right corner
            if let Some(&slot_num) = vis_hint.get(&i) {
                if let Some(eng) = text.as_mut() {
                    let s_num = slot_label(slot_num);
                    let nw = eng.measure_width(&s_num, 12.0, scale, FontRole::UiRegular);
                    let nx_box = if it.pinned && rc.h < sc(64, scale) {
                        mr.x - sc(12, scale)
                    } else {
                        rc.right() - sc(14, scale)
                    };
                    let ny_box = rc.bottom() - sc(18, scale);
                    let box_w = sc(12, scale);
                    let box_h = sc(16, scale);
                    let base_y =
                        eng.optical_baseline_y(ny_box, box_h, 12.0, scale, FontRole::UiRegular);
                    let hint_rgb = mix_rgb(card_bg, pal.dim, 170.0 / 255.0);
                    draw_text_clipped(
                        surface,
                        eng,
                        nx_box + (box_w - nw) / 2,
                        base_y,
                        rc.right(),
                        &s_num,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        hint_rgb,
                        vp,
                    );
                }
            }
        }
    }

    // 2. Header (cleanly over solid `pal.win`)
    surface.fill_rect(0, 0, pw, head_h, pal.win);
    let cr = st.layout.clear_rect;
    if st.filter.is_empty() {
        if let Some(eng) = text.as_mut() {
            let base_y = eng.optical_baseline_y(0, head_h, 15.0, scale, FontRole::UiRegular);
            surface.draw_text(
                eng,
                pad + sc(2, scale),
                base_y,
                cr.x - sc(4, scale),
                i18n::tr("Clipboard"),
                15.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }
    } else {
        draw_search_glyph(
            surface,
            (pad + sc(8, scale)) as f32,
            head_h as f32 * 0.5,
            scale,
            pal.dim,
            full,
        );
        if let Some(eng) = text.as_mut() {
            let tx = pad + sc(22, scale);
            let right_x = cr.x - sc(6, scale);
            draw_filter_text_with_sel(
                surface,
                eng,
                tx,
                0,
                head_h,
                right_x,
                st.filter,
                st.filter_cursor,
                st.filter_sel,
                15.0,
                scale,
                pal.text,
                pal.focus,
                (255, 255, 255),
                pal.text,
            );
        }
    }

    // Header right link: "Clear all" / "Restore"
    if st.hover == Some(HitTarget::Clear) && st.layout.header_enabled {
        let bg = if st.pressed == Some(HitTarget::Clear) {
            pal.btn_down
        } else {
            pal.card_hover
        };
        surface.fill_rect(cr.x, cr.y, cr.w, cr.h, bg);
    }
    if let Some(eng) = text.as_mut() {
        let lw = eng.measure_width(st.layout.header_label, 13.0, scale, FontRole::UiRegular);
        let base_y = eng.optical_baseline_y(cr.y, cr.h, 13.0, scale, FontRole::UiRegular);
        surface.draw_text(
            eng,
            cr.x + (cr.w - lw) / 2,
            base_y,
            cr.right(),
            st.layout.header_label,
            13.0,
            scale,
            FontRole::UiRegular,
            if st.layout.header_enabled {
                pal.text
            } else {
                pal.disabled
            },
        );
    }

    // 3. Scrollbar (thin when idle, wider + track when hovered or dragged)
    let sb_active = st.sb_hover || st.sb_drag;
    if let Some((track, thumb)) = st.layout.scrollbar_rects(st.scroll, sb_active) {
        if sb_active {
            surface.fill_rect(track.x, track.y, track.w, track.h, pal.sb_track);
            surface.fill_rect(
                thumb.x,
                thumb.y,
                thumb.w,
                thumb.h,
                if st.sb_drag { pal.sb_drag } else { pal.sb_hover },
            );
        } else {
            surface.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, pal.scroll);
        }
    }

    // 4. Outer 1-logical-px window frame border
    surface.stroke_rect(0, 0, pw, ph, sc(1, scale).max(1), pal.frame);
}

/// Paint the Modern (`C6 — Titanium Neon`) floating clipboard flyout into `surface`.
fn render_popup_modern(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    thumbs: &mut ThumbCache,
    st: &RenderState<'_>,
) {
    let tok = ModernTokens::from_mode_accent(st.light, st.accent);
    let scale = st.layout.scale;
    let pw = surface.width() as i32;
    let ph = surface.height() as i32;
    let full = IRect::new(0, 0, pw, ph);
    let vp = st.layout.viewport();
    let head_h = st.layout.head_h;
    let title_h = sc(MOD_TITLE_H, scale);
    let pad = sc(PAD, scale);
    let bw = sc(1, scale).max(1);
    let win_r = ModernTokens::radius_px(tok.r_window, pw, ph, scale);

    surface.clear(tok.canvas);

    // 1. Scrollable viewport content (elevated 12 lpx clip cards or empty-state card)
    if st.layout.cards.is_empty() {
        let ew = (pw - 2 * pad).max(sc(120, scale));
        let eh = sc(126, scale);
        let ex = pad;
        let ey = head_h + sc(8, scale);
        draw_card(surface, ex, ey, ew, eh, scale, &tok);

        let badge_d = sc(34, scale);
        let bx = ex + (ew - badge_d) / 2;
        let by = ey + sc(16, scale);
        fill_rounded_rect(surface, bx, by, badge_d, badge_d, badge_d / 2, tok.accent_soft);
        let icx = bx as f32 + badge_d as f32 * 0.5;
        let icy = by as f32 + badge_d as f32 * 0.5;
        if st.filter.is_empty() {
            draw_clipboard_glyph(surface, icx, icy, scale, tok.accent, vp);
        } else {
            draw_search_glyph(surface, icx, icy, scale, tok.accent, vp);
        }

        if let Some(eng) = text.as_mut() {
            let (headline, subtitle) = if !st.filter.is_empty() {
                (
                    i18n::tr("No matching clips"),
                    i18n::tr("Try a different search term or clear the filter."),
                )
            } else {
                match st.tab {
                    FilterTab::Pinned => (
                        i18n::tr("No pinned items"),
                        i18n::tr("Click the pin pill on any clip to keep it here."),
                    ),
                    FilterTab::Images => (
                        i18n::tr("No images yet"),
                        i18n::tr("Screenshots and copied pictures appear here."),
                    ),
                    FilterTab::Files => (
                        i18n::tr("No copied files"),
                        i18n::tr("Files copied from your file manager appear here."),
                    ),
                    FilterTab::All => (
                        i18n::tr("Nothing here yet"),
                        i18n::tr("Copy text, pictures or files and they show up here."),
                    ),
                }
            };
            let mw = eng.measure_width(headline, 14.0, scale, FontRole::UiBold);
            let (asc, _, lh) = eng.line_metrics(14.0, scale, FontRole::UiBold);
            let tx = ex + ((ew - mw) / 2).max(sc(8, scale));
            let ty = by + badge_d + sc(10, scale) + asc;
            draw_text_clipped(
                surface,
                eng,
                tx,
                ty,
                ex + ew - sc(8, scale),
                headline,
                14.0,
                scale,
                FontRole::UiBold,
                tok.text,
                vp,
            );
            let sub_lines = wrap_card_lines(eng, subtitle, ew - sc(24, scale), 11.5, scale, 2);
            let (s_asc, _, s_lh) = eng.line_metrics(11.5, scale, FontRole::UiRegular);
            let sub_top = by + badge_d + sc(14, scale) + lh;
            for (li, ln) in sub_lines.iter().enumerate() {
                let lw = eng.measure_width(ln, 11.5, scale, FontRole::UiRegular);
                let sx = ex + ((ew - lw) / 2).max(sc(8, scale));
                draw_text_clipped(
                    surface,
                    eng,
                    sx,
                    sub_top + (li as i32) * s_lh + s_asc,
                    ex + ew - sc(8, scale),
                    ln,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                    vp,
                );
            }
        }
    } else {
        let vis_list = st.layout.visible_indices(st.scroll);
        let mut vis_hint: HashMap<usize, usize> = HashMap::new();
        for (slot, &ci) in vis_list.iter().take(9).enumerate() {
            vis_hint.insert(ci, slot + 1);
        }

        let cp_l = sc(MOD_CP_L, scale);
        let cp_r = sc(MOD_CP_R, scale);
        let cp_t = sc(MOD_CP_T, scale);
        let meta_h = sc(MOD_META_H, scale);
        let meta_gap = sc(MOD_META_GAP, scale);

        for (i, card) in st.layout.cards.iter().enumerate() {
            let Some(rc) = st.layout.card_rect(i, st.scroll) else {
                continue;
            };
            if rc.bottom() <= vp.y || rc.y >= vp.bottom() {
                continue;
            }
            let Some(it) = st.store.items.get(card.item_idx) else {
                continue;
            };

            let card_hov = matches!(
                st.hover,
                Some(
                    HitTarget::Card(j)
                        | HitTarget::Pin(j)
                        | HitTarget::Delete(j)
                        | HitTarget::More(j)
                ) if j == i
            );
            let card_sel = i == st.selected && st.kb_focus;
            let card_down =
                st.pressed == Some(HitTarget::Card(i)) && st.hover == Some(HitTarget::Card(i));

            let card_bg = if card_down {
                mix_rgb(tok.hover, tok.accent, 0.16)
            } else if card_hov {
                tok.hover
            } else if card_sel {
                if tok.is_light {
                    mix_rgb(tok.card, tok.accent, 0.05)
                } else {
                    tok.card2
                }
            } else {
                tok.card
            };
            let border_col = if card_down {
                tok.accent
            } else if card_sel {
                mix_rgb(tok.border_strong, tok.accent, 0.72)
            } else if card_hov {
                tok.border_strong
            } else {
                tok.border
            };

            let card_r = ModernTokens::radius_px(tok.r_card, rc.w, rc.h, scale);
            let fully_in_vp = rc.y >= vp.y && rc.bottom() <= vp.bottom();
            if !card_hov && !card_sel && !card_down && fully_in_vp {
                draw_card(surface, rc.x, rc.y, rc.w, rc.h, scale, &tok);
            } else {
                let half_bw = bw / 2;
                let bd_rc = IRect::new(
                    rc.x + half_bw,
                    rc.y + half_bw,
                    (rc.w - 2 * half_bw).max(1),
                    (rc.h - 2 * half_bw).max(1),
                );
                let bd_r = (card_r - half_bw).max(0) as f32;
                fill_rounded_rect_clipped(surface, rc, card_r as f32, card_bg, vp);
                stroke_rounded_rect_clipped(surface, bd_rc, bd_r, bw as f32, border_col, vp);
            }

            // Crisp left accent bar on selected or hovered card
            if card_sel || card_hov {
                let bar_w = sc(tok.accent_bar_w, scale).max(2);
                let bar_inset_y = sc(10, scale).min(rc.h / 4);
                let bar_rc = IRect::new(
                    rc.x + sc(3, scale),
                    rc.y + bar_inset_y,
                    bar_w,
                    (rc.h - 2 * bar_inset_y).max(sc(12, scale)),
                );
                fill_rounded_rect_clipped(surface, bar_rc, bar_w as f32 * 0.5, tok.accent, vp);
            }

            // Top metadata pills & relative timestamp
            let pr = st.layout.pin_rect(rc);
            let dr = st.layout.delete_rect(rc);
            let mr = st.layout.more_rect(rc);
            let meta_y = rc.y + cp_t;
            let meta_max_x = pr.x - sc(6, scale);
            let mut mx = rc.x + cp_l;

            // Quick-paste 1..9 keycap badge
            if let Some(&slot_num) = vis_hint.get(&i) {
                let badge_s = slot_label(slot_num);
                let bsz = sc(18, scale);
                let brc = IRect::new(mx, meta_y + (meta_h - bsz) / 2, bsz, bsz);
                if brc.right() <= meta_max_x {
                    let b_bg = if card_sel { tok.accent_soft } else { tok.card2 };
                    let b_bd = if card_sel { tok.accent } else { tok.border };
                    let b_fg = if card_sel { tok.accent } else { tok.muted };
                    let br = sc(5, scale) as f32;
                    fill_rounded_rect_clipped(surface, brc, br, b_bg, vp);
                    stroke_rounded_rect_clipped(surface, brc, br, bw as f32, b_bd, vp);
                    if let Some(eng) = text.as_mut() {
                        let nw = eng.measure_width(&badge_s, 10.0, scale, FontRole::UiBold);
                        let base_y =
                            eng.optical_baseline_y(brc.y, brc.h, 10.0, scale, FontRole::UiBold);
                        draw_text_clipped(
                            surface,
                            eng,
                            brc.x + (brc.w - nw) / 2,
                            base_y,
                            brc.right(),
                            &badge_s,
                            10.0,
                            scale,
                            FontRole::UiBold,
                            b_fg,
                            vp,
                        );
                    }
                    mx += bsz + sc(5, scale);
                }
            }

            // Type pill ("Text" | "Image" | "Files")
            let (type_lbl, type_bg, type_fg) = match it.kind {
                ItemKind::Text => (
                    i18n::tr("Text"),
                    if tok.is_light {
                        tok.card2
                    } else {
                        mix_rgb(card_bg, tok.text, 0.08)
                    },
                    tok.muted,
                ),
                ItemKind::Image => (i18n::tr("Image"), mix_rgb(card_bg, tok.accent, 0.18), tok.accent),
                ItemKind::Files => (i18n::tr("Files"), mix_rgb(card_bg, tok.warning, 0.18), tok.warning),
            };
            if let Some(eng) = text.as_mut() {
                let lw = eng.measure_width(type_lbl, 10.5, scale, FontRole::UiBold);
                let pw_pill = lw + sc(12, scale);
                let ph_pill = sc(18, scale);
                let prc = IRect::new(mx, meta_y + (meta_h - ph_pill) / 2, pw_pill, ph_pill);
                if prc.right() <= meta_max_x {
                    fill_rounded_rect_clipped(surface, prc, ph_pill as f32 * 0.5, type_bg, vp);
                    let base_y =
                        eng.optical_baseline_y(prc.y, prc.h, 10.5, scale, FontRole::UiBold);
                    draw_text_clipped(
                        surface,
                        eng,
                        prc.x + (prc.w - lw) / 2,
                        base_y,
                        prc.right(),
                        type_lbl,
                        10.5,
                        scale,
                        FontRole::UiBold,
                        type_fg,
                        vp,
                    );
                    mx += pw_pill + sc(5, scale);
                }
            }

            // "Pinned" pill when pinned
            if it.pinned {
                if let Some(eng) = text.as_mut() {
                    let plbl = i18n::tr("Pinned");
                    let lw = eng.measure_width(plbl, 10.5, scale, FontRole::UiBold);
                    let pw_pill = lw + sc(12, scale);
                    let ph_pill = sc(18, scale);
                    let prc = IRect::new(mx, meta_y + (meta_h - ph_pill) / 2, pw_pill, ph_pill);
                    if prc.right() <= meta_max_x {
                        let pr_f = ph_pill as f32 * 0.5;
                        fill_rounded_rect_clipped(surface, prc, pr_f, tok.accent_soft, vp);
                        stroke_rounded_rect_clipped(
                            surface,
                            prc,
                            pr_f,
                            bw as f32,
                            mix_rgb(tok.border, tok.accent, 0.5),
                            vp,
                        );
                        let base_y =
                            eng.optical_baseline_y(prc.y, prc.h, 10.5, scale, FontRole::UiBold);
                        draw_text_clipped(
                            surface,
                            eng,
                            prc.x + (prc.w - lw) / 2,
                            base_y,
                            prc.right(),
                            plbl,
                            10.5,
                            scale,
                            FontRole::UiBold,
                            tok.accent,
                            vp,
                        );
                        mx += pw_pill + sc(6, scale);
                    }
                }
            }

            // Relative timestamp (+ image dimensions when space fits)
            if mx + sc(24, scale) < meta_max_x {
                let rel = format_relative_time(it.time, st.now_secs);
                let avail = meta_max_x - mx;
                if let Some(eng) = text.as_mut() {
                    let meta_str = if it.kind == ItemKind::Image && it.w > 0 && it.h > 0 {
                        let full_m = if rel.is_empty() {
                            format!("{}×{}", it.w, it.h)
                        } else {
                            format!("{}×{} · {rel}", it.w, it.h)
                        };
                        if eng.measure_width(&full_m, 11.0, scale, FontRole::UiRegular) <= avail {
                            full_m
                        } else {
                            rel
                        }
                    } else {
                        rel
                    };
                    if !meta_str.is_empty() {
                        let elided = eng.elide_right(
                            &meta_str,
                            avail,
                            11.0,
                            scale,
                            FontRole::UiRegular,
                        );
                        let base_y = eng.optical_baseline_y(
                            meta_y,
                            meta_h,
                            11.0,
                            scale,
                            FontRole::UiRegular,
                        );
                        draw_text_clipped(
                            surface,
                            eng,
                            mx,
                            base_y,
                            meta_max_x,
                            &elided,
                            11.0,
                            scale,
                            FontRole::UiRegular,
                            tok.muted,
                            vp,
                        );
                    }
                }
            }

            // Inline rounded pill action buttons: Pin, Delete (×), More (⋯)
            let show_pills = card_hov || card_sel;
            let pill_r = pr.h as f32 * 0.5;

            // Pin pill
            let pin_hov = st.hover == Some(HitTarget::Pin(i));
            let pin_down = st.pressed == Some(HitTarget::Pin(i)) && pin_hov;
            let pin_cx = pr.x as f32 + pr.w as f32 * 0.5;
            let pin_cy = pr.y as f32 + pr.h as f32 * 0.5;
            if show_pills || pin_hov || it.pinned {
                let bg = if pin_down {
                    tok.accent
                } else if pin_hov {
                    if it.pinned {
                        tok.accent
                    } else {
                        tok.accent_soft
                    }
                } else if it.pinned {
                    tok.accent_soft
                } else {
                    tok.card2
                };
                let bd = if pin_hov || it.pinned {
                    tok.accent
                } else {
                    tok.border
                };
                let fg = if pin_down || (pin_hov && it.pinned) {
                    tok.accent_ink
                } else if it.pinned || pin_hov {
                    tok.accent
                } else {
                    tok.muted
                };
                fill_rounded_rect_clipped(surface, pr, pill_r, bg, vp);
                stroke_rounded_rect_clipped(surface, pr, pill_r, bw as f32, bd, vp);
                draw_pin_glyph(surface, pin_cx, pin_cy, scale * 0.86, fg, vp);
            } else {
                draw_pin_glyph(
                    surface,
                    pin_cx,
                    pin_cy,
                    scale * 0.86,
                    mix_rgb(card_bg, tok.muted, 0.42),
                    vp,
                );
            }

            // Delete (×) pill
            let del_hov = st.hover == Some(HitTarget::Delete(i));
            let del_down = st.pressed == Some(HitTarget::Delete(i)) && del_hov;
            let del_cx = dr.x as f32 + dr.w as f32 * 0.5;
            let del_cy = dr.y as f32 + dr.h as f32 * 0.5;
            if show_pills || del_hov {
                let bg = if del_down {
                    tok.danger
                } else if del_hov {
                    mix_rgb(tok.card2, tok.danger, 0.26)
                } else {
                    tok.card2
                };
                let bd = if del_hov || del_down {
                    tok.danger
                } else {
                    tok.border
                };
                let fg = if del_down {
                    (255, 255, 255)
                } else if del_hov {
                    tok.danger
                } else {
                    tok.muted
                };
                fill_rounded_rect_clipped(surface, dr, pill_r, bg, vp);
                stroke_rounded_rect_clipped(surface, dr, pill_r, bw as f32, bd, vp);
                draw_close_glyph(surface, del_cx, del_cy, 3.3, scale, fg, vp);
            } else {
                draw_close_glyph(
                    surface,
                    del_cx,
                    del_cy,
                    3.3,
                    scale,
                    mix_rgb(card_bg, tok.muted, 0.42),
                    vp,
                );
            }

            // More (⋯) pill
            let more_hov = st.hover == Some(HitTarget::More(i));
            let more_down = st.pressed == Some(HitTarget::More(i)) && more_hov;
            let more_cx = mr.x as f32 + mr.w as f32 * 0.5;
            let more_cy = mr.y as f32 + mr.h as f32 * 0.5;
            if show_pills || more_hov {
                let bg = if more_down {
                    tok.border_strong
                } else if more_hov {
                    tok.hover
                } else {
                    tok.card2
                };
                let bd = if more_hov {
                    tok.border_strong
                } else {
                    tok.border
                };
                let fg = if more_hov { tok.text } else { tok.muted };
                fill_rounded_rect_clipped(surface, mr, pill_r, bg, vp);
                stroke_rounded_rect_clipped(surface, mr, pill_r, bw as f32, bd, vp);
                draw_more_glyph(surface, more_cx, more_cy, scale * 0.88, fg, vp);
            } else {
                draw_more_glyph(
                    surface,
                    more_cx,
                    more_cy,
                    scale * 0.88,
                    mix_rgb(card_bg, tok.muted, 0.42),
                    vp,
                );
            }

            // Full-width card content area below metadata bar
            let x0 = rc.x + cp_l;
            let y0 = rc.y + cp_t + meta_h + meta_gap;
            let tw = (rc.w - cp_l - cp_r).max(sc(60, scale));

            match it.kind {
                ItemKind::Text => {
                    if let Some(eng) = text.as_mut() {
                        let (asc, _, ls) = eng.line_metrics(13.5, scale, FontRole::UiRegular);
                        for (n, line) in card.lines.iter().enumerate() {
                            draw_text_clipped(
                                surface,
                                eng,
                                x0,
                                y0 + (n as i32) * ls + asc,
                                x0 + tw,
                                line,
                                13.5,
                                scale,
                                FontRole::UiRegular,
                                tok.text,
                                vp,
                            );
                        }
                    }
                }
                ItemKind::Image => {
                    let dw = card.thumb_w;
                    let dh = card.thumb_h;
                    let trc = IRect::new(x0, y0, dw as i32, dh as i32);
                    let rx0 = trc.x.max(vp.x);
                    let ry0 = trc.y.max(vp.y);
                    let rx1 = trc.right().min(vp.right());
                    let ry1 = trc.bottom().min(vp.bottom());
                    if rx0 < rx1 && ry0 < ry1 {
                        surface.fill_rect(rx0, ry0, rx1 - rx0, ry1 - ry0, tok.card2);
                    }
                    if let Some(decoded) = thumbs.get_or_load(st.store, it) {
                        if y0 >= vp.y && y0 + dh as i32 <= vp.bottom() {
                            surface.blit_bgra_scaled(
                                &decoded.bgra,
                                decoded.w,
                                decoded.h,
                                x0,
                                y0,
                                dw,
                                dh,
                                decoded.has_alpha,
                            );
                        } else {
                            blit_bgra_clipped(
                                surface,
                                &decoded.bgra,
                                decoded.w,
                                decoded.h,
                                x0,
                                y0,
                                dw,
                                dh,
                                decoded.has_alpha,
                                vp,
                            );
                        }
                    }
                    stroke_rounded_rect_clipped(surface, trc, 0.0, bw as f32, tok.border, vp);
                }
                ItemKind::Files => {
                    let row_h = sc(ROW_H, scale);
                    let icon_px = sc(ICON_SZ, scale);
                    let text_x = x0 + icon_px + sc(8, scale);
                    let text_w = (tw - icon_px - sc(8, scale)).max(sc(20, scale));
                    for (n, path) in it.files.iter().take(FILE_ROWS).enumerate() {
                        let ry = y0 + (n as i32) * row_h;
                        let iy = ry + (row_h - icon_px) / 2;
                        if path.ends_with('/') {
                            draw_folder_glyph(surface, x0, iy, icon_px, scale, tok.accent, vp);
                        } else {
                            draw_file_glyph(surface, x0, iy, icon_px, scale, tok.muted, vp);
                        }
                        let base = path
                            .trim_end_matches('/')
                            .rsplit('/')
                            .next()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(path.as_str());
                        if let Some(eng) = text.as_mut() {
                            let elided =
                                elide_middle(eng, base, text_w, 13.5, scale, FontRole::UiRegular);
                            let base_y =
                                eng.optical_baseline_y(ry, row_h, 13.5, scale, FontRole::UiRegular);
                            draw_text_clipped(
                                surface,
                                eng,
                                text_x,
                                base_y,
                                text_x + text_w,
                                &elided,
                                13.5,
                                scale,
                                FontRole::UiRegular,
                                tok.text,
                                vp,
                            );
                        }
                    }
                    let extra = it.files.len().saturating_sub(FILE_ROWS);
                    if let Some(joined) = file_card_note(extra, it.cut) {
                        if let Some(eng) = text.as_mut() {
                            let (asc, _, _) = eng.line_metrics(11.5, scale, FontRole::UiRegular);
                            let ny = y0
                                + (it.files.len().min(FILE_ROWS) as i32) * row_h
                                + sc(2, scale)
                                + asc;
                            draw_text_clipped(
                                surface,
                                eng,
                                text_x,
                                ny,
                                text_x + text_w,
                                &joined,
                                11.5,
                                scale,
                                FontRole::UiRegular,
                                tok.muted,
                                vp,
                            );
                        }
                    }
                }
            }
        }
    }

    // 2. Sticky Modern Header over solid `tok.canvas`
    surface.fill_rect(0, 0, pw, head_h, tok.canvas);

    // Row 1: Bold "Clipboard" title + item count badge + sleek Clear all / Restore pill
    let cr = st.layout.clear_rect;
    if let Some(eng) = text.as_mut() {
        let title_x = pad + sc(2, scale);
        let title_base = eng.optical_baseline_y(0, title_h, 15.5, scale, FontRole::UiBold);
        let tw_title = surface.draw_text(
            eng,
            title_x,
            title_base,
            cr.x - sc(8, scale),
            i18n::tr("Clipboard"),
            15.5,
            scale,
            FontRole::UiBold,
            tok.text,
        );
        let count_s = if st.layout.cards.len() == st.store.items.len() {
            st.store.items.len().to_string()
        } else {
            format!("{}/{}", st.layout.cards.len(), st.store.items.len())
        };
        let cw_txt = eng.measure_width(&count_s, 11.0, scale, FontRole::UiBold);
        let badge_w = cw_txt + sc(14, scale);
        let badge_h = sc(20, scale);
        let badge_x = title_x + tw_title + sc(8, scale);
        if badge_x + badge_w < cr.x - sc(8, scale) {
            let badge_y = (title_h - badge_h) / 2;
            let br = ModernTokens::radius_px(tok.r_pill, badge_w, badge_h, scale);
            fill_rounded_rect(surface, badge_x, badge_y, badge_w, badge_h, br, tok.card2);
            stroke_rounded_rect(surface, badge_x, badge_y, badge_w, badge_h, br, bw, tok.border);
            let badge_base =
                eng.optical_baseline_y(badge_y, badge_h, 11.0, scale, FontRole::UiBold);
            surface.draw_text(
                eng,
                badge_x + (badge_w - cw_txt) / 2,
                badge_base,
                badge_x + badge_w,
                &count_s,
                11.0,
                scale,
                FontRole::UiBold,
                tok.muted,
            );
        }
    }

    // Full-pill Clear all / Restore button
    let clear_hov = st.hover == Some(HitTarget::Clear) && st.layout.header_enabled;
    let clear_down = st.pressed == Some(HitTarget::Clear) && clear_hov;
    let cr_r = ModernTokens::radius_px(tok.r_pill, cr.w, cr.h, scale);
    let (cr_bg, cr_bd, cr_fg) = if !st.layout.header_enabled {
        (tok.card, tok.border, mix_rgb(tok.canvas, tok.muted, 0.55))
    } else if st.layout.header_is_restore {
        if clear_down {
            (tok.accent, tok.accent, tok.accent_ink)
        } else if clear_hov {
            (mix_rgb(tok.accent_soft, tok.accent, 0.35), tok.accent, tok.accent)
        } else {
            (tok.accent_soft, tok.accent, tok.accent)
        }
    } else if clear_down {
        (tok.danger, tok.danger, (255, 255, 255))
    } else if clear_hov {
        (mix_rgb(tok.card2, tok.danger, 0.24), tok.danger, tok.danger)
    } else {
        (tok.card2, tok.border_strong, tok.text)
    };
    fill_rounded_rect(surface, cr.x, cr.y, cr.w, cr.h, cr_r, cr_bg);
    stroke_rounded_rect(surface, cr.x, cr.y, cr.w, cr.h, cr_r, bw, cr_bd);
    if let Some(eng) = text.as_mut() {
        let lw = eng.measure_width(st.layout.header_label, 12.0, scale, FontRole::UiBold);
        let base_y = eng.optical_baseline_y(cr.y, cr.h, 12.0, scale, FontRole::UiBold);
        surface.draw_text(
            eng,
            cr.x + (cr.w - lw) / 2,
            base_y,
            cr.right(),
            st.layout.header_label,
            12.0,
            scale,
            FontRole::UiBold,
            cr_fg,
        );
    }

    // Row 2: Compact 10 lpx Search Input Pill
    let sr = st.layout.search_rect;
    let sr_r = ModernTokens::radius_px(tok.r_input, sr.w, sr.h, scale);
    let sr_active = !st.filter.is_empty();
    fill_rounded_rect(surface, sr.x, sr.y, sr.w, sr.h, sr_r, tok.card);
    stroke_rounded_rect(
        surface,
        sr.x,
        sr.y,
        sr.w,
        sr.h,
        sr_r,
        bw,
        if sr_active { tok.accent } else { tok.border },
    );
    draw_search_glyph(
        surface,
        (sr.x + sc(14, scale)) as f32,
        sr.y as f32 + sr.h as f32 * 0.5,
        scale * 0.88,
        if sr_active { tok.accent } else { tok.muted },
        full,
    );
    let search_tx = sr.x + sc(28, scale);
    let search_right = st
        .layout
        .search_clear_rect
        .map(|r| r.x - sc(6, scale))
        .unwrap_or_else(|| sr.right() - sc(10, scale));
    if let Some(eng) = text.as_mut() {
        if st.filter.is_empty() {
            let base_y = eng.optical_baseline_y(sr.y, sr.h, 12.5, scale, FontRole::UiRegular);
            surface.draw_text(
                eng,
                search_tx,
                base_y,
                search_right,
                i18n::tr("Type to filter clipboard…"),
                12.5,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );
        } else {
            draw_filter_text_with_sel(
                surface,
                eng,
                search_tx,
                sr.y,
                sr.h,
                search_right,
                st.filter,
                st.filter_cursor,
                st.filter_sel,
                12.5,
                scale,
                tok.text,
                tok.accent,
                tok.accent_ink,
                tok.accent,
            );
        }
    }
    if let Some(scr) = st.layout.search_clear_rect {
        let sc_hov = st.hover == Some(HitTarget::SearchClear);
        let sc_bg = if sc_hov { tok.hover } else { tok.card2 };
        let sc_r = scr.h / 2;
        fill_rounded_rect(surface, scr.x, scr.y, scr.w, scr.h, sc_r, sc_bg);
        draw_close_glyph(
            surface,
            scr.x as f32 + scr.w as f32 * 0.5,
            scr.y as f32 + scr.h as f32 * 0.5,
            3.0,
            scale,
            if sc_hov { tok.text } else { tok.muted },
            full,
        );
    }

    // Row 3: Full-pill filter tabs ("All" | "Pinned" | "Images" [| "Files"])
    for &(tab, tr) in &st.layout.tab_rects {
        let active = st.tab == tab;
        let hov = st.hover == Some(HitTarget::Tab(tab));
        let tr_r = ModernTokens::radius_px(tok.r_pill, tr.w, tr.h, scale);
        let (t_bg, t_bd, t_fg) = if active {
            (tok.accent, tok.accent, tok.accent_ink)
        } else if hov {
            (tok.hover, tok.border_strong, tok.text)
        } else {
            (tok.card, tok.border, tok.muted)
        };
        fill_rounded_rect(surface, tr.x, tr.y, tr.w, tr.h, tr_r, t_bg);
        if !active {
            stroke_rounded_rect(surface, tr.x, tr.y, tr.w, tr.h, tr_r, bw, t_bd);
        }
        if let Some(eng) = text.as_mut() {
            let lbl = tab.label();
            let lw = eng.measure_width(lbl, 11.5, scale, FontRole::UiBold);
            let base_y = eng.optical_baseline_y(tr.y, tr.h, 11.5, scale, FontRole::UiBold);
            surface.draw_text(
                eng,
                tr.x + (tr.w - lw) / 2,
                base_y,
                tr.right(),
                lbl,
                11.5,
                scale,
                FontRole::UiBold,
                t_fg,
            );
        }
    }

    // Subtle header separator hairline
    let sep_col = mix_rgb(tok.canvas, tok.border, if st.scroll > 0 { 1.0 } else { 0.55 });
    surface.fill_rect(pad, head_h - bw, (pw - 2 * pad).max(1), bw, sep_col);

    // 3. Modern rounded pill scrollbar
    let sb_active = st.sb_hover || st.sb_drag;
    if let Some((track, thumb)) = st.layout.scrollbar_rects(st.scroll, sb_active) {
        if sb_active {
            fill_rounded_rect(surface, track.x, track.y, track.w, track.h, track.w / 2, tok.card2);
            fill_rounded_rect(
                surface,
                thumb.x,
                thumb.y,
                thumb.w,
                thumb.h,
                thumb.w / 2,
                if st.sb_drag { tok.accent } else { tok.muted },
            );
        } else {
            fill_rounded_rect(
                surface,
                thumb.x,
                thumb.y,
                thumb.w,
                thumb.h,
                thumb.w / 2,
                tok.border_strong,
            );
        }
    }

    // 4. Outer 14 lpx rounded Titanium Neon floating frame
    stroke_rounded_rect(surface, 0, 0, pw, ph, win_r, bw, tok.border_strong);
}

#[allow(clippy::too_many_arguments)]
fn blit_bgra_clipped(
    surface: &mut ShmSurface,
    src_bgra: &[u8],
    src_w: u32,
    src_h: u32,
    dst_x: i32,
    dst_y: i32,
    dst_w: u32,
    dst_h: u32,
    has_alpha: bool,
    clip: IRect,
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let stride = surface.width() as usize;
    let sx_scale = src_w as f32 / dst_w as f32;
    let sy_scale = src_h as f32 / dst_h as f32;
    let buf = surface.pixels_mut();

    for dy in 0..dst_h as i32 {
        let py = dst_y + dy;
        if py < clip.y || py >= clip.bottom() || py < 0 || py >= bh {
            continue;
        }
        let sy = ((dy as f32 + 0.5) * sy_scale).floor().clamp(0.0, (src_h - 1) as f32) as usize;
        for dx in 0..dst_w as i32 {
            let px = dst_x + dx;
            if px < clip.x || px >= clip.right() || px < 0 || px >= bw {
                continue;
            }
            let sx = ((dx as f32 + 0.5) * sx_scale).floor().clamp(0.0, (src_w - 1) as f32) as usize;
            let soff = (sy * (src_w as usize) + sx) * 4;
            if soff + 3 >= src_bgra.len() {
                continue;
            }
            let a = if has_alpha { src_bgra[soff + 3] } else { 255 };
            let rgb = (src_bgra[soff + 2], src_bgra[soff + 1], src_bgra[soff]);
            blend_px(buf, stride, bw, bh, px, py, rgb, a);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn test_thumb_phys_size_200pct_native_1to1() {
        // 480x220 image at 200% scale: k = min(288/480, 120/220, 0.5) = 0.5 -> 240x110 logical = 480x220 phys!
        let (w, h) = thumb_phys_size(480, 220, 576, 2.0);
        assert_eq!((w, h), (480, 220));
        // Oversized 1920x1080 image at 200% scale: constrained by THUMB_MAX_H=120 logical -> 213x120 logical = 426x240 phys
        let (w2, h2) = thumb_phys_size(1920, 1080, 576, 2.0);
        assert_eq!(h2, 240);
        assert!(w2 <= 576);
    }

    #[test]
    fn test_layout_dynamic_height_and_hit_test() {
        let _lg = crate::test_locale_guard("en");
        let dir = env::temp_dir().join(format!("nfua-rust-lab-layout-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 10, 10, 16);
        let mut te = TextEngine::new(None);

        // Classic empty store height = (HEAD_H + 110) * 2 = 312 phys at 200%
        let empty = PopupLayout::build(&st, "", FilterTab::All, &mut te, 2.0, 2160, false);
        assert_eq!(empty.width, 720);
        assert_eq!(empty.height, 312);
        assert!(!empty.header_enabled);

        st.add_text("First item");
        st.add_text("Second item");
        let lay = PopupLayout::build(&st, "", FilterTab::All, &mut te, 2.0, 2160, false);
        assert_eq!(lay.cards.len(), 2);
        assert!(lay.header_enabled);
        assert_eq!(lay.header_label, "Clear all");
        assert!(lay.height < sc(POPUP_MAX_H, 2.0));

        // Hit test Clear all
        let cr = lay.clear_rect;
        assert_eq!(lay.hit_test(cr.x + 5, cr.y + 5, 0), Some(HitTarget::Clear));
        // Hit test card 0 and its "..." button
        let c0 = lay.card_rect(0, 0).expect("card 0");
        assert_eq!(lay.hit_test(c0.x + 10, c0.y + 10, 0), Some(HitTarget::Card(0)));
        let m0 = lay.more_rect(c0);
        assert_eq!(lay.hit_test(m0.x + 5, m0.y + 5, 0), Some(HitTarget::More(0)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_pin_mark_stays_inside_one_line_and_tall_cards() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-pin-mark-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 10, 10, 16);
        let mut te = TextEngine::new(None);
        st.add_text("fn main() {\n    let x = 42;\n    run(x);\n}");
        st.add_text("short");
        assert!(st.pin_index(0, true).is_ok());
        assert!(st.pin_index(1, true).is_ok());
        let lay = PopupLayout::build(&st, "", FilterTab::All, &mut te, 2.0, 2160, false);
        assert_eq!(lay.cards.len(), 2);
        let glyph_half = 5.2 * 2.0; // draw_pin_glyph reaches 5.2 logical px below its centre
        for ci in 0..2 {
            let rc = lay.card_rect(ci, 0).expect("card");
            let mr = lay.more_rect(rc);
            let cy = pin_mark_cy(rc, mr, 2.0);
            assert!(cy + glyph_half <= rc.bottom() as f32, "card {ci}: pin mark leaves the card");
            assert!(cy - glyph_half > mr.y as f32 + mr.h as f32 * 0.5, "card {ci}: pin mark over the dots");
        }
        // The tall card keeps the original spot 14 logical px under the button.
        let tall = (0..2)
            .map(|ci| lay.card_rect(ci, 0).expect("card"))
            .max_by_key(|r| r.h)
            .expect("tall card");
        let tm = lay.more_rect(tall);
        assert_eq!(pin_mark_cy(tall, tm, 2.0), tm.bottom() as f32 + 28.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_card_for_item_id_follows_pinned_card() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-follow-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 10, 10, 16);
        let mut te = TextEngine::new(None);
        for t in ["alpha", "beta", "gamma", "delta"] {
            st.add_text(t);
        }
        let lay = PopupLayout::build(&st, "", FilterTab::All, &mut te, 2.0, 2160, false);
        // Newest first: delta, gamma, beta, alpha.  Pin "beta" (card 2).
        let idx = lay.cards[2].item_idx;
        let id = st.items[idx].id.clone();
        assert_eq!(st.items[idx].preview, "beta");
        assert!(st.pin_index(idx, true).is_ok());
        let lay = PopupLayout::build(&st, "", FilterTab::All, &mut te, 2.0, 2160, false);
        assert_eq!(lay.card_for_item_id(&st, &id), Some(0));
        // Filtered out -> no card to follow.
        let lay = PopupLayout::build(&st, "gam", FilterTab::All, &mut te, 2.0, 2160, false);
        assert_eq!(lay.card_for_item_id(&st, &id), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_modern_layout_tabs_and_inline_pills() {
        let _lg = crate::test_locale_guard("en");
        let dir =
            env::temp_dir().join(format!("nfua-rust-lab-modern-layout-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = ClipStore::open(dir.clone(), 10, 10, 16);
        let mut te = TextEngine::new(None);

        st.add_text("Unpinned note");
        st.add_text("Pinned favorite");
        assert!(st.pin_index(0, true).is_ok());

        let lay = PopupLayout::build(&st, "", FilterTab::All, &mut te, 2.0, 2160, true);
        assert!(lay.modern);
        assert_eq!(lay.width, sc(MOD_POPUP_W, 2.0));
        assert_eq!(lay.cards.len(), 2);
        assert!(lay.tab_rects.len() >= 3);
        assert!(lay.search_clear_rect.is_none());

        // Clear pill hit test
        let cr = lay.clear_rect;
        assert_eq!(lay.hit_test(cr.x + 5, cr.y + 5, 0), Some(HitTarget::Clear));

        // Filter tab hit test
        let (_, pinned_rc) = lay
            .tab_rects
            .iter()
            .copied()
            .find(|(t, _)| *t == FilterTab::Pinned)
            .expect("Pinned tab");
        assert_eq!(
            lay.hit_test(pinned_rc.x + 6, pinned_rc.y + 6, 0),
            Some(HitTarget::Tab(FilterTab::Pinned))
        );

        // Card inline Pin / Delete / More pill hit tests
        let c0 = lay.card_rect(0, 0).expect("card 0");
        let p0 = lay.pin_rect(c0);
        let d0 = lay.delete_rect(c0);
        let m0 = lay.more_rect(c0);
        assert_eq!(lay.hit_test(p0.x + 4, p0.y + 4, 0), Some(HitTarget::Pin(0)));
        assert_eq!(lay.hit_test(d0.x + 4, d0.y + 4, 0), Some(HitTarget::Delete(0)));
        assert_eq!(lay.hit_test(m0.x + 4, m0.y + 4, 0), Some(HitTarget::More(0)));
        assert_eq!(lay.hit_test(c0.x + 12, c0.bottom() - 8, 0), Some(HitTarget::Card(0)));

        // Pinned tab filters to pinned items only
        let lay_pin = PopupLayout::build(&st, "", FilterTab::Pinned, &mut te, 2.0, 2160, true);
        assert_eq!(lay_pin.cards.len(), 1);

        // Active search exposes SearchClear pill
        let lay_f = PopupLayout::build(&st, "fav", FilterTab::All, &mut te, 2.0, 2160, true);
        let scr = lay_f.search_clear_rect.expect("search clear pill");
        assert_eq!(lay_f.hit_test(scr.x + 4, scr.y + 4, 0), Some(HitTarget::SearchClear));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_relative_time_formatting() {
        let _lg = crate::test_locale_guard("en");
        let now = 1_700_000_000.0;
        assert_eq!(format_relative_time(now - 10.0, now), "Just now");
        assert_eq!(format_relative_time(now - 180.0, now), "3m ago");
        assert_eq!(format_relative_time(now - 7200.0, now), "2h ago");
        assert_eq!(format_relative_time(now - 86_400.0 * 5.0, now), "5d ago");
        assert_eq!(format_relative_time(0.0, now), "");
    }
}
