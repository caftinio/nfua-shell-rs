//! Searchable Emoji, Kaomoji & Symbols popup picker (1:1 parity with `emojipicker.py`).
//!
//! - Three tabs: **Emoji** (Recent + 9 categories + 6 skin-tone swatches), **Kaomoji** (47 items),
//!   and **Symbols** (Recent + 8 categories including Math, Arrows, Currency, Punctuation, Greek,
//!   Cyrillic, Box-drawing/Shapes).
//! - Live search bar filtering across all items in the active tab by name/keyword.
//! - Keyboard arrows, PageUp/PageDown, Home/End, Tab/Shift+Tab, Ctrl+T (skin tone), Enter/click
//!   to copy & paste, Escape to clear search or close.
//! - Atomic recents & skin-tone persistence in `~/.config/nfua/clipboard/emoji.json`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{self, mix_rgb, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::UiStyle;
use serde_json::{json, Value};

use crate::emoji_data::{EMOJI_CATEGORIES, KAOMOJI, SYMBOL_CATEGORIES};
use crate::render::{palette, sc, IRect as Rect};

pub const EMOJI_W: i32 = 368;
pub const EMOJI_PAD: i32 = 8;
pub const EMOJI_TAB_H: i32 = 40;
pub const EMOJI_SEARCH_H: i32 = 40;
pub const EMOJI_CAT_H: i32 = 36;
pub const EMOJI_CELL: i32 = 42;
pub const EMOJI_COLS: usize = 8;
pub const EMOJI_ROWS: usize = 6;
pub const EMOJI_VIEW_H: i32 = EMOJI_CELL * (EMOJI_ROWS as i32);
pub const EMOJI_NAME_H: i32 = 24;
pub const EMOJI_H: i32 = EMOJI_TAB_H + EMOJI_SEARCH_H + EMOJI_CAT_H + EMOJI_VIEW_H + EMOJI_NAME_H;
pub const EMOJI_KAO_H: i32 = 36;
pub const RECENT_MAX: usize = 32;

pub const TABS: [&str; 3] = ["Emoji", "Kaomoji", "Symbols"];

pub const TONE_SWATCHES: [(u8, u8, u8); 6] = [
    (0xf7, 0xd2, 0x6a), // default
    (0xf3, 0xd2, 0xb3), // light
    (0xe0, 0xb4, 0x8b), // medium-light
    (0xc0, 0x8a, 0x5c), // medium
    (0x8d, 0x5a, 0x3a), // medium-dark
    (0x4f, 0x33, 0x22), // dark
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerItem {
    pub text: String,
    pub name: String,
    pub tone_ok: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmojiHit {
    Tab(usize),
    SearchBox,
    Tone,
    Cat(usize),
    Cell(usize),
    Scrollbar,
}

/// Apply Fitzpatrick skin tone modifier (1..=5) to a tone-supporting base emoji.
pub fn with_tone(text: &str, tone: u8) -> String {
    if tone == 0 || tone > 5 {
        return text.to_string();
    }
    let cleaned = text.replace('\u{fe0f}', "");
    let mod_cp = 0x1F3FBu32 + (tone as u32 - 1);
    if let Some(ch) = char::from_u32(mod_cp) {
        format!("{cleaned}{ch}")
    } else {
        text.to_string()
    }
}

pub struct EmojiPickerState {
    pub file: PathBuf,
    pub recent: Vec<String>,
    pub tone: u8,
    pub tab: usize,
    pub cat: [usize; 3],
    pub filter: String,
    pub filter_edit: crate::render::FilterEditState,
    pub filter_focus: bool,
    pub sel: usize,
    pub scroll: i32, // logical px
    pub sb_drag: Option<(nfua_common_rs::scrollbar::VScrollbar, i32)>,
    pub hover: Option<EmojiHit>,
    pub items: Vec<PickerItem>,
}

impl EmojiPickerState {
    pub fn open(config_dir: PathBuf) -> Self {
        let file = config_dir.join("emoji.json");
        let mut st = Self {
            file,
            recent: Vec::new(),
            tone: 0,
            tab: 0,
            cat: [1, 1, 1],
            filter: String::new(),
            filter_edit: crate::render::FilterEditState::default(),
            filter_focus: false,
            sel: 0,
            scroll: 0,
            sb_drag: None,
            hover: None,
            items: Vec::new(),
        };
        st.load();
        st.rebuild();
        st
    }

    pub fn load(&mut self) {
        let Ok(raw) = fs::read_to_string(&self.file) else {
            return;
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            return;
        };
        if let Some(arr) = v.get("recent").and_then(|x| x.as_array()) {
            self.recent = arr
                .iter()
                .filter_map(|x| x.as_str())
                .filter(|s| !s.is_empty() && s.len() < 64)
                .take(RECENT_MAX)
                .map(String::from)
                .collect();
        }
        if let Some(t) = v.get("tone").and_then(|x| x.as_u64()) {
            self.tone = if t <= 5 { t as u8 } else { 0 };
        }
    }

    pub fn save(&self) {
        if let Some(parent) = self.file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let payload = json!({
            "recent": self.recent,
            "tone": self.tone,
        });
        let tmp = self.file.with_extension(format!("json.{}.tmp", std::process::id()));
        let ok = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| f.write_all(payload.to_string().as_bytes()))
            .is_ok();
        if ok {
            let _ = fs::rename(&tmp, &self.file);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }

    pub fn remember(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.recent.retain(|s| s != text);
        self.recent.insert(0, text.to_string());
        self.recent.truncate(RECENT_MAX);
        self.save();
    }

    pub fn reset_on_open(&mut self) {
        self.filter.clear();
        self.filter_edit.reset();
        self.filter_focus = false;
        self.sel = 0;
        self.scroll = 0;
        self.sb_drag = None;
        self.hover = None;
        self.tab = 0;
        self.cat[0] = if self.recent.is_empty() { 1 } else { 0 };
        self.rebuild();
    }

    pub fn cat_headers(&self) -> Vec<(Cow<'static, str>, &'static str)> {
        match self.tab {
            0 => {
                let mut out = vec![(Cow::Borrowed(i18n::tr("Recent")), "\u{1F558}")];
                for &(name, icon, _) in EMOJI_CATEGORIES {
                    out.push((i18n::tr_dyn(name), icon));
                }
                out
            }
            2 => {
                let mut out = vec![(Cow::Borrowed(i18n::tr("Recent")), "\u{23F2}")];
                for &(name, icon, _) in SYMBOL_CATEGORIES {
                    out.push((i18n::tr_dyn(name), icon));
                }
                out
            }
            _ => Vec::new(),
        }
    }

    fn all_items_for_tab(&self) -> Vec<PickerItem> {
        match self.tab {
            0 => EMOJI_CATEGORIES
                .iter()
                .flat_map(|(_, _, list)| {
                    list.iter().map(|e| PickerItem {
                        text: e.text.to_string(),
                        name: e.name.to_string(),
                        tone_ok: e.tone_ok,
                    })
                })
                .collect(),
            1 => KAOMOJI
                .iter()
                .map(|k| PickerItem {
                    text: k.text.to_string(),
                    name: k.name.to_string(),
                    tone_ok: false,
                })
                .collect(),
            _ => SYMBOL_CATEGORIES
                .iter()
                .flat_map(|(_, _, list)| {
                    list.iter().map(|s| PickerItem {
                        text: s.text.to_string(),
                        name: s.name.to_string(),
                        tone_ok: false,
                    })
                })
                .collect(),
        }
    }

    pub fn rebuild(&mut self) {
        let q = self.filter.trim().to_lowercase();
        if !q.is_empty() {
            self.items = self
                .all_items_for_tab()
                .into_iter()
                .filter(|it| it.name.to_lowercase().contains(&q) || it.text.to_lowercase().contains(&q))
                .collect();
        } else if self.tab == 1 {
            self.items = self.all_items_for_tab();
        } else {
            let ci = self.cat[self.tab];
            if ci == 0 {
                // Recent category
                let all = self.all_items_for_tab();
                let mut lookup: HashMap<String, String> = HashMap::with_capacity(all.len());
                for it in &all {
                    lookup.insert(it.text.clone(), it.name.clone());
                    let stripped = it.text.replace('\u{fe0f}', "");
                    lookup.entry(stripped).or_insert_with(|| it.name.clone());
                }
                self.items = self
                    .recent
                    .iter()
                    .map(|s| {
                        let base = s.replace('\u{fe0f}', "");
                        let mut name = lookup
                            .get(s)
                            .or_else(|| lookup.get(&base))
                            .cloned()
                            .unwrap_or_default();
                        if name.is_empty() {
                            if let Some(last) = s.chars().last() {
                                if ('\u{1F3FB}'..='\u{1F3FF}').contains(&last) {
                                    let without_tone: String =
                                        s.chars().take(s.chars().count().saturating_sub(1)).collect();
                                    name = lookup.get(&without_tone).cloned().unwrap_or_default();
                                }
                            }
                        }
                        PickerItem {
                            text: s.clone(),
                            name,
                            tone_ok: false,
                        }
                    })
                    .collect();
            } else if self.tab == 0 {
                let idx = (ci - 1).min(EMOJI_CATEGORIES.len().saturating_sub(1));
                self.items = EMOJI_CATEGORIES[idx]
                    .2
                    .iter()
                    .map(|e| PickerItem {
                        text: e.text.to_string(),
                        name: e.name.to_string(),
                        tone_ok: e.tone_ok,
                    })
                    .collect();
            } else {
                let idx = (ci - 1).min(SYMBOL_CATEGORIES.len().saturating_sub(1));
                self.items = SYMBOL_CATEGORIES[idx]
                    .2
                    .iter()
                    .map(|s| PickerItem {
                        text: s.text.to_string(),
                        name: s.name.to_string(),
                        tone_ok: false,
                    })
                    .collect();
            }
        }
        if self.items.is_empty() {
            self.sel = 0;
        } else {
            self.sel = self.sel.min(self.items.len() - 1);
        }
        let sb = self.scrollbar();
        VScrollbar::clamp_to_optional(&mut self.scroll, sb.as_ref());
    }

    pub fn shown_text(&self, idx: usize) -> Option<String> {
        let it = self.items.get(idx)?;
        if it.tone_ok {
            Some(with_tone(&it.text, self.tone))
        } else {
            Some(it.text.clone())
        }
    }

    pub fn content_h(&self) -> i32 {
        if self.tab == 1 {
            (self.items.len() as i32) * EMOJI_KAO_H
        } else {
            let rows = self.items.len().div_ceil(EMOJI_COLS) as i32;
            rows * EMOJI_CELL
        }
    }

    pub fn max_scroll(&self) -> i32 {
        (self.content_h() - EMOJI_VIEW_H).max(0)
    }

    pub fn ensure_selected_visible(&mut self) {
        if self.items.is_empty() {
            self.scroll = 0;
            return;
        }
        let (y, h) = if self.tab == 1 {
            ((self.sel as i32) * EMOJI_KAO_H, EMOJI_KAO_H)
        } else {
            (((self.sel / EMOJI_COLS) as i32) * EMOJI_CELL, EMOJI_CELL)
        };
        if y < self.scroll {
            self.scroll = y;
        } else if y + h > self.scroll + EMOJI_VIEW_H {
            self.scroll = y + h - EMOJI_VIEW_H;
        }
        let sb = self.scrollbar();
        VScrollbar::clamp_to_optional(&mut self.scroll, sb.as_ref());
    }

    pub fn set_tab(&mut self, t: usize) {
        let next = t % 3;
        if next != self.tab {
            self.tab = next;
            self.sel = 0;
            self.scroll = 0;
            self.hover = None;
            self.rebuild();
        }
    }

    pub fn set_cat(&mut self, c: usize) {
        let max_c = self.cat_headers().len();
        if max_c == 0 {
            return;
        }
        self.cat[self.tab] = c.min(max_c - 1);
        self.filter.clear();
        self.filter_edit.reset();
        self.filter_focus = false;
        self.sel = 0;
        self.scroll = 0;
        self.rebuild();
    }

    pub fn cycle_tone(&mut self) {
        self.tone = (self.tone + 1) % 6;
        self.save();
    }

    pub fn move_selection(&mut self, dx: i32, dy: i32) {
        if self.items.is_empty() {
            return;
        }
        let n = self.items.len() as i32;
        let step = if self.tab == 1 {
            dy + dx
        } else {
            dy * (EMOJI_COLS as i32) + dx
        };
        let next = (self.sel as i32 + step).clamp(0, n - 1) as usize;
        self.sel = next;
        self.ensure_selected_visible();
    }

    pub fn scroll_by(&mut self, delta_logical: i32) {
        self.scroll = (self.scroll + delta_logical).clamp(0, self.max_scroll());
    }

    // Geometry in logical pixels
    pub fn tab_rect(i: usize) -> Rect {
        let w = (EMOJI_W - 2 * EMOJI_PAD) / 3;
        Rect::new(EMOJI_PAD + (i as i32) * w, 0, w, EMOJI_TAB_H)
    }

    pub fn search_rect(&self) -> Rect {
        let cut = if self.tab == 0 { EMOJI_CELL } else { 0 };
        Rect::new(EMOJI_PAD, EMOJI_TAB_H + 4, EMOJI_W - 2 * EMOJI_PAD - cut, EMOJI_SEARCH_H - 8)
    }

    pub fn tone_rect() -> Rect {
        Rect::new(
            EMOJI_W - EMOJI_PAD - EMOJI_CELL + 4,
            EMOJI_TAB_H + 4,
            EMOJI_CELL - 4,
            EMOJI_SEARCH_H - 8,
        )
    }

    pub fn cat_rect(&self, i: usize) -> Rect {
        let n = self.cat_headers().len().max(1) as f32;
        let w = (EMOJI_W - 2 * EMOJI_PAD) as f32 / n;
        let x0 = EMOJI_PAD + (i as f32 * w).floor() as i32;
        let x1 = EMOJI_PAD + ((i + 1) as f32 * w).floor() as i32;
        Rect::new(x0, EMOJI_TAB_H + EMOJI_SEARCH_H, (x1 - x0).max(1), EMOJI_CAT_H)
    }

    pub fn view_rect() -> Rect {
        Rect::new(0, EMOJI_TAB_H + EMOJI_SEARCH_H + EMOJI_CAT_H, EMOJI_W, EMOJI_VIEW_H)
    }

    pub fn cell_rect(&self, i: usize) -> Rect {
        let top = Self::view_rect().y - self.scroll;
        if self.tab == 1 {
            Rect::new(EMOJI_PAD, top + (i as i32) * EMOJI_KAO_H, EMOJI_W - 2 * EMOJI_PAD, EMOJI_KAO_H)
        } else {
            Rect::new(
                EMOJI_PAD + ((i % EMOJI_COLS) as i32) * EMOJI_CELL,
                top + ((i / EMOJI_COLS) as i32) * EMOJI_CELL,
                EMOJI_CELL,
                EMOJI_CELL,
            )
        }
    }

    pub fn scrollbar(&self) -> Option<nfua_common_rs::scrollbar::VScrollbar> {
        let vr = Self::view_rect();
        let min_thumb = nfua_common_rs::scrollbar::VScrollbar::min_thumb_px(3, EMOJI_VIEW_H);
        nfua_common_rs::scrollbar::VScrollbar::compute(
            EMOJI_W - 5,
            vr.y,
            3,
            EMOJI_VIEW_H,
            EMOJI_VIEW_H,
            self.content_h(),
            self.scroll,
            min_thumb,
            16,
        )
    }

    pub fn hit_test(&self, px_phys: i32, py_phys: i32, scale: f32) -> Option<EmojiHit> {
        let lx = (px_phys as f32 / scale).round() as i32;
        let ly = (py_phys as f32 / scale).round() as i32;
        if ly < EMOJI_TAB_H {
            for i in 0..3 {
                if Self::tab_rect(i).contains(lx, ly) {
                    return Some(EmojiHit::Tab(i));
                }
            }
            return None;
        }
        if self.tab == 0 && Self::tone_rect().contains(lx, ly) {
            return Some(EmojiHit::Tone);
        }
        if self.search_rect().contains(lx, ly) {
            return Some(EmojiHit::SearchBox);
        }
        let cats = self.cat_headers();
        if self.filter.is_empty()
            && !cats.is_empty()
            && (EMOJI_TAB_H + EMOJI_SEARCH_H..EMOJI_TAB_H + EMOJI_SEARCH_H + EMOJI_CAT_H).contains(&ly)
        {
            for i in 0..cats.len() {
                if self.cat_rect(i).contains(lx, ly) {
                    return Some(EmojiHit::Cat(i));
                }
            }
            return None;
        }
        let v = Self::view_rect();
        if v.contains(lx, ly) {
            if self.scrollbar().is_some_and(|sb| sb.hit_track(lx, ly)) {
                return Some(EmojiHit::Scrollbar);
            }
            let idx = if self.tab == 1 {
                ((ly - v.y + self.scroll) / EMOJI_KAO_H) as usize
            } else {
                let col = (lx - EMOJI_PAD) / EMOJI_CELL;
                if col < 0 || col >= EMOJI_COLS as i32 {
                    return None;
                }
                let row = (ly - v.y + self.scroll) / EMOJI_CELL;
                if row < 0 {
                    return None;
                }
                (row as usize) * EMOJI_COLS + (col as usize)
            };
            if idx < self.items.len() {
                return Some(EmojiHit::Cell(idx));
            }
        }
        None
    }
}

/// Logical rect to device pixels by its edges: `x0 = round(x·s)`, `x1 = round((x+w)·s)`, so
/// neighbours share an edge at every fractional scale (no seams, no overlaps).
pub(crate) fn rect_phys(r: Rect, scale: f32) -> Rect {
    let x0 = sc(r.x, scale);
    let y0 = sc(r.y, scale);
    let x1 = ((r.x + r.w) as f32 * scale).round() as i32;
    let y1 = ((r.y + r.h) as f32 * scale).round() as i32;
    Rect::new(x0, y0, x1 - x0, y1 - y0)
}

#[allow(clippy::too_many_arguments)]
fn draw_centered_text(
    surf: &mut ShmSurface,
    eng: &mut Option<TextEngine>,
    r_phys: Rect,
    text: &str,
    px: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
) {
    let Some(e) = eng.as_mut() else {
        return;
    };
    if text.is_empty() {
        return;
    }
    let max_w = r_phys.w.max(8);
    let shown = if e.measure_width(text, px, scale, role) > max_w {
        Cow::Owned(e.elide_right(text, max_w, px, scale, role))
    } else {
        Cow::Borrowed(text)
    };
    let tw = e.measure_width(&shown, px, scale, role);
    let tx = r_phys.x + ((r_phys.w - tw) / 2).max(0);
    let ty = e.optical_baseline_y(r_phys.y, r_phys.h, px, scale, role);
    surf.draw_text(e, tx, ty, r_phys.right(), &shown, px, scale, role, color);
}

#[allow(clippy::too_many_arguments)]
fn draw_left_text(
    surf: &mut ShmSurface,
    eng: &mut Option<TextEngine>,
    r_phys: Rect,
    text: &str,
    px: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
) {
    let Some(e) = eng.as_mut() else {
        return;
    };
    if text.is_empty() {
        return;
    }
    let el = e.elide_right(text, r_phys.w.max(8), px, scale, role);
    let ty = e.optical_baseline_y(r_phys.y, r_phys.h, px, scale, role);
    surf.draw_text(e, r_phys.x, ty, r_phys.right(), &el, px, scale, role, color);
}

#[allow(clippy::too_many_arguments)]
pub fn render_emoji_picker(
    surf: &mut ShmSurface,
    eng: &mut Option<TextEngine>,
    st: &EmojiPickerState,
    scale: f32,
    light: bool,
    ui_style: UiStyle,
    accent_hex: &str,
) {
    let modern = ui_style.is_modern();
    let pal = palette(light);
    let tok = ModernTokens::from_mode_accent(light, accent_hex);
    let bg = if modern { tok.canvas } else { pal.win };
    let card_bg = if modern { tok.card } else { pal.card };
    let hov_bg = if modern { tok.hover } else { pal.btn_hover };
    let frame_col = if modern { tok.border } else { pal.frame };
    let text_col = if modern { tok.text } else { pal.text };
    let dim_col = if modern { tok.muted } else { pal.dim };
    let accent = if modern { tok.accent } else { (0, 120, 215) };
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let b1 = sc(1, scale).max(1);

    surf.clear(bg);

    // 1. Scrollable grid/list painted first so top chrome & footer overpaint cleanly
    let vr_l = EmojiPickerState::view_rect();
    let vr_p = rect_phys(vr_l, scale);
    if st.items.is_empty() {
        let msg = if !st.filter.is_empty() {
            i18n::tr("No matches")
        } else if st.tab != 1 && st.cat[st.tab] == 0 {
            i18n::tr("No recent items yet")
        } else {
            i18n::tr("(Empty)")
        };
        draw_centered_text(surf, eng, vr_p, msg, 13.0, scale, FontRole::UiRegular, dim_col);
    } else {
        for i in 0..st.items.len() {
            let cr_l = st.cell_rect(i);
            if cr_l.bottom() <= vr_l.y || cr_l.y >= vr_l.bottom() {
                continue;
            }
            let cr_p = rect_phys(cr_l, scale);
            let is_sel = i == st.sel;
            let is_hov = st.hover == Some(EmojiHit::Cell(i));
            if is_sel || is_hov {
                let fill = if is_sel {
                    if modern {
                        tok.accent_soft
                    } else {
                        mix_rgb(card_bg, accent, 0.28)
                    }
                } else {
                    hov_bg
                };
                if modern {
                    let r = ModernTokens::radius_px(tok.r_input, cr_p.w, cr_p.h, scale);
                    modern_ui::fill_rounded_rect(surf, cr_p.x + b1, cr_p.y + b1, cr_p.w - 2 * b1, cr_p.h - 2 * b1, r, fill);
                    if is_sel {
                        modern_ui::stroke_rounded_rect(surf, cr_p.x + b1, cr_p.y + b1, cr_p.w - 2 * b1, cr_p.h - 2 * b1, r, b1, accent);
                    }
                } else {
                    surf.fill_rect(cr_p.x + b1, cr_p.y + b1, cr_p.w - 2 * b1, cr_p.h - 2 * b1, fill);
                    if is_sel {
                        surf.stroke_rect(cr_p.x + b1, cr_p.y + b1, cr_p.w - 2 * b1, cr_p.h - 2 * b1, b1, accent);
                    }
                }
            }
            let txt = st.shown_text(i).unwrap_or_default();
            if st.tab == 1 {
                let pad_x = sc(10, scale);
                let left_r = Rect::new(cr_p.x + pad_x, cr_p.y, cr_p.w - 2 * pad_x, cr_p.h);
                draw_left_text(surf, eng, left_r, &txt, 14.0, scale, FontRole::UiRegular, text_col);
            } else {
                let sz = if st.tab == 0 { 20.0 } else { 18.0 };
                draw_centered_text(surf, eng, cr_p, &txt, sz, scale, FontRole::UiRegular, text_col);
            }
        }
        // Interactive thin scrollbar when scrollable
        if let Some(sb_geom) = st.scrollbar() {
            let sb = rect_phys(Rect::new(sb_geom.track_x, sb_geom.thumb_y, sb_geom.track_w, sb_geom.thumb_h), scale);
            let col = if st.sb_drag.is_some() || st.hover == Some(EmojiHit::Scrollbar) { accent } else { dim_col };
            surf.fill_rect(sb.x, sb.y, sb.w, sb.h, col);
        }
    }

    // 2. Top chrome opaque overpaint (tabs + search + category strip)
    surf.fill_rect(0, 0, pw, vr_p.y, bg);

    // Tabs
    for (i, label) in TABS.iter().enumerate() {
        let tr = rect_phys(EmojiPickerState::tab_rect(i), scale);
        let active = i == st.tab;
        if !active && st.hover == Some(EmojiHit::Tab(i)) {
            surf.fill_rect(tr.x, tr.y, tr.w, tr.h, hov_bg);
        }
        draw_centered_text(
            surf,
            eng,
            tr,
            i18n::tr(label),
            13.5,
            scale,
            if active { FontRole::UiBold } else { FontRole::UiRegular },
            if active { text_col } else { dim_col },
        );
        if active {
            let ind_h = sc(3, scale).max(2);
            let ind_pad = sc(10, scale);
            surf.fill_rect(
                tr.x + ind_pad,
                tr.bottom() - ind_h,
                (tr.w - 2 * ind_pad).max(4),
                ind_h,
                accent,
            );
        }
    }

    // Search bar
    let sr = rect_phys(st.search_rect(), scale);
    if modern {
        let r = ModernTokens::radius_px(tok.r_input, sr.w, sr.h, scale);
        modern_ui::fill_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, r, card_bg);
        modern_ui::stroke_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, r, b1, if st.filter.is_empty() { frame_col } else { accent });
    } else {
        surf.fill_rect(sr.x, sr.y, sr.w, sr.h, card_bg);
        surf.stroke_rect(sr.x, sr.y, sr.w, sr.h, b1, frame_col);
    }
    let text_area = Rect::new(sr.x + sc(10, scale), sr.y, (sr.w - sc(20, scale)).max(8), sr.h);
    if st.filter.is_empty() {
        draw_left_text(surf, eng, text_area, i18n::tr("Search"), 13.5, scale, FontRole::UiRegular, dim_col);
        if st.filter_focus {
            let caret_h = sc(16, scale).min(sr.h - sc(6, scale)).max(8);
            surf.fill_rect(
                text_area.x,
                sr.y + (sr.h - caret_h) / 2,
                sc(1, scale).max(1),
                caret_h,
                accent,
            );
        }
    } else if let Some(text_eng) = eng.as_mut() {
        let on_accent = if modern { tok.accent_ink } else { (255, 255, 255) };
        crate::render::draw_filter_text_with_sel(
            surf,
            text_eng,
            text_area.x,
            sr.y,
            sr.h,
            text_area.x + text_area.w,
            &st.filter,
            st.filter_edit.cursor,
            st.filter_edit.sel_range(&st.filter),
            13.5,
            scale,
            text_col,
            accent,
            on_accent,
            accent,
        );
    }

    // Skin tone swatch button (Emoji tab only)
    if st.tab == 0 {
        let tr = rect_phys(EmojiPickerState::tone_rect(), scale);
        if st.hover == Some(EmojiHit::Tone) {
            surf.fill_rect(tr.x, tr.y, tr.w, tr.h, hov_bg);
        }
        let sw = sc(16, scale).max(8);
        let sx = tr.x + (tr.w - sw) / 2;
        let sy = tr.y + (tr.h - sw) / 2;
        let sw_col = TONE_SWATCHES[(st.tone as usize).min(5)];
        modern_ui::fill_rounded_rect(surf, sx, sy, sw, sw, sw / 2, sw_col);
        modern_ui::stroke_rounded_rect(surf, sx, sy, sw, sw, sw / 2, b1, frame_col);
    }

    // Category strip (when not filtering)
    let cats = st.cat_headers();
    if st.filter.is_empty() && !cats.is_empty() {
        for (i, (_name, icon)) in cats.iter().enumerate() {
            let cr = rect_phys(st.cat_rect(i), scale);
            let active = st.cat[st.tab] == i;
            if !active && st.hover == Some(EmojiHit::Cat(i)) {
                surf.fill_rect(cr.x, cr.y, cr.w, cr.h, hov_bg);
            }
            draw_centered_text(
                surf,
                eng,
                cr,
                icon,
                15.0,
                scale,
                FontRole::UiRegular,
                if active { text_col } else { dim_col },
            );
            if active {
                let ind_h = sc(2, scale).max(2);
                surf.fill_rect(cr.x + sc(4, scale), cr.bottom() - ind_h, (cr.w - sc(8, scale)).max(4), ind_h, accent);
            }
        }
    } else if !st.filter.is_empty() {
        let cr = rect_phys(Rect::new(EMOJI_PAD + 4, EMOJI_TAB_H + EMOJI_SEARCH_H, EMOJI_W - 2 * EMOJI_PAD - 8, EMOJI_CAT_H), scale);
        let msg = format!("{}: {}", i18n::tr("Results"), st.items.len());
        draw_left_text(surf, eng, cr, &msg, 12.0, scale, FontRole::UiRegular, dim_col);
    }

    // 3. Footer name bar opaque overpaint
    let foot_y = vr_p.bottom();
    surf.fill_rect(0, foot_y, pw, ph - foot_y, bg);
    surf.fill_rect(0, foot_y, pw, b1, frame_col);
    let shown_idx = match st.hover {
        Some(EmojiHit::Cell(i)) => Some(i),
        _ => (!st.items.is_empty()).then_some(st.sel),
    };
    let footer_text = shown_idx
        .and_then(|i| st.items.get(i))
        .map(|it| it.name.as_str())
        .filter(|s| !s.is_empty())
        .map(i18n::tr_dyn)
        .or_else(|| {
            if st.filter.is_empty() && st.tab != 1 {
                cats.get(st.cat[st.tab]).map(|(n, _)| n.clone())
            } else {
                None
            }
        })
        .unwrap_or(Cow::Borrowed(""));
    let foot_r = Rect::new(sc(EMOJI_PAD + 4, scale), foot_y, pw - sc(2 * EMOJI_PAD + 8, scale), ph - foot_y);
    draw_left_text(surf, eng, foot_r, &footer_text, 12.0, scale, FontRole::UiRegular, dim_col);

    // Outer frame
    if !modern {
        surf.stroke_rect(0, 0, pw, ph, b1, frame_col);
    } else {
        let r = ModernTokens::radius_px(tok.r_window, pw, ph, scale);
        modern_ui::stroke_rounded_rect(surf, 0, 0, pw, ph, r, b1, frame_col);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rect_phys_snaps_edges_at_every_scale() {
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            // A row of cells: each starts exactly where the previous one ended.
            let mut prev_right = None;
            for i in 0..12 {
                let r = rect_phys(Rect::new(EMOJI_PAD + i * EMOJI_CELL, 7, EMOJI_CELL, 13), scale);
                if let Some(pr) = prev_right {
                    assert_eq!(r.x, pr, "seam at {scale} cell {i}");
                }
                prev_right = Some(r.x + r.w);
                assert_eq!(r.y, (7.0 * scale).round() as i32);
                assert_eq!(r.y + r.h, (20.0 * scale).round() as i32);
            }
        }
    }

    #[test]
    fn test_emoji_search_categories_tone_and_recents_persistence() {
        let tmp = std::env::temp_dir().join(format!("nfua-clip-emoji-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let mut st = EmojiPickerState::open(tmp.clone());

        // Categories populated
        assert_eq!(st.cat_headers().len(), 10); // Recent + 9 emoji categories
        assert!(!st.items.is_empty());

        // Live search in Emoji tab
        st.filter = "fire".into();
        st.rebuild();
        assert!(st.items.iter().any(|i| i.text.contains('🔥')));

        // Skin tone modifier
        assert_eq!(with_tone("👋", 0), "👋");
        assert_eq!(with_tone("👋", 1), "👋🏻");
        assert_eq!(with_tone("👋", 5), "👋🏿");
        st.cycle_tone();
        assert_eq!(st.tone, 1);

        // Kaomoji tab search
        st.filter.clear();
        st.set_tab(1);
        assert!(st.items.len() >= 40);
        st.filter = "shrug".into();
        st.rebuild();
        assert!(st.items.iter().any(|i| i.text.contains("ツ")));

        // Symbols tab categories (Math, Arrows, Currency, Greek, Shapes/Box)
        st.filter.clear();
        st.set_tab(2);
        assert_eq!(st.cat_headers().len(), 9); // Recent + 8 symbol categories
        st.filter = "arrow".into();
        st.rebuild();
        assert!(st.items.iter().any(|i| i.text == "→"));

        // Recents persistence across reload
        st.remember("🔥");
        st.remember("→");
        let st2 = EmojiPickerState::open(tmp.clone());
        assert_eq!(st2.recent, vec!["→".to_string(), "🔥".to_string()]);
        assert_eq!(st2.tone, 1);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_emoji_scrollbar_hit_thumb_drag_and_track_jump() {
        let tmp = std::env::temp_dir().join(format!("nfua-clip-emoji-sb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let mut st = EmojiPickerState::open(tmp.clone());
        // Kaomoji tab has 40+ items so it always overflows the viewport
        st.set_tab(1);
        let sb = st.scrollbar().expect("scrollable kaomoji list");
        assert!(sb.max_scroll > 0);
        assert!(sb.thumb_h >= nfua_common_rs::scrollbar::VScrollbar::MIN_THUMB_PX);
        assert!(sb.hit_w >= 16);
        // Hit test in physical pixels at 1.5x hits Scrollbar
        let scale = 1.5f32;
        assert_eq!(
            st.hit_test(((sb.track_x + 1) as f32 * scale).round() as i32, ((sb.thumb_y + 4) as f32 * scale).round() as i32, scale),
            Some(EmojiHit::Scrollbar)
        );
        // Thumb drag and clamping
        let (grab, jumped) = sb.on_press(sb.track_x + 1, sb.thumb_y + 4).expect("thumb press");
        assert_eq!(jumped, None);
        assert_eq!(sb.drag_scroll(sb.track_y + sb.track_h + 100, grab), sb.max_scroll);
        assert_eq!(sb.drag_scroll(sb.track_y - 100, grab), 0);
        // Track click jump
        let (_, jumped2) = sb.on_press(sb.hit_x + 1, sb.track_y + sb.track_h - 4).expect("track press");
        assert!(jumped2.unwrap() > sb.max_scroll / 2);
        let _ = fs::remove_dir_all(&tmp);
    }
}
