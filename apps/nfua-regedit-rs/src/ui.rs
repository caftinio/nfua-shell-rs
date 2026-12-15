//! Pixel-perfect 200% HiDPI UI state, NFUA 5.0 Titanium Neon / Clean Light + Cozy Warm
//! palette (`UiStyle::Modern` rounded vs `Classic` sharp), layout, hit-testing, and offscreen
//! `ShmSurface` rendering for `nfua-regedit-rs`.

use crate::icons;
use crate::registry::{self, KeyPath, Registry};
use nfua_common_rs::config;
use nfua_common_rs::modern_ui::{self, mix_rgb, ModernPaletteId, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::table_cols::col_visible;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot, UiStyle};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::env;

pub type Rgb = (u8, u8, u8);

pub const MENUBAR_ITEMS: &[&str] = &["File", "Edit", "View", "Favorites", "Help"];
pub const DEFAULT_NAME: &str = "(Default)";

/// Alt+letter opens a menubar menu: File, Edit, View, F(a)vorites, Help (the classic access keys).
pub fn menubar_mnemonic(base_ks: u32) -> Option<usize> {
    match base_ks | 0x20 {
        0x66 => Some(0),
        0x65 => Some(1),
        0x76 => Some(2),
        0x61 => Some(3),
        0x68 => Some(4),
        _ => None,
    }
}

/// Returns `true` when Registry Editor should use sharp `0`-radius corners instead of
/// rounded Titanium Neon corners (`app_ui_styles.regedit == "classic"`, global `ui_style == "classic"`,
/// or `$NFUA_REGEDIT_CORNERS=sharp`).
pub fn should_use_sharp_corners() -> bool {
    if let Ok(pin) = env::var("NFUA_REGEDIT_CORNERS") {
        let t = pin.trim().to_ascii_lowercase();
        if t == "sharp" || t == "classic" || t == "0" {
            return true;
        }
        if t == "rounded" || t == "modern" {
            return false;
        }
    }
    if let Ok(pin) = env::var("NFUA_SHELL_UI_STYLE") {
        if !pin.is_empty() {
            return UiStyle::from_str_opt(&pin).unwrap_or(UiStyle::Classic) == UiStyle::Classic;
        }
    }
    let map = config::read(&theme::theme_file());
    if let Some(per_app) = map.get("app_ui_styles").and_then(Value::as_object) {
        if let Some(ov) = per_app
            .get("regedit")
            .or_else(|| per_app.get("nfua-regedit"))
            .and_then(Value::as_str)
            .and_then(UiStyle::from_str_opt)
        {
            return ov == UiStyle::Classic;
        }
    }
    theme::effective_ui_style("regedit") == UiStyle::Classic
}

#[inline]
/// Build `ModernTokens` honoring `modern_palette` and `modern_colors` for both dark themes
/// and Cozy Warm / Pastel Soft light presets.
pub fn resolve_tokens(
    palette: ModernPaletteId,
    is_light: bool,
    accent_hex: &str,
    overrides: &serde_json::Map<String, Value>,
) -> ModernTokens {
    let mut tok = ModernTokens::for_palette(palette, is_light, accent_hex);
    tok.apply_overrides(overrides);
    tok
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub tok: ModernTokens,
    pub light: bool,
    pub sharp: bool,
    pub window: Rgb,
    pub menubar: Rgb,
    pub tree: Rgb,
    pub table: Rgb,
    pub table_header: Rgb,
    pub row_alt: Rgb,
    pub table_text: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub chevron: Rgb,
    pub line: Rgb,
    pub border: Rgb,
    pub border_strong: Rgb,
    pub header_line: Rgb,
    pub row_sel: Rgb,
    pub row_sel_text: Rgb,
    pub selected_inactive: Rgb,
    pub hover: Rgb,
    pub hover_list: Rgb,
    pub address: Rgb,
    pub status: Rgb,
    pub accent: Rgb,
    pub accent_soft: Rgb,
    pub accent_border: Rgb,
    pub on_accent: Rgb,
    pub dialog: Rgb,
    pub field: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub btn: Rgb,
    pub btn_hover: Rgb,
    pub btn_border: Rgb,
    pub btn_disabled_text: Rgb,
    pub scroll_bg: Rgb,
    pub scroll_thumb: Rgb,
    pub danger_text: Rgb,
    pub danger_band: Rgb,
    // Semantic type badge pills (String / Numeric / Bool / Other)
    pub badge_str_bg: Rgb,
    pub badge_str_fg: Rgb,
    pub badge_str_border: Rgb,
    pub badge_num_bg: Rgb,
    pub badge_num_fg: Rgb,
    pub badge_num_border: Rgb,
    pub badge_bool_bg: Rgb,
    pub badge_bool_fg: Rgb,
    pub badge_bool_border: Rgb,
    pub badge_other_bg: Rgb,
    pub badge_other_fg: Rgb,
    pub badge_other_border: Rgb,
    pub ro_badge_bg: Rgb,
    pub ro_badge_fg: Rgb,
    pub ro_badge_border: Rgb,
}

impl Palette {
    pub fn from_theme(snap: &ThemeSnapshot, override_light: Option<bool>) -> Self {
        Self::from_theme_with_style(snap, override_light, !should_use_sharp_corners())
    }

    #[allow(dead_code)]
    pub fn from_theme_with_style(
        snap: &ThemeSnapshot,
        override_light: Option<bool>,
        rounded: bool,
    ) -> Self {
        let light = override_light.unwrap_or(snap.apps_mode == ThemeMode::Light);
        let overrides = modern_ui::current_custom_colors();
        let tok = resolve_tokens(
            modern_ui::current_palette_id(),
            light,
            &snap.accent,
            &overrides,
        );
        Self::from_tokens(tok, !rounded)
    }

    #[cfg(test)]
    pub fn for_palette_style(
        palette: ModernPaletteId,
        light: bool,
        accent_hex: &str,
        sharp: bool,
    ) -> Self {
        let tok = ModernTokens::for_palette(palette, light, accent_hex);
        Self::from_tokens(tok, sharp)
    }

    pub fn from_tokens(mut tok: ModernTokens, sharp: bool) -> Self {
        if sharp {
            tok.r_window = 0;
            tok.r_card = 0;
            tok.r_input = 0;
            tok.r_tile = 0;
            tok.r_pill = 0;
        }
        let light = tok.is_light;
        let accent = tok.accent;
        let on_accent = tok.accent_ink;
        let card = tok.card;
        let row_alt = mix_rgb(card, tok.canvas, if light { 0.45 } else { 0.30 });

        if light {
            let badge_str_bg = mix_rgb(card, (0x02, 0x84, 0xc7), 0.12);
            let badge_str_fg = theme::ensure_visible_on_bg((0x03, 0x69, 0xa1), badge_str_bg, 4.5);
            let badge_num_bg = mix_rgb(card, (0x16, 0xa3, 0x4a), 0.13);
            let badge_num_fg = theme::ensure_visible_on_bg((0x15, 0x80, 0x3d), badge_num_bg, 4.5);
            let badge_bool_bg = mix_rgb(card, (0x7c, 0x3a, 0xed), 0.12);
            let badge_bool_fg = theme::ensure_visible_on_bg((0x6d, 0x28, 0xd9), badge_bool_bg, 4.5);
            let badge_other_bg = tok.card2;
            let badge_other_fg = theme::ensure_visible_on_bg(tok.muted, badge_other_bg, 4.5);
            let ro_badge_bg = mix_rgb(card, tok.warning, 0.14);
            let ro_badge_fg = theme::ensure_visible_on_bg((0x9a, 0x42, 0x06), ro_badge_bg, 4.5);
            let danger_text = theme::ensure_visible_on_bg((0xc4, 0x2b, 0x1c), card, 4.5);

            Self {
                tok,
                light: true,
                sharp,
                window: tok.canvas,
                menubar: tok.sidebar,
                tree: card,
                table: card,
                table_header: tok.card2,
                row_alt,
                table_text: tok.text,
                text: tok.text,
                text_dim: tok.muted,
                chevron: mix_rgb(tok.muted, tok.text, 0.25),
                line: tok.border,
                border: tok.border,
                border_strong: tok.border_strong,
                header_line: tok.border,
                row_sel: tok.accent_soft,
                row_sel_text: tok.text,
                selected_inactive: tok.card2,
                hover: tok.hover,
                hover_list: tok.hover,
                address: card,
                status: tok.sidebar,
                accent,
                accent_soft: tok.accent_soft,
                accent_border: mix_rgb(tok.border, accent, 0.55),
                on_accent,
                dialog: tok.canvas,
                field: card,
                field_text: tok.text,
                field_border: tok.border_strong,
                btn: tok.card2,
                btn_hover: tok.hover,
                btn_border: tok.border_strong,
                btn_disabled_text: mix_rgb(tok.muted, tok.canvas, 0.30),
                scroll_bg: tok.sidebar,
                scroll_thumb: tok.border_strong,
                danger_text,
                danger_band: (0xc4, 0x2b, 0x1c),
                badge_str_bg,
                badge_str_fg,
                badge_str_border: mix_rgb(tok.border, badge_str_fg, 0.40),
                badge_num_bg,
                badge_num_fg,
                badge_num_border: mix_rgb(tok.border, badge_num_fg, 0.40),
                badge_bool_bg,
                badge_bool_fg,
                badge_bool_border: mix_rgb(tok.border, badge_bool_fg, 0.40),
                badge_other_bg,
                badge_other_fg,
                badge_other_border: tok.border,
                ro_badge_bg,
                ro_badge_fg,
                ro_badge_border: mix_rgb(tok.border, ro_badge_fg, 0.40),
            }
        } else {
            let badge_str_bg = mix_rgb(card, (0x38, 0xbd, 0xf8), 0.16);
            let badge_str_fg = theme::ensure_visible_on_bg((0x7d, 0xd3, 0xfc), badge_str_bg, 4.5);
            let badge_num_bg = mix_rgb(card, (0x10, 0xb9, 0x81), 0.16);
            let badge_num_fg = theme::ensure_visible_on_bg((0x34, 0xd3, 0x99), badge_num_bg, 4.5);
            let badge_bool_bg = mix_rgb(card, (0xa7, 0x8b, 0xfa), 0.18);
            let badge_bool_fg = theme::ensure_visible_on_bg((0xc4, 0xb5, 0xfd), badge_bool_bg, 4.5);
            let badge_other_bg = tok.card2;
            let badge_other_fg = theme::ensure_visible_on_bg(
                mix_rgb(tok.muted, tok.text, 0.22),
                badge_other_bg,
                4.5,
            );
            let ro_badge_bg = mix_rgb(card, tok.warning, 0.18);
            let ro_badge_fg = theme::ensure_visible_on_bg((0xfb, 0xbf, 0x24), ro_badge_bg, 4.5);
            let danger_text = theme::ensure_visible_on_bg((0xff, 0x99, 0xa4), card, 4.5);

            Self {
                tok,
                light: false,
                sharp,
                window: tok.canvas,
                menubar: tok.sidebar,
                tree: card,
                table: card,
                table_header: tok.card2,
                row_alt,
                table_text: tok.text,
                text: tok.text,
                text_dim: tok.muted,
                chevron: mix_rgb(tok.muted, tok.text, 0.30),
                line: tok.border,
                border: tok.border,
                border_strong: tok.border_strong,
                header_line: tok.border_strong,
                row_sel: tok.accent_soft,
                row_sel_text: tok.text,
                selected_inactive: tok.card2,
                hover: tok.hover,
                hover_list: tok.hover,
                address: card,
                status: tok.sidebar,
                accent,
                accent_soft: tok.accent_soft,
                accent_border: mix_rgb(tok.border, accent, 0.65),
                on_accent,
                dialog: tok.canvas,
                field: tok.sidebar,
                field_text: tok.text,
                field_border: tok.border_strong,
                btn: tok.card2,
                btn_hover: tok.hover,
                btn_border: tok.border_strong,
                btn_disabled_text: mix_rgb(tok.muted, tok.canvas, 0.30),
                scroll_bg: tok.sidebar,
                scroll_thumb: tok.border_strong,
                danger_text,
                danger_band: (0xc4, 0x2b, 0x1c),
                badge_str_bg,
                badge_str_fg,
                badge_str_border: mix_rgb(tok.border, badge_str_fg, 0.40),
                badge_num_bg,
                badge_num_fg,
                badge_num_border: mix_rgb(tok.border, badge_num_fg, 0.40),
                badge_bool_bg,
                badge_bool_fg,
                badge_bool_border: mix_rgb(tok.border, badge_bool_fg, 0.40),
                badge_other_bg,
                badge_other_fg,
                badge_other_border: tok.border,
                ro_badge_bg,
                ro_badge_fg,
                ro_badge_border: mix_rgb(tok.border, ro_badge_fg, 0.45),
            }
        }
    }

    #[inline]
    pub fn rad(&self, r_lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.sharp {
            0
        } else {
            ModernTokens::radius_px(r_lpx, w, h, scale)
        }
    }

    #[inline]
    pub fn card_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_card, w, h, scale)
    }

    #[inline]
    pub fn input_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_input, w, h, scale)
    }

    #[inline]
    pub fn tile_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_tile, w, h, scale)
    }

    #[inline]
    pub fn pill_rad(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.rad(self.tok.r_pill, w, h, scale)
    }

    pub fn draw_card(&self, surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, scale: f32) {
        if self.sharp {
            let bw = (1.0 * scale).round().max(1.0) as i32;
            surf.fill_rect(x, y, w, h, self.tree);
            surf.stroke_rect(x, y, w, h, bw, self.border);
        } else {
            modern_ui::draw_card(surf, x, y, w, h, scale, &self.tok);
        }
    }

    pub fn type_badge_colors(&self, reg_type: &str) -> (Rgb, Rgb, Rgb) {
        let up = reg_type.to_ascii_uppercase();
        if up.contains("BOOL") {
            (self.badge_bool_bg, self.badge_bool_fg, self.badge_bool_border)
        } else if up.contains("DWORD") || up.contains("QWORD") || up.contains("DOUBLE") {
            (self.badge_num_bg, self.badge_num_fg, self.badge_num_border)
        } else if up.contains("SZ") {
            (self.badge_str_bg, self.badge_str_fg, self.badge_str_border)
        } else {
            (self.badge_other_bg, self.badge_other_fg, self.badge_other_border)
        }
    }
}

/// Reusable single-line text input state (cursor, selection, UTF-8 char index safe).
#[derive(Debug, Clone, Default)]
pub struct TextInput {
    pub text: String,
    pub cursor: usize, // char index
    pub anchor: usize, // char index
}

impl TextInput {
    pub fn new(text: impl Into<String>) -> Self {
        let s = text.into();
        let len = s.chars().count();
        Self {
            text: s,
            cursor: len,
            anchor: len,
        }
    }

    pub fn set_text(&mut self, s: impl Into<String>) {
        self.text = s.into();
        let len = self.text.chars().count();
        self.cursor = len;
        self.anchor = len;
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.chars().count();
    }

    pub fn selection_range(&self) -> (usize, usize) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    pub fn has_selection(&self) -> bool {
        self.anchor != self.cursor
    }

    fn char_to_byte(&self, ci: usize) -> usize {
        self.text
            .char_indices()
            .nth(ci)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn selected_text(&self) -> String {
        let (a, b) = self.selection_range();
        let ba = self.char_to_byte(a);
        let bb = self.char_to_byte(b);
        self.text[ba..bb].to_string()
    }

    pub fn delete_selection(&mut self) -> bool {
        if !self.has_selection() {
            return false;
        }
        let (a, b) = self.selection_range();
        let ba = self.char_to_byte(a);
        let bb = self.char_to_byte(b);
        self.text.replace_range(ba..bb, "");
        self.cursor = a;
        self.anchor = a;
        true
    }

    pub fn insert_str(&mut self, s: &str) {
        self.delete_selection();
        let b = self.char_to_byte(self.cursor);
        self.text.insert_str(b, s);
        let added = s.chars().count();
        self.cursor += added;
        self.anchor = self.cursor;
    }

    pub fn backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor > 0 {
            let start = self.char_to_byte(self.cursor - 1);
            let end = self.char_to_byte(self.cursor);
            self.text.replace_range(start..end, "");
            self.cursor -= 1;
            self.anchor = self.cursor;
        }
    }

    pub fn delete_forward(&mut self) {
        if self.delete_selection() {
            return;
        }
        let len = self.text.chars().count();
        if self.cursor < len {
            let start = self.char_to_byte(self.cursor);
            let end = self.char_to_byte(self.cursor + 1);
            self.text.replace_range(start..end, "");
        }
    }

    pub fn move_left(&mut self, extend: bool) {
        if !extend && self.has_selection() {
            let (a, _) = self.selection_range();
            self.cursor = a;
            self.anchor = a;
            return;
        }
        if self.cursor > 0 {
            self.cursor -= 1;
        }
        if !extend {
            self.anchor = self.cursor;
        }
    }

    pub fn move_right(&mut self, extend: bool) {
        let len = self.text.chars().count();
        if !extend && self.has_selection() {
            let (_, b) = self.selection_range();
            self.cursor = b;
            self.anchor = b;
            return;
        }
        if self.cursor < len {
            self.cursor += 1;
        }
        if !extend {
            self.anchor = self.cursor;
        }
    }

    pub fn move_home(&mut self, extend: bool) {
        self.cursor = 0;
        if !extend {
            self.anchor = 0;
        }
    }

    pub fn move_end(&mut self, extend: bool) {
        self.cursor = self.text.chars().count();
        if !extend {
            self.anchor = self.cursor;
        }
    }
}

/// Draw a single-line text input box onto `ShmSurface` (rounded pill/input in Modern, sharp in Classic).
#[allow(clippy::too_many_arguments)]
pub fn draw_text_input(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    rect: (i32, i32, i32, i32),
    input: &TextInput,
    focused: bool,
    readonly: bool,
    border_override: Option<(u8, u8, u8)>,
    scale: f32,
    pal: &Palette,
) {
    draw_text_input_with_radius(
        surf,
        text_eng,
        rect,
        input,
        focused,
        readonly,
        border_override,
        pal.input_rad(rect.2, rect.3, scale),
        scale,
        pal,
    );
}

/// Draw a single-line text input box with an explicit corner radius (`0` for sharp Classic).
#[allow(clippy::too_many_arguments)]
pub fn draw_text_input_with_radius(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    rect: (i32, i32, i32, i32),
    input: &TextInput,
    focused: bool,
    readonly: bool,
    border_override: Option<(u8, u8, u8)>,
    radius: i32,
    scale: f32,
    pal: &Palette,
) {
    let (x, y, w, h) = rect;
    let px1 = scale.round().max(1.0) as i32;
    let pad_x = if radius >= h / 2 && h > 0 {
        (10.0 * scale).round() as i32
    } else {
        (7.0 * scale).round() as i32
    };
    let bg = if readonly { pal.btn } else { pal.field };
    let border = border_override.unwrap_or(if focused { pal.accent } else { pal.field_border });
    let border_w = if focused || border_override.is_some() {
        (1.5 * scale).round().max(1.0) as i32
    } else {
        px1
    };
    modern_ui::fill_rounded_rect(surf, x, y, w, h, radius, bg);
    modern_ui::stroke_rounded_rect(surf, x, y, w, h, radius, border_w, border);

    let fg = if readonly { pal.text_dim } else { pal.field_text };
    let font_px = 12.0;
    let baseline = text_eng.optical_baseline_y(y, h, font_px, scale, FontRole::UiRegular);
    let inner_w = (w - pad_x * 2).max(1);
    let clip_r = x + w - pad_x;

    // Compute horizontal scroll offset so cursor stays visible
    let cursor_byte = input.char_to_byte(input.cursor);
    let cursor_px = text_eng.measure_width(&input.text[..cursor_byte], font_px, scale, FontRole::UiRegular);
    let scroll_x = if cursor_px > inner_w - (4.0 * scale) as i32 {
        cursor_px - inner_w + (8.0 * scale) as i32
    } else {
        0
    };
    let draw_x = x + pad_x - scroll_x;

    // Selection highlight
    if focused && input.has_selection() {
        let (a, b) = input.selection_range();
        let ba = input.char_to_byte(a);
        let bb = input.char_to_byte(b);
        let x0 = (draw_x + text_eng.measure_width(&input.text[..ba], font_px, scale, FontRole::UiRegular))
            .max(x + px1);
        let x1 = (draw_x + text_eng.measure_width(&input.text[..bb], font_px, scale, FontRole::UiRegular))
            .min(x + w - px1);
        if x1 > x0 {
            let sy = y + px1 * 2;
            let sh = (h - px1 * 4).max(1);
            surf.fill_rect(x0, sy, x1 - x0, sh, pal.accent);
        }
    }

    // Clip text to inside field
    let vis_text = if scroll_x == 0 {
        text_eng.elide_right(&input.text, inner_w + (6.0 * scale) as i32, font_px, scale, FontRole::UiRegular)
    } else {
        // Slice from first visible char
        let mut start_b = 0;
        for (bi, _) in input.text.char_indices() {
            let w_pre = text_eng.measure_width(&input.text[..bi], font_px, scale, FontRole::UiRegular);
            if w_pre >= scroll_x {
                start_b = bi;
                break;
            }
        }
        input.text[start_b..].to_string()
    };
    let tx = x + pad_x;
    if focused && input.has_selection() {
        let (a, b) = input.selection_range();
        let ba = input.char_to_byte(a);
        let bb = input.char_to_byte(b);
        if scroll_x == 0 {
            let pre = &input.text[..ba];
            let sel = &input.text[ba..bb];
            let post = &input.text[bb..];
            let mut cx = tx;
            if !pre.is_empty() {
                surf.draw_text(text_eng, cx, baseline, clip_r, pre, font_px, scale, FontRole::UiRegular, fg);
                cx += text_eng.measure_width(pre, font_px, scale, FontRole::UiRegular);
            }
            if !sel.is_empty() {
                surf.draw_text(
                    text_eng,
                    cx,
                    baseline,
                    clip_r,
                    sel,
                    font_px,
                    scale,
                    FontRole::UiRegular,
                    pal.on_accent,
                );
                cx += text_eng.measure_width(sel, font_px, scale, FontRole::UiRegular);
            }
            if !post.is_empty() {
                surf.draw_text(text_eng, cx, baseline, clip_r, post, font_px, scale, FontRole::UiRegular, fg);
            }
        } else {
            surf.draw_text(text_eng, tx, baseline, clip_r, &vis_text, font_px, scale, FontRole::UiRegular, fg);
        }
    } else {
        surf.draw_text(text_eng, tx, baseline, clip_r, &vis_text, font_px, scale, FontRole::UiRegular, fg);
    }

    // Caret
    if focused && !readonly {
        // `.max(lo)`: a field narrower than its padding (tiny window) must not panic in clamp.
        let cx = (draw_x + cursor_px).clamp(x + pad_x, (x + w - pad_x).max(x + pad_x));
        let cy = y + (3.0 * scale).round() as i32;
        let ch = (h - (6.0 * scale).round() as i32).max(2);
        surf.fill_rect(cx, cy, px1, ch, pal.field_text);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneFocus {
    Tree,
    Values,
    Address,
}

#[derive(Debug, Clone)]
pub struct TreeRow {
    pub path: KeyPath,
    pub label: String,
    pub depth: usize,
    pub has_children: bool,
    pub is_expanded: bool,
}

#[derive(Debug, Clone)]
pub struct ValueRow {
    /// `None` for `(Default)`, `Some(name)` for real values.
    pub name: Option<String>,
    pub display_name: String,
    pub reg_type: String,
    pub data_text: String,
    pub is_numeric: bool,
}

#[derive(Debug, Clone)]
pub struct FindOptions {
    pub text: String,
    pub keys: bool,
    pub values: bool,
    pub data: bool,
    pub whole: bool,
}

impl Default for FindOptions {
    fn default() -> Self {
        Self {
            text: String::new(),
            keys: true,
            values: true,
            data: true,
            whole: false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum InlineRename {
    Key { path: KeyPath, input: TextInput },
    Value { path: KeyPath, old_name: String, row_idx: usize, input: TextInput },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragMode {
    None,
    Splitter,
    Col0,
    Col1,
    TreeScroll { grab_offset: i32 },
    ValsScroll { grab_offset: i32 },
}

pub struct UiState {
    pub expanded: BTreeSet<KeyPath>,
    pub tree_rows: Vec<TreeRow>,
    pub selected_path: KeyPath,
    pub tree_scroll_y: i32, // pixels
    pub tree_hover: Option<usize>,

    pub value_rows: Vec<ValueRow>,
    pub selected_vals: BTreeSet<usize>,
    pub active_val: Option<usize>,
    pub vals_scroll_y: i32, // pixels
    pub vals_hover: Option<usize>,

    pub focus: PaneFocus,
    pub address_input: TextInput,
    pub inline_rename: Option<InlineRename>,

    pub splitter_logical: i32, // default 260
    pub col_widths_logical: [i32; 2], // default [200, 120]
    pub show_address_bar: bool,
    pub show_status_bar: bool,
    pub favorites: BTreeMap<String, String>,
    pub find_opts: FindOptions,
    pub status_text: String,
    pub status_extra: Option<String>,
    pub is_readonly: bool,

    pub hovered_menu: Option<usize>,
    pub active_menu: Option<usize>,
    pub drag: DragMode,
}

impl UiState {
    pub fn new() -> Self {
        let mut expanded = BTreeSet::new();
        expanded.insert(Vec::new()); // Computer root expanded
        Self {
            expanded,
            tree_rows: Vec::new(),
            selected_path: Vec::new(),
            tree_scroll_y: 0,
            tree_hover: None,
            value_rows: Vec::new(),
            selected_vals: BTreeSet::new(),
            active_val: None,
            vals_scroll_y: 0,
            vals_hover: None,
            focus: PaneFocus::Tree,
            address_input: TextInput::new(registry::COMPUTER),
            inline_rename: None,
            splitter_logical: 260,
            col_widths_logical: [200, 120],
            show_address_bar: true,
            show_status_bar: true,
            favorites: BTreeMap::new(),
            find_opts: FindOptions::default(),
            status_text: registry::COMPUTER.to_string(),
            status_extra: None,
            is_readonly: false,
            hovered_menu: None,
            active_menu: None,
            drag: DragMode::None,
        }
    }

    pub fn rebuild_tree(&mut self, reg: &mut Registry) {
        self.tree_rows.clear();
        let root_expanded = self.expanded.contains(&Vec::new());
        self.tree_rows.push(TreeRow {
            path: Vec::new(),
            label: registry::COMPUTER.to_string(),
            depth: 0,
            has_children: true,
            is_expanded: root_expanded,
        });
        if root_expanded {
            self.push_children(reg, &[], 1);
        }
    }

    fn push_children(&mut self, reg: &mut Registry, parent: &[String], depth: usize) {
        let kids = reg.keys(parent);
        for name in kids {
            let mut p = parent.to_vec();
            p.push(name.clone());
            let is_expanded = self.expanded.contains(&p);
            let has_children = reg.has_children(&p);
            self.tree_rows.push(TreeRow {
                path: p.clone(),
                label: name,
                depth,
                has_children,
                is_expanded,
            });
            if is_expanded && has_children {
                self.push_children(reg, &p, depth + 1);
            }
        }
    }

    pub fn fill_values(&mut self, reg: &mut Registry, select_name: Option<&str>) {
        self.value_rows.clear();
        self.selected_vals.clear();
        self.active_val = None;
        self.vals_scroll_y = 0;

        if !self.selected_path.is_empty() {
            self.value_rows.push(ValueRow {
                name: None,
                display_name: DEFAULT_NAME.to_string(),
                reg_type: "REG_SZ".to_string(),
                data_text: "(value not set)".to_string(),
                is_numeric: false,
            });
            let vals = reg.values(&self.selected_path);
            let mut names: Vec<String> = vals.keys().cloned().collect();
            names.sort_by_key(|a| a.to_lowercase());
            for name in names {
                if let Some(v) = vals.get(&name) {
                    let idx = self.value_rows.len();
                    self.value_rows.push(ValueRow {
                        name: Some(name.clone()),
                        display_name: name.clone(),
                        reg_type: v.reg_type(),
                        data_text: v.data_text(),
                        is_numeric: v.is_numeric_icon(),
                    });
                    if select_name == Some(name.as_str()) {
                        self.selected_vals.insert(idx);
                        self.active_val = Some(idx);
                    }
                }
            }
        }
        self.address_input
            .set_text(registry::computer_path_text(&self.selected_path));
        self.update_status(reg, None);
    }

    pub fn update_status(&mut self, reg: &Registry, extra: Option<String>) {
        self.status_extra = extra.clone();
        let mut parts: Vec<String> = Vec::new();
        if let Some(ex) = extra {
            parts.push(ex);
        }
        if let Some(err) = reg.store_error(&self.selected_path) {
            parts.push(err.to_string());
        }
        let note = reg.note(&self.selected_path);
        if !note.is_empty() {
            parts.push(note.to_string());
        }
        let is_ro = (!self.selected_path.is_empty()
            && reg.resolve(&self.selected_path).is_some()
            && reg.readonly_reason(&self.selected_path).is_some())
            || reg.readonly.is_some();
        self.is_readonly = is_ro;
        if !self.selected_path.is_empty()
            && reg.resolve(&self.selected_path).is_some()
            && reg.readonly_reason(&self.selected_path).is_some()
        {
            parts.push("read-only".to_string());
        }
        let base = registry::computer_path_text(&self.selected_path);
        if parts.is_empty() {
            self.status_text = base;
        } else {
            self.status_text = format!("{base}   \u{2014}  {}", parts.join("; "));
        }
    }

    pub fn select_key(&mut self, reg: &mut Registry, path: KeyPath, select_val: Option<&str>) {
        self.show_key(reg, path, select_val);
    }

    fn show_key(&mut self, reg: &mut Registry, path: KeyPath, select_val: Option<&str>) {
        // Expand all ancestors
        for i in 0..path.len() {
            self.expanded.insert(path[..i].to_vec());
        }
        self.selected_path = path;
        self.rebuild_tree(reg);
        self.fill_values(reg, select_val);
    }

    /// `quiet`: restored by the program, not asked for by the user.
    pub fn go(&mut self, reg: &mut Registry, raw_path: &[String], quiet: bool, val: Option<&str>) -> bool {
        let (found, missing) = reg.find_path(raw_path);
        self.show_key(reg, found, val);
        if let Some(miss) = missing {
            if !quiet {
                self.update_status(reg, Some(format!("Cannot find {miss}")));
            }
            return false;
        }
        true
    }

    pub fn selected_tree_idx(&self) -> Option<usize> {
        self.tree_rows
            .iter()
            .position(|r| r.path == self.selected_path)
    }

    pub fn selected_value_names(&self) -> Vec<String> {
        self.selected_vals
            .iter()
            .filter_map(|&idx| self.value_rows.get(idx).and_then(|r| r.name.clone()))
            .collect()
    }

    /// Collapse `path`. A selection inside the collapsed branch moves up to `path` itself
    /// (like every tree view), otherwise it would sit on a hidden row with its values still shown.
    pub fn collapse(&mut self, reg: &mut Registry, path: &[String]) {
        self.expanded.remove(path);
        if self.selected_path.len() > path.len() && self.selected_path.starts_with(path) {
            self.selected_path = path.to_vec();
            self.fill_values(reg, None);
        }
        self.rebuild_tree(reg);
    }

    /// Scroll both panes so the selected key and the active value are on screen (Find hits).
    pub fn reveal_selection(&mut self, tree_vh: i32, vals_vh: i32, row_h: i32) {
        if let Some(idx) = self.selected_tree_idx() {
            self.ensure_tree_visible(idx, tree_vh, row_h);
        }
        if let Some(idx) = self.active_val {
            self.ensure_val_visible(idx, vals_vh, row_h);
        }
    }

    pub fn ensure_tree_visible(&mut self, idx: usize, viewport_h: i32, row_h: i32) {
        let y0 = idx as i32 * row_h;
        let y1 = y0 + row_h;
        if y0 < self.tree_scroll_y {
            self.tree_scroll_y = y0;
        } else if y1 > self.tree_scroll_y + viewport_h {
            self.tree_scroll_y = (y1 - viewport_h).max(0);
        }
    }

    pub fn ensure_val_visible(&mut self, idx: usize, viewport_h: i32, row_h: i32) {
        let y0 = idx as i32 * row_h;
        let y1 = y0 + row_h;
        if y0 < self.vals_scroll_y {
            self.vals_scroll_y = y0;
        } else if y1 > self.vals_scroll_y + viewport_h {
            self.vals_scroll_y = (y1 - viewport_h).max(0);
        }
    }
}

/// Computed pixel rectangles for the main window.
#[derive(Debug, Clone)]
pub struct MainLayout {
    pub scale: f32,
    pub row_h: i32,
    pub indent: i32,
    pub icon_sz: i32,
    pub scroll_w: i32,

    pub menubar_rect: (i32, i32, i32, i32),
    pub menu_item_rects: Vec<(i32, i32, i32, i32)>,
    pub address_strip_rect: Option<(i32, i32, i32, i32)>,
    pub address_rect: Option<(i32, i32, i32, i32)>,
    pub tree_rect: (i32, i32, i32, i32),
    pub splitter_rect: (i32, i32, i32, i32),
    pub vals_rect: (i32, i32, i32, i32),
    pub vals_header_h: i32,
    pub col0_w: i32,
    pub col1_w: i32,
    pub status_rect: Option<(i32, i32, i32, i32)>,
}

impl MainLayout {
    /// Clamped column widths `[Name, Type, Data]` fitting strictly inside the value table
    /// width (excluding any active vertical scrollbar) so cells/pills never bleed on narrow panes.
    pub fn table_col_widths(&self, has_vscroll: bool) -> (i32, i32, i32) {
        let s = |v: i32| ((v as f32) * self.scale).round() as i32;
        let px1 = self.scale.round().max(1.0) as i32;
        let avail = (self.vals_rect.2 - px1 * 2 - if has_vscroll { self.scroll_w } else { 0 }).max(0);
        let c0_min = s(60);
        let c1_min = s(50);
        let c2_min = s(60);
        if avail < c0_min + c2_min {
            return (avail, 0, 0);
        }
        if avail < c0_min + c1_min + c2_min {
            let c0 = self.col0_w.clamp(c0_min, avail - c2_min);
            return (c0, 0, avail - c0);
        }
        let c0 = self.col0_w.clamp(c0_min, avail - c1_min - c2_min);
        let c1 = self.col1_w.clamp(c1_min, avail - c0 - c2_min);
        let c2 = (avail - c0 - c1).max(0);
        (c0, c1, c2)
    }
}

impl MainLayout {
    pub fn compute(
        width: i32,
        height: i32,
        scale: f32,
        state: &UiState,
        text: &mut TextEngine,
    ) -> Self {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let pad = s(10);
        let menubar_h = s(26);
        let addr_strip_h = s(36);
        let addr_pill_h = s(26);
        let status_h = s(24);
        let split_w = s(8).max(4);
        let row_h = s(23);
        let indent = s(19);
        let icon_sz = s(16);
        let scroll_w = s(14);
        let vals_header_h = s(26);

        let menubar_rect = (0, 0, width, menubar_h);
        let mut menu_item_rects = Vec::with_capacity(MENUBAR_ITEMS.len());
        let mut mx = s(6);
        let pad_x = s(9);
        let item_y = s(3);
        let item_h = menubar_h - s(6);
        for &label in MENUBAR_ITEMS {
            let lbl = crate::i18n::tr(label);
            let tw = text.measure_width(lbl, 12.0, scale, FontRole::UiRegular);
            let iw = tw + pad_x * 2;
            menu_item_rects.push((mx, item_y, iw, item_h));
            mx += iw + s(2);
        }

        let mut y = menubar_h;
        let (address_strip_rect, address_rect) = if state.show_address_bar {
            let strip = (0, y, width, addr_strip_h);
            let pill_y = y + (addr_strip_h - addr_pill_h) / 2;
            let pill = (pad, pill_y, (width - pad * 2).max(40), addr_pill_h);
            y += addr_strip_h;
            (Some(strip), Some(pill))
        } else {
            (None, None)
        };
        let top_gap = if state.show_address_bar { s(6) } else { pad };
        let bottom_h = if state.show_status_bar { status_h } else { 0 };
        let body_y = y + top_gap;
        let body_h = (height - body_y - pad - bottom_h).max(40);
        let status_rect = if state.show_status_bar {
            Some((0, (height - status_h).max(body_y + body_h), width, status_h))
        } else {
            None
        };

        let inner_w = (width - pad * 2).max(120);
        let min_tree = s(100);
        let max_tree = (inner_w - s(160) - split_w).max(min_tree);
        let tree_w = s(state.splitter_logical).clamp(min_tree, max_tree);
        let tree_rect = (pad, body_y, tree_w, body_h);
        let splitter_rect = (pad + tree_w, body_y, split_w, body_h);
        let vals_x = pad + tree_w + split_w;
        let vals_w = (width - pad - vals_x).max(40);
        let vals_rect = (vals_x, body_y, vals_w, body_h);

        let col0_w = s(state.col_widths_logical[0]).clamp(s(60), (vals_w - s(120)).max(s(60)));
        let col1_w = s(state.col_widths_logical[1]).clamp(s(50), (vals_w - col0_w - s(60)).max(s(50)));

        Self {
            scale,
            row_h,
            indent,
            icon_sz,
            scroll_w,
            menubar_rect,
            menu_item_rects,
            address_strip_rect,
            address_rect,
            tree_rect,
            splitter_rect,
            vals_rect,
            vals_header_h,
            col0_w,
            col1_w,
            status_rect,
        }
    }

    pub fn tree_content_h(&self, row_count: usize) -> i32 {
        row_count as i32 * self.row_h
    }

    pub fn tree_viewport_h(&self) -> i32 {
        let px1 = self.scale.round().max(1.0) as i32;
        (self.tree_rect.3 - px1 * 2).max(1)
    }

    /// Rows under the pointer: `(menubar item, tree row, value row)`.
    pub fn hover_at(&self, state: &UiState, x: i32, y: i32) -> (Option<usize>, Option<usize>, Option<usize>) {
        let px1 = self.scale.round().max(1.0) as i32;
        let menu = self.menu_item_rects.iter().position(|&r| pt_in(r, x, y));
        let tree = if pt_in(self.tree_rect, x, y) {
            let idx = ((y - (self.tree_rect.1 + px1) + state.tree_scroll_y) / self.row_h) as usize;
            (idx < state.tree_rows.len()).then_some(idx)
        } else {
            None
        };
        let body_top = self.vals_rect.1 + px1 + self.vals_header_h;
        let vals = if pt_in(self.vals_rect, x, y) && y >= body_top {
            let idx = ((y - body_top + state.vals_scroll_y) / self.row_h) as usize;
            (idx < state.value_rows.len()).then_some(idx)
        } else {
            None
        };
        (menu, tree, vals)
    }

    pub fn vals_content_h(&self, row_count: usize) -> i32 {
        row_count as i32 * self.row_h
    }

    pub fn vals_viewport_h(&self) -> i32 {
        let px1 = self.scale.round().max(1.0) as i32;
        (self.vals_rect.3 - self.vals_header_h - px1 * 2).max(1)
    }

    /// Return interactive [`VScrollbar`] geometry for a vertical scrollbar if needed.
    pub fn scrollbar_rects(
        &self,
        pane_rect: (i32, i32, i32, i32),
        top_offset: i32,
        content_h: i32,
        scroll_y: i32,
    ) -> Option<VScrollbar> {
        let px1 = self.scale.round().max(1.0) as i32;
        let vh = pane_rect.3 - top_offset - px1 * 2;
        if content_h <= vh || vh <= 8 {
            return None;
        }
        let tx = pane_rect.0 + pane_rect.2 - px1 - self.scroll_w;
        let ty = pane_rect.1 + px1 + top_offset;
        let min_hit_w = ((16.0 * self.scale).round() as i32).max(self.scroll_w);
        VScrollbar::compute(
            tx,
            ty,
            self.scroll_w,
            vh,
            vh,
            content_h,
            scroll_y,
            VScrollbar::min_thumb_px(self.scroll_w, vh),
            min_hit_w,
        )
    }
}

pub fn pt_in(rect: (i32, i32, i32, i32), x: i32, y: i32) -> bool {
    x >= rect.0 && y >= rect.1 && x < rect.0 + rect.2 && y < rect.1 + rect.3
}

/// Clip any row overflow outside the four rounded corners of a card back to `outside_col`,
/// then stroke the crisp card border and dark-mode top specular rim.
#[allow(clippy::too_many_arguments)]
fn finish_card_frame(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
    pal: &Palette,
) {
    let r = pal.card_rad(w, h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    if r > 0 {
        let sw = surf.width() as i32;
        let sh = surf.height() as i32;
        let rf = r as f32;
        let cx_l = x as f32 + rf;
        let cx_r = (x + w) as f32 - rf;
        let cy_t = y as f32 + rf;
        let cy_b = (y + h) as f32 - rf;
        let outside = pal.window;
        let buf = surf.pixels_mut();
        for &(qy0, qy1, is_top) in &[(y, y + r, true), (y + h - r, y + h, false)] {
            for py in qy0.max(0)..qy1.min(sh) {
                let fy = py as f32 + 0.5;
                let dy = if is_top { cy_t - fy } else { fy - cy_b };
                let row_off = (py as usize) * (sw as usize) * 4;
                for &(qx0, qx1, is_left) in &[(x, x + r, true), (x + w - r, x + w, false)] {
                    for px in qx0.max(0)..qx1.min(sw) {
                        let fx = px as f32 + 0.5;
                        let dx = if is_left { cx_l - fx } else { fx - cx_r };
                        let d = (dx * dx + dy * dy).sqrt();
                        let out_cov = (d - (rf + 0.5)).clamp(0.0, 1.0);
                        if out_cov >= 0.999 {
                            let idx = row_off + (px as usize) * 4;
                            buf[idx] = outside.2;
                            buf[idx + 1] = outside.1;
                            buf[idx + 2] = outside.0;
                            buf[idx + 3] = 255;
                        } else if out_cov > 0.001 {
                            let idx = row_off + (px as usize) * 4;
                            let inv = 1.0 - out_cov;
                            buf[idx] = ((buf[idx] as f32) * inv + (outside.2 as f32) * out_cov)
                                .round()
                                .clamp(0.0, 255.0) as u8;
                            buf[idx + 1] = ((buf[idx + 1] as f32) * inv
                                + (outside.1 as f32) * out_cov)
                                .round()
                                .clamp(0.0, 255.0) as u8;
                            buf[idx + 2] = ((buf[idx + 2] as f32) * inv
                                + (outside.0 as f32) * out_cov)
                                .round()
                                .clamp(0.0, 255.0) as u8;
                            buf[idx + 3] = 255;
                        }
                    }
                }
            }
        }
    }
    modern_ui::stroke_rounded_rect(surf, x, y, w, h, r, bw, pal.border);
}

/// Draw a sleek pill badge (`REG_SZ`, `REG_DWORD`, `BOOL`, `Read-only`, etc.).
#[allow(clippy::too_many_arguments)]
fn draw_badge_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    bg: Rgb,
    fg: Rgb,
    border: Rgb,
    scale: f32,
    pal: &Palette,
) {
    if w <= 4 || h <= 4 {
        return;
    }
    let px1 = scale.round().max(1.0) as i32;
    let r = pal.pill_rad(w, h, scale);
    modern_ui::fill_rounded_rect(surf, x, y, w, h, r, bg);
    modern_ui::stroke_rounded_rect(surf, x, y, w, h, r, px1, border);
    let pad_x = ((7.0 * scale).round() as i32).min(w / 4);
    let avail = (w - pad_x * 2).max(1);
    let el = text.elide_right(label, avail, 10.5, scale, FontRole::UiBold);
    let tw = text.measure_width(&el, 10.5, scale, FontRole::UiBold);
    let tx = x + (w - tw) / 2;
    let ty = text.optical_baseline_y(y, h, 10.5, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        tx.max(x + pad_x),
        ty,
        x + w - pad_x,
        &el,
        10.5,
        scale,
        FontRole::UiBold,
        fg,
    );
}

/// Render the entire Registry Editor window atomically into `surf` (zero flicker!).
pub fn render_main_window(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &UiState,
    layout: &MainLayout,
    pal: &Palette,
) {
    let scale = layout.scale;
    let px1 = scale.round().max(1.0) as i32;
    let s = |v: i32| ((v as f32) * scale).round() as i32;

    // 1. Canvas Background
    surf.clear(pal.window);

    // 2. Menubar Strip
    let (mb_x, mb_y, mb_w, mb_h) = layout.menubar_rect;
    surf.fill_rect(mb_x, mb_y, mb_w, mb_h, pal.menubar);
    surf.fill_rect(mb_x, mb_y + mb_h - px1, mb_w, px1, pal.line);
    for (idx, (&label, &rect)) in MENUBAR_ITEMS
        .iter()
        .zip(layout.menu_item_rects.iter())
        .enumerate()
    {
        let r = pal.tile_rad(rect.2, rect.3, scale);
        if state.active_menu == Some(idx) {
            modern_ui::fill_rounded_rect(surf, rect.0, rect.1, rect.2, rect.3, r, pal.accent_soft);
            modern_ui::stroke_rounded_rect(surf, rect.0, rect.1, rect.2, rect.3, r, px1, pal.accent_border);
        } else if state.hovered_menu == Some(idx) {
            modern_ui::fill_rounded_rect(surf, rect.0, rect.1, rect.2, rect.3, r, pal.hover);
        }
        let label = crate::i18n::tr(label);
        let tw = text.measure_width(label, 12.0, scale, FontRole::UiRegular);
        let tx = rect.0 + (rect.2 - tw) / 2;
        let ty = text.optical_baseline_y(rect.1, rect.3, 12.0, scale, FontRole::UiRegular);
        let fg = if state.active_menu == Some(idx) {
            pal.accent
        } else {
            pal.text
        };
        surf.draw_text(text, tx, ty, rect.0 + rect.2, label, 12.0, scale, FontRole::UiRegular, fg);
    }

    // 3. Modern Address / Path Pill Bar
    if let Some((sx, sy, sw, sh)) = layout.address_strip_rect {
        surf.fill_rect(sx, sy, sw, sh, pal.menubar);
        surf.fill_rect(sx, sy + sh - px1, sw, px1, pal.line);
    }
    if let Some((ax, ay, aw, ah)) = layout.address_rect {
        let pill_r = pal.pill_rad(aw, ah, scale);
        if state.focus == PaneFocus::Address {
            draw_text_input_with_radius(
                surf,
                text,
                (ax, ay, aw, ah),
                &state.address_input,
                true,
                false,
                Some(pal.accent),
                pill_r,
                scale,
                pal,
            );
        } else {
            modern_ui::fill_rounded_rect(surf, ax, ay, aw, ah, pill_r, pal.address);
            modern_ui::stroke_rounded_rect(surf, ax, ay, aw, ah, pill_r, px1, pal.border_strong);

            // Optional Read-only pill on right end of address bar
            let mut text_right = ax + aw - s(12);
            if state.is_readonly {
                let ro_lbl = crate::i18n::tr("Read-only");
                let ro_tw = text.measure_width(ro_lbl, 10.5, scale, FontRole::UiBold);
                let ro_w = ro_tw + s(14);
                let ro_h = (ah - s(8)).max(s(16));
                let ro_x = ax + aw - s(6) - ro_w;
                let ro_y = ay + (ah - ro_h) / 2;
                if ro_x > ax + s(80) {
                    draw_badge_pill(
                        surf,
                        text,
                        ro_x,
                        ro_y,
                        ro_w,
                        ro_h,
                        ro_lbl,
                        pal.ro_badge_bg,
                        pal.ro_badge_fg,
                        pal.ro_badge_border,
                        scale,
                        pal,
                    );
                    text_right = ro_x - s(8);
                }
            }

            let pad_l = s(12);
            let avail = (text_right - (ax + pad_l)).max(1);
            let addr_disp = crate::i18n::address_display_text(&state.address_input.text);
            let elided = text.elide_right(&addr_disp, avail, 12.0, scale, FontRole::UiRegular);
            let ty = text.optical_baseline_y(ay, ah, 12.0, scale, FontRole::UiRegular);
            if let Some((prefix, tail)) = elided.rsplit_once('\\') {
                let prefix_with_sep = format!("{prefix}\\");
                let pw = text.measure_width(&prefix_with_sep, 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    ax + pad_l,
                    ty,
                    text_right,
                    &prefix_with_sep,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                surf.draw_text(
                    text,
                    ax + pad_l + pw,
                    ty,
                    text_right,
                    tail,
                    12.0,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
            } else {
                surf.draw_text(
                    text,
                    ax + pad_l,
                    ty,
                    text_right,
                    &elided,
                    12.0,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
            }
        }
    }

    // 4. Elevated Left Pane: Hive Tree Card
    {
        let (tx, ty, tw, th) = layout.tree_rect;
        pal.draw_card(surf, tx, ty, tw, th, scale);
        let tree_sb = layout.scrollbar_rects(
            layout.tree_rect,
            0,
            layout.tree_content_h(state.tree_rows.len()),
            state.tree_scroll_y,
        );
        let usable_w = tw - px1 * 2 - if tree_sb.is_some() { layout.scroll_w } else { 0 };
        let clip_top = ty + px1;
        let clip_bot = ty + th - px1;
        let first_idx = (state.tree_scroll_y / layout.row_h).max(0) as usize;
        let visible_rows = ((clip_bot - clip_top) / layout.row_h + 2) as usize;
        let end_idx = (first_idx + visible_rows).min(state.tree_rows.len());

        for idx in first_idx..end_idx {
            let row = &state.tree_rows[idx];
            let ry = clip_top + idx as i32 * layout.row_h - state.tree_scroll_y;
            if ry + layout.row_h <= clip_top || ry >= clip_bot {
                continue;
            }
            let row_clip_y0 = ry.max(clip_top);
            let row_clip_y1 = (ry + layout.row_h).min(clip_bot);
            let row_clip_h = row_clip_y1 - row_clip_y0;
            if row_clip_h <= 0 {
                continue;
            }

            let is_sel = row.path == state.selected_path;
            let is_hover = state.tree_hover == Some(idx);
            let indent_x = tx + px1 + s(4) + (row.depth as i32) * layout.indent;
            let icon_x = indent_x + layout.indent;
            let label_x = icon_x + layout.icon_sz + s(5);

            // Selection / hover pill inset cleanly inside card
            let bar_x = tx + s(4);
            let bar_w = (usable_w - s(6)).max(0);
            let pill_y = row_clip_y0 + s(1);
            let pill_h = (row_clip_h - s(2)).max(1);
            let row_r = pal.rad(6, bar_w, pill_h, scale);

            let fg = if is_sel {
                let bg = if state.focus == PaneFocus::Tree {
                    pal.row_sel
                } else {
                    pal.selected_inactive
                };
                modern_ui::fill_rounded_rect(surf, bar_x, pill_y, bar_w, pill_h, row_r, bg);
                if state.focus == PaneFocus::Tree {
                    modern_ui::stroke_rounded_rect(surf, bar_x, pill_y, bar_w, pill_h, row_r, px1, pal.accent_border);
                    let ind_w = s(3).max(2);
                    let ind_h = (pill_h - s(6)).max(4);
                    let ind_y = pill_y + (pill_h - ind_h) / 2;
                    modern_ui::fill_rounded_rect(surf, bar_x + s(2), ind_y, ind_w, ind_h, ind_w / 2, pal.accent);
                    pal.row_sel_text
                } else {
                    pal.table_text
                }
            } else {
                if is_hover {
                    modern_ui::fill_rounded_rect(surf, bar_x, pill_y, bar_w, pill_h, row_r, pal.hover_list);
                }
                pal.table_text
            };

            // Only draw icon/chevron/text if row is mostly inside clip
            if ry >= clip_top - s(2) && ry + layout.row_h <= clip_bot + s(4) {
                let icon_y = ry + (layout.row_h - layout.icon_sz) / 2;
                if row.has_children {
                    icons::draw_branch_chevron(
                        surf,
                        indent_x,
                        icon_y,
                        layout.icon_sz,
                        row.is_expanded,
                        pal.chevron,
                    );
                }
                if row.path.is_empty() {
                    icons::draw_computer_icon(surf, icon_x, icon_y, layout.icon_sz);
                } else {
                    icons::draw_folder_icon(surf, icon_x, icon_y, layout.icon_sz, is_sel);
                }

                // Inline rename overlay or text label
                if let Some(InlineRename::Key {
                    path: ref rpath,
                    ref input,
                }) = state.inline_rename
                {
                    if *rpath == row.path {
                        let rw = (tx + px1 + usable_w - label_x - s(4)).max(s(60));
                        draw_text_input(
                            surf,
                            text,
                            (label_x - s(2), ry + s(1), rw, (layout.row_h - s(2)).max(12)),
                            input,
                            true,
                            false,
                            Some(pal.accent),
                            scale,
                            pal,
                        );
                        continue;
                    }
                }
                let avail_w = (tx + px1 + usable_w - label_x - s(6)).max(1);
                let row_lbl = if row.path.is_empty() {
                    crate::i18n::tr("Computer")
                } else {
                    row.label.as_str()
                };
                let role = if is_sel && state.focus == PaneFocus::Tree {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                };
                let elided = text.elide_right(row_lbl, avail_w, 12.0, scale, role);
                let text_y = text.optical_baseline_y(ry, layout.row_h, 12.0, scale, role);
                surf.draw_text(text, label_x, text_y, tx + px1 + usable_w - s(4), &elided, 12.0, scale, role, fg);
            }
        }

        if let Some(sb) = tree_sb {
            let tx_sb = sb.track_x - s(2);
            let vis_w = (sb.track_w - s(4)).max(3);
            let vis_h = (sb.thumb_h - s(4)).max(6);
            let sb_r = pal.rad(4, vis_w, sb.thumb_h, scale);
            surf.fill_rect(tx_sb, sb.track_y, sb.track_w, sb.track_h, pal.scroll_bg);
            modern_ui::fill_rounded_rect(
                surf,
                tx_sb + s(2),
                sb.thumb_y + s(2),
                vis_w,
                vis_h,
                sb_r,
                pal.scroll_thumb,
            );
        }
        finish_card_frame(surf, tx, ty, tw, th, scale, pal);
    }

    // 5. Elevated Right Pane: Key/Value Card
    {
        let (vx, vy, vw, vh) = layout.vals_rect;
        pal.draw_card(surf, vx, vy, vw, vh, scale);

        // Header row (`card2` band)
        let hy = vy + px1;
        let hh = layout.vals_header_h;
        let vals_sb = layout.scrollbar_rects(
            layout.vals_rect,
            hh,
            layout.vals_content_h(state.value_rows.len()),
            state.vals_scroll_y,
        );
        let right_edge = vx + vw - px1;
        let row_right = right_edge - if vals_sb.is_some() { layout.scroll_w } else { 0 };
        let (c0_w, c1_w, c2_w) = layout.table_col_widths(vals_sb.is_some());
        let c0_x = vx + px1;
        let c1_x = c0_x + c0_w;
        let c2_x = c1_x + c1_w;

        surf.fill_rect(c0_x, hy, (vw - px1 * 2).max(1), hh, pal.table_header);
        let hdr_text_y = text.optical_baseline_y(hy, hh, 11.5, scale, FontRole::UiBold);
        if c0_w > s(14) {
            let h_name = text.elide_right(crate::i18n::tr("Name"), (c1_x - c0_x - s(14)).max(1), 11.5, scale, FontRole::UiBold);
            surf.draw_text(text, c0_x + s(10), hdr_text_y, c1_x - s(4), &h_name, 11.5, scale, FontRole::UiBold, pal.text_dim);
        }
        if col_visible(c1_w) && c1_w > s(12) {
            let h_type = text.elide_right(crate::i18n::tr("Type"), (c2_x - c1_x - s(12)).max(1), 11.5, scale, FontRole::UiBold);
            surf.draw_text(text, c1_x + s(8), hdr_text_y, c2_x - s(4), &h_type, 11.5, scale, FontRole::UiBold, pal.text_dim);
            surf.fill_rect(c1_x - px1, hy + s(5), px1, (hh - s(10)).max(2), pal.header_line);
        }
        if col_visible(c2_w) && c2_w > s(12) {
            let h_data = text.elide_right(crate::i18n::tr("Data"), (row_right - c2_x - s(12)).max(1), 11.5, scale, FontRole::UiBold);
            surf.draw_text(text, c2_x + s(8), hdr_text_y, row_right - s(4), &h_data, 11.5, scale, FontRole::UiBold, pal.text_dim);
            surf.fill_rect(c2_x - px1, hy + s(5), px1, (hh - s(10)).max(2), pal.header_line);
        } else if col_visible(c1_w) {
            surf.fill_rect(c1_x - px1, hy + s(5), px1, (hh - s(10)).max(2), pal.header_line);
        }
        surf.fill_rect(c0_x, hy + hh - px1, (vw - px1 * 2).max(1), px1, pal.line);

        // Value rows
        let clip_top = hy + hh;
        let clip_bot = vy + vh - px1;

        let first_idx = (state.vals_scroll_y / layout.row_h).max(0) as usize;
        let visible_rows = ((clip_bot - clip_top) / layout.row_h + 2) as usize;
        let end_idx = (first_idx + visible_rows).min(state.value_rows.len());

        for idx in first_idx..end_idx {
            let row = &state.value_rows[idx];
            let ry = clip_top + idx as i32 * layout.row_h - state.vals_scroll_y;
            if ry + layout.row_h <= clip_top || ry >= clip_bot {
                continue;
            }
            let y0 = ry.max(clip_top);
            let y1 = (ry + layout.row_h).min(clip_bot);
            let rh = y1 - y0;
            if rh <= 0 {
                continue;
            }

            let is_sel = state.selected_vals.contains(&idx);
            let is_hover = state.vals_hover == Some(idx);
            let row_w = (row_right - c0_x).max(0);
            let pill_x = c0_x + s(4);
            let pill_w = (row_w - s(8)).max(0);
            let pill_y = y0 + s(1);
            let pill_h = (rh - s(2)).max(1);
            let row_r = pal.rad(6, pill_w, pill_h, scale);

            // Subtle alternating row tint
            if idx % 2 == 1 && !is_sel && !is_hover {
                surf.fill_rect(c0_x, y0, row_w, rh, pal.row_alt);
            }

            let fg = if is_sel {
                let bg = if state.focus == PaneFocus::Values {
                    pal.row_sel
                } else {
                    pal.selected_inactive
                };
                modern_ui::fill_rounded_rect(surf, pill_x, pill_y, pill_w, pill_h, row_r, bg);
                if state.focus == PaneFocus::Values {
                    modern_ui::stroke_rounded_rect(surf, pill_x, pill_y, pill_w, pill_h, row_r, px1, pal.accent_border);
                    let ind_w = s(3).max(2);
                    let ind_h = (pill_h - s(6)).max(4);
                    let ind_y = pill_y + (pill_h - ind_h) / 2;
                    modern_ui::fill_rounded_rect(surf, pill_x + s(2), ind_y, ind_w, ind_h, ind_w / 2, pal.accent);
                    pal.row_sel_text
                } else {
                    pal.table_text
                }
            } else {
                if is_hover {
                    modern_ui::fill_rounded_rect(surf, pill_x, pill_y, pill_w, pill_h, row_r, pal.hover_list);
                }
                pal.table_text
            };

            if ry >= clip_top - s(2) && ry + layout.row_h <= clip_bot + s(4) {
                let icon_x = c0_x + s(10);
                let icon_y = ry + (layout.row_h - layout.icon_sz) / 2;
                icons::draw_value_icon(
                    surf,
                    text,
                    icon_x,
                    icon_y,
                    layout.icon_sz,
                    scale,
                    row.is_numeric,
                );

                let text_y = text.optical_baseline_y(ry, layout.row_h, 12.0, scale, FontRole::UiRegular);
                let name_x = icon_x + layout.icon_sz + s(6);
                let name_w = (c1_x - name_x - s(6)).max(0);

                let mut drew_inline = false;
                if let Some(InlineRename::Value {
                    row_idx,
                    ref input,
                    ..
                }) = state.inline_rename
                {
                    if row_idx == idx && name_w > s(12) {
                        draw_text_input(
                            surf,
                            text,
                            (name_x - s(2), ry + s(1), name_w + s(4), (layout.row_h - s(2)).max(12)),
                            input,
                            true,
                            false,
                            Some(pal.accent),
                            scale,
                            pal,
                        );
                        drew_inline = true;
                    }
                }
                if !drew_inline && name_w > 0 {
                    let disp_name = if row.name.is_none() {
                        crate::i18n::tr("(Default)")
                    } else {
                        row.display_name.as_str()
                    };
                    let el_name =
                        text.elide_right(disp_name, name_w, 12.0, scale, FontRole::UiRegular);
                    let name_fg = if row.name.is_none() && !is_sel {
                        pal.text_dim
                    } else {
                        fg
                    };
                    surf.draw_text(text, name_x, text_y, (c1_x - s(4)).max(name_x), &el_name, 12.0, scale, FontRole::UiRegular, name_fg);
                }

                // Type badge pill (`REG_SZ`, `REG_DWORD`, `BOOL`, etc.)
                if col_visible(c1_w) && c1_w > s(16) {
                    let col1_avail = (c2_x - c1_x - s(10)).max(1);
                    let badge_tw = text.measure_width(&row.reg_type, 10.5, scale, FontRole::UiBold);
                    let badge_w = (badge_tw + s(14)).min(col1_avail);
                    let badge_h = (layout.row_h - s(6)).max(s(14));
                    let badge_x = c1_x + s(6);
                    let badge_y = ry + (layout.row_h - badge_h) / 2;
                    let (b_bg, b_fg, b_bdr) = pal.type_badge_colors(&row.reg_type);
                    draw_badge_pill(
                        surf,
                        text,
                        badge_x,
                        badge_y,
                        badge_w,
                        badge_h,
                        &row.reg_type,
                        b_bg,
                        b_fg,
                        b_bdr,
                        scale,
                        pal,
                    );
                }

                if col_visible(c2_w) && c2_w > s(16) {
                    let data_w = (row_right - c2_x - s(14)).max(1);
                    let disp_data = if row.name.is_none() && row.data_text == "(value not set)" {
                        crate::i18n::tr("(value not set)")
                    } else {
                        row.data_text.as_str()
                    };
                    let el_data = text.elide_right(disp_data, data_w, 12.0, scale, FontRole::UiRegular);
                    let data_fg = if row.name.is_none() && !is_sel {
                        pal.text_dim
                    } else {
                        fg
                    };
                    surf.draw_text(
                        text,
                        c2_x + s(8),
                        text_y,
                        (row_right - s(6)).max(c2_x + s(8)),
                        &el_data,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        data_fg,
                    );
                }
            }
        }

        if let Some(sb) = vals_sb {
            let tx_sb = sb.track_x - s(2);
            let vis_w = (sb.track_w - s(4)).max(3);
            let vis_h = (sb.thumb_h - s(4)).max(6);
            let sb_r = pal.rad(4, vis_w, sb.thumb_h, scale);
            surf.fill_rect(tx_sb, sb.track_y, sb.track_w, sb.track_h, pal.scroll_bg);
            modern_ui::fill_rounded_rect(
                surf,
                tx_sb + s(2),
                sb.thumb_y + s(2),
                vis_w,
                vis_h,
                sb_r,
                pal.scroll_thumb,
            );
        }
        finish_card_frame(surf, vx, vy, vw, vh, scale, pal);
    }

    // 6. Status Bar
    if let Some((sx, sy, sw, sh)) = layout.status_rect {
        surf.fill_rect(sx, sy, sw, sh, pal.status);
        surf.fill_rect(sx, sy, sw, px1, pal.line);
        let pad = s(10);
        let status_disp = crate::i18n::status_display(&state.status_text);
        let elided = text.elide_right(&status_disp, (sw - pad * 2).max(1), 11.5, scale, FontRole::UiRegular);
        let ty = text.optical_baseline_y(sy, sh, 11.5, scale, FontRole::UiRegular);
        surf.draw_text(text, sx + pad, ty, sx + sw - pad, &elided, 11.5, scale, FontRole::UiRegular, pal.text_dim);
    }
}

#[cfg(test)]
mod contrast_tests {
    use super::*;

    /// Pitch-black, pure-white and mid-tone accents must never blend into the window.
    #[test]
    fn accent_stays_visible_and_readable() {
        for light in [false, true] {
            for acc in ["#000000", "#ffffff", "#202020", "#f0f0f0", "#ffff00", "#0078d7"] {
                let p = Palette::for_palette_style(ModernPaletteId::TitaniumNeon, light, acc, false);
                let r = nfua_common_rs::theme::contrast_ratio_rgb(p.accent, p.window);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(p.on_accent, nfua_common_rs::theme::contrast_ink(p.accent), "{acc} light={light}");
            }
        }
    }

    #[test]
    fn type_badges_and_cozy_warm_overrides_have_legible_contrast() {
        for light in [false, true] {
            let p = Palette::for_palette_style(ModernPaletteId::TitaniumNeon, light, "#3898ff", false);
            for ty in ["REG_SZ", "REG_DWORD", "BOOL", "GVariant(s)"] {
                let (bg, fg, _) = p.type_badge_colors(ty);
                let ratio = theme::contrast_ratio_rgb(fg, bg);
                assert!(ratio >= 4.5, "{ty} light={light}: contrast {ratio:.2}");
            }
            assert!(theme::contrast_ratio_rgb(p.ro_badge_fg, p.ro_badge_bg) >= 4.5);
        }

        // Cozy Warm light override (Warm Cream)
        let mut ov = serde_json::Map::new();
        ov.insert("canvas".into(), serde_json::json!("#faf5eb"));
        ov.insert("card".into(), serde_json::json!("#fffdf8"));
        ov.insert("text".into(), serde_json::json!("#2c241e"));
        ov.insert("muted".into(), serde_json::json!("#645549"));
        let warm_tok = resolve_tokens(ModernPaletteId::TitaniumNeon, true, "#c85a32", &ov);
        assert_eq!(warm_tok.canvas, (0xfa, 0xf5, 0xeb));
        assert_eq!(warm_tok.card, (0xff, 0xfd, 0xf8));
        assert!(theme::contrast_ratio_rgb(warm_tok.text, warm_tok.card) >= 7.0);

        // UiStyle::Classic collapses all radii to 0; Modern uses rounded radii
        let sharp = Palette::for_palette_style(ModernPaletteId::TitaniumNeon, false, "#0078d7", true);
        assert_eq!(sharp.card_rad(200, 120, 2.0), 0);
        assert_eq!(sharp.pill_rad(100, 60, 2.0), 0);
        let round = Palette::for_palette_style(ModernPaletteId::TitaniumNeon, false, "#0078d7", false);
        assert_eq!(round.card_rad(200, 120, 2.0), 24);
        assert_eq!(round.pill_rad(100, 60, 2.0), 30);
    }

    #[test]
    fn offscreen_render_modern_and_classic_both_themes() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let mut reg = Registry::new();
        let mut ui = UiState::new();
        ui.select_key(&mut reg, crate::registry::parse_path("HKLM\\SOFTWARE"), None);
        let lay = MainLayout::compute(1600, 1000, 2.0, &ui, &mut text);
        for light in [false, true] {
            for sharp in [false, true] {
                let pal = Palette::for_palette_style(
                    ModernPaletteId::TitaniumNeon,
                    light,
                    "#3898ff",
                    sharp,
                );
                let mut surf = ShmSurface::new_offscreen(1600, 1000);
                render_main_window(&mut surf, &mut text, &ui, &lay, &pal);
                assert_ne!(surf.pixels()[0..4], [0, 0, 0, 0]);
            }
        }
    }

    #[test]
    fn ukrainian_main_window_renders_distinct_non_overlapping_chrome() {
        static LOCALE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        struct LocaleReset(&'static str);
        impl Drop for LocaleReset {
            fn drop(&mut self) {
                let _ = nfua_common_rs::i18n::set_active_locale(self.0);
            }
        }
        let _guard = LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = nfua_common_rs::i18n::current_locale();
        let _reset = LocaleReset(prev);

        let Some(mut text) = TextEngine::new(None) else { return };
        let mut reg = Registry::new();
        let mut ui = UiState::new();
        ui.select_key(&mut reg, crate::registry::parse_path("HKLM\\SOFTWARE"), None);
        let pal = Palette::for_palette_style(
            ModernPaletteId::TitaniumNeon,
            false,
            "#3898ff",
            false,
        );

        let _ = nfua_common_rs::i18n::set_active_locale("en");
        let lay_en = MainLayout::compute(1600, 1000, 2.0, &ui, &mut text);
        let mut surf_en = ShmSurface::new_offscreen(1600, 1000);
        render_main_window(&mut surf_en, &mut text, &ui, &lay_en, &pal);

        let _ = nfua_common_rs::i18n::set_active_locale("uk");
        let lay_uk = MainLayout::compute(1600, 1000, 2.0, &ui, &mut text);
        for w in lay_uk.menu_item_rects.windows(2) {
            assert!(w[0].0 + w[0].2 < w[1].0, "uk menubar rects overlapped: {w:?}");
        }
        let mut surf_uk = ShmSurface::new_offscreen(1600, 1000);
        render_main_window(&mut surf_uk, &mut text, &ui, &lay_uk, &pal);
        assert_ne!(surf_en.pixels(), surf_uk.pixels());
    }
}

#[cfg(test)]
mod qa_tests {
    use super::*;
    use crate::registry::parse_path;
    use crate::registry::tests::{sandbox, Sandbox};
    use std::fs;

    /// A settings folder with many files (a long tree) and one file with many values.
    fn long_registry() -> (Registry, Sandbox) {
        let (reg, sb) = sandbox("long");
        for i in 0..60 {
            let d = sb.root.join(format!("chan{i:02}"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("x.json"), format!("{{\"x\": {i}}}")).unwrap();
        }
        let vals: Vec<String> = (0..80).map(|i| format!("\"v{i:02}\": {i}")).collect();
        fs::write(
            sb.root.join("chan59/deep.json"),
            format!("{{{}}}", vals.join(", ")),
        )
        .unwrap();
        (reg, sb)
    }

    #[test]
    fn collapsing_an_ancestor_moves_the_selection_up_to_it() {
        // Manual QA 2026-12-03: collapsing "Computer" left the selection (and its values and
        // address) on a row that was no longer in the tree.
        let mut reg = Registry::new();
        let mut ui = UiState::new();
        ui.select_key(&mut reg, parse_path("HKCU\\Software"), None);
        assert!(ui.selected_tree_idx().is_some());
        ui.collapse(&mut reg, &[]);
        assert!(ui.selected_path.is_empty(), "{:?}", ui.selected_path);
        assert_eq!(ui.selected_tree_idx(), Some(0));
        assert_eq!(ui.tree_rows.len(), 1);
        assert!(ui.value_rows.is_empty(), "Computer has no values");
        assert_eq!(ui.address_input.text, "Computer");

        // Collapsing the selected key itself or an unrelated key keeps the selection.
        ui.select_key(&mut reg, parse_path("HKCU\\Software"), None);
        let sel = ui.selected_path.clone();
        ui.collapse(&mut reg, &parse_path("HKLM"));
        assert_eq!(ui.selected_path, sel);
        ui.collapse(&mut reg, &sel);
        assert_eq!(ui.selected_path, sel);
        assert!(ui.selected_tree_idx().is_some());
    }

    #[test]
    fn find_hit_reveals_the_key_in_the_tree_and_the_value_in_the_list() {
        // Manual QA 2026-12-03: a value hit scrolled only the value list; the key stayed off-screen.
        let (mut reg, _sb) = long_registry();
        let mut ui = UiState::new();
        let key = parse_path("HKCU\\Software\\NFUA\\chan59\\deep");
        ui.select_key(&mut reg, key, Some("v79"));
        let (row_h, tree_vh, vals_vh) = (38, 38 * 20, 38 * 20);
        ui.reveal_selection(tree_vh, vals_vh, row_h);
        let t = ui.selected_tree_idx().unwrap() as i32 * row_h;
        assert!(t >= ui.tree_scroll_y && t + row_h <= ui.tree_scroll_y + tree_vh, "tree row hidden");
        let v = ui.active_val.unwrap() as i32 * row_h;
        assert!(v >= ui.vals_scroll_y && v + row_h <= ui.vals_scroll_y + vals_vh, "value row hidden");
    }

    #[test]
    fn hover_follows_the_rows_that_scroll_under_the_pointer() {
        // Manual QA 2026-12-03: after a wheel scroll the hover bar stayed on the old row.
        let Some(mut text) = TextEngine::new(None) else { return };
        let (mut reg, _sb) = long_registry();
        let mut ui = UiState::new();
        ui.select_key(&mut reg, parse_path("HKCU\\Software\\NFUA\\chan59\\deep"), None);
        let lay = MainLayout::compute(1720, 1120, 2.0, &ui, &mut text);
        let px1 = 2;
        let x = lay.vals_rect.0 + lay.vals_rect.2 / 2;
        let y = lay.vals_rect.1 + px1 + lay.vals_header_h + lay.row_h * 3 + lay.row_h / 2;
        assert_eq!(lay.hover_at(&ui, x, y).2, Some(3));
        ui.vals_scroll_y = lay.row_h * 5;
        assert_eq!(lay.hover_at(&ui, x, y).2, Some(8));
        // Same for the tree pane.
        let tx = lay.tree_rect.0 + lay.tree_rect.2 / 2;
        let ty = lay.tree_rect.1 + px1 + lay.row_h / 2;
        assert_eq!(lay.hover_at(&ui, tx, ty).1, Some(0));
        ui.tree_scroll_y = lay.row_h * 2;
        assert_eq!(lay.hover_at(&ui, tx, ty).1, Some(2));
        // Menubar.
        let m = lay.menu_item_rects[3];
        assert_eq!(lay.hover_at(&ui, m.0 + 2, m.1 + 2).0, Some(3));
    }

    #[test]
    fn menubar_access_keys() {
        let keys: Vec<Option<usize>> = "fevahx".bytes().map(|b| menubar_mnemonic(b as u32)).collect();
        assert_eq!(keys, vec![Some(0), Some(1), Some(2), Some(3), Some(4), None]);
        assert_eq!(menubar_mnemonic('F' as u32), Some(0));
        assert_eq!(MENUBAR_ITEMS[3], "Favorites");
        assert_eq!(menubar_mnemonic(0xffc0), None); // F3 is not a letter
    }

    #[test]
    fn vscrollbar_drag_track_clamp_and_narrow_cols() {
        let Some(mut text) = TextEngine::new(None) else { return };
        let (mut reg, _sb) = long_registry();
        let mut ui = UiState::new();
        ui.select_key(&mut reg, parse_path("HKCU\\Software\\NFUA\\chan59\\deep"), None);

        let lay = MainLayout::compute(900, 420, 1.0, &ui, &mut text);
        let sb = lay
            .scrollbar_rects(
                lay.vals_rect,
                lay.vals_header_h,
                lay.vals_content_h(ui.value_rows.len()),
                ui.vals_scroll_y,
            )
            .expect("vals scrollbar");
        assert!(sb.thumb_h >= VScrollbar::min_thumb_px(sb.track_w, sb.track_h));
        assert!(sb.hit_w >= 16);

        let (grab, jumped) = sb.on_press(sb.track_x + 1, sb.thumb_y + 2).expect("thumb press");
        assert!(jumped.is_none());
        let scrolled = sb.drag_scroll(sb.thumb_y + 80, grab);
        assert!(scrolled > 0 && scrolled <= sb.max_scroll);

        // Resize grow to fit all rows clears scroll offset via clamp_to_optional
        ui.vals_scroll_y = scrolled;
        let tall = MainLayout::compute(900, 4000, 1.0, &ui, &mut text);
        let no_sb = tall.scrollbar_rects(
            tall.vals_rect,
            tall.vals_header_h,
            tall.vals_content_h(ui.value_rows.len()),
            ui.vals_scroll_y,
        );
        assert!(no_sb.is_none());
        VScrollbar::clamp_to_optional(&mut ui.vals_scroll_y, no_sb.as_ref());
        assert_eq!(ui.vals_scroll_y, 0);

        // Narrow pane clamping never overflows vals_rect
        let narrow = MainLayout::compute(260, 420, 1.0, &ui, &mut text);
        let (c0, c1, c2) = narrow.table_col_widths(true);
        assert!(c0 + c1 + c2 <= narrow.vals_rect.2);
    }
}
