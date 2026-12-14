//! Reusable crisp HiDPI **Code C / C6 — Titanium Neon** UI primitives & text-field helpers
//! for `nfua-accounts-rs`, powered by `nfua_common_rs::modern_ui`.

use crate::palette::Palette;
use crate::pictures;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// Overwrite all allocated bytes (including spare capacity) of `s` with zeroes using volatile
/// writes + a compiler fence so dead-store elimination cannot elide secret wiping.
pub fn zeroize_string(s: &mut String) {
    // SAFETY: writing zeroes to allocated UTF-8 buffer bytes leaves valid empty UTF-8 once len=0.
    let v = unsafe { s.as_mut_vec() };
    for b in v.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    for slot in v.spare_capacity_mut() {
        unsafe { std::ptr::write_volatile(slot.as_mut_ptr(), 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    v.clear();
}

/// Password/secret string that redacts `Debug` output and volatile-wipes its heap buffer on drop.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(s: String) -> Self {
        Self(s)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        zeroize_string(&mut self.0);
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString([REDACTED])")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.clear();
    }
}

#[derive(Debug, Clone, Default)]
pub struct TextField {
    pub value: String,
    pub cursor: usize,
    pub masked: bool,
    pub readonly: bool,
    pub max_len: usize,
    pub placeholder: String,
}

impl Drop for TextField {
    fn drop(&mut self) {
        if self.masked {
            zeroize_string(&mut self.value);
        }
    }
}

impl TextField {
    pub fn new(value: impl Into<String>, max_len: usize) -> Self {
        let v = value.into();
        let cur = v.chars().count();
        Self {
            value: v,
            cursor: cur,
            masked: false,
            readonly: false,
            max_len,
            placeholder: String::new(),
        }
    }

    pub fn password(max_len: usize) -> Self {
        Self {
            value: String::new(),
            cursor: 0,
            masked: true,
            readonly: false,
            max_len,
            placeholder: String::new(),
        }
    }

    pub fn with_placeholder(mut self, p: impl Into<String>) -> Self {
        self.placeholder = p.into();
        self
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        if self.masked {
            zeroize_string(&mut self.value);
        }
        self.value = text.into();
        self.cursor = self.value.chars().count();
    }

    pub fn clear(&mut self) {
        if self.masked {
            zeroize_string(&mut self.value);
        } else {
            self.value.clear();
        }
        self.cursor = 0;
    }

    /// Move out the text as a zeroizing [`SecretString`] and wipe the field buffer.
    pub fn take_secret(&mut self) -> SecretString {
        let out = SecretString::new(std::mem::take(&mut self.value));
        self.cursor = 0;
        out
    }

    fn byte_index(&self, char_idx: usize) -> usize {
        self.value
            .char_indices()
            .nth(char_idx)
            .map(|(i, _)| i)
            .unwrap_or(self.value.len())
    }

    pub fn insert_char(&mut self, ch: char) -> bool {
        if self.readonly || self.value.chars().count() >= self.max_len {
            return false;
        }
        let b = self.byte_index(self.cursor);
        self.value.insert(b, ch);
        self.cursor += 1;
        true
    }

    pub fn insert_str(&mut self, s: &str) -> bool {
        if self.readonly {
            return false;
        }
        let mut changed = false;
        for ch in s.chars() {
            if ch == '\n' || ch == '\r' || (ch as u32) < 32 {
                continue;
            }
            if !self.insert_char(ch) {
                break;
            }
            changed = true;
        }
        changed
    }

    pub fn backspace(&mut self) -> bool {
        if self.readonly || self.cursor == 0 {
            return false;
        }
        let prev = self.cursor - 1;
        let b0 = self.byte_index(prev);
        let b1 = self.byte_index(self.cursor);
        self.value.replace_range(b0..b1, "");
        self.cursor = prev;
        true
    }

    pub fn delete(&mut self) -> bool {
        let len = self.value.chars().count();
        if self.readonly || self.cursor >= len {
            return false;
        }
        let b0 = self.byte_index(self.cursor);
        let b1 = self.byte_index(self.cursor + 1);
        self.value.replace_range(b0..b1, "");
        true
    }

    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        let len = self.value.chars().count();
        if self.cursor < len {
            self.cursor += 1;
        }
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.value.chars().count();
    }

    pub fn display_text(&self) -> String {
        if self.masked {
            "•".repeat(self.value.chars().count())
        } else {
            self.value.clone()
        }
    }
}

pub fn px(logical: f32, scale: f32) -> i32 {
    (logical * scale).round() as i32
}

/// Word-wrap `text` into lines that fit within `max_w_phys` physical pixels.
pub fn wrap_lines(
    text_engine: &mut TextEngine,
    text: &str,
    max_w_phys: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let budget = max_w_phys.max(40);
    let mut out = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text_engine.measure_width(&cand, logical_px, scale, role) <= budget || cur.is_empty()
            {
                cur = cand;
            } else {
                out.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Draw a single line of text vertically centered inside `[y, y + h)`, eliding with "…".
#[allow(clippy::too_many_arguments)]
pub fn draw_text_vcenter(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    x: i32,
    y: i32,
    h: i32,
    clip_max_x: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
) -> i32 {
    // Text wider than its slot ends in "…" instead of being cut mid-letter.
    let shown = text_engine.elide_right(text, clip_max_x - x, logical_px, scale, role);
    draw_text_vcenter_clipped(
        surf, text_engine, x, y, h, clip_max_x, &shown, logical_px, scale, role, color,
    )
}

/// Like [`draw_text_vcenter`] but hard-clipped at `clip_max_x` (text fields scroll instead).
#[allow(clippy::too_many_arguments)]
fn draw_text_vcenter_clipped(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    x: i32,
    y: i32,
    h: i32,
    clip_max_x: i32,
    shown: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
) -> i32 {
    let (asc, desc, _) = text_engine.line_metrics(logical_px, scale, role);
    let text_h = asc + desc;
    let baseline = y + (h - text_h) / 2 + asc;
    let bw = surf.width();
    let bh = surf.height();
    text_engine.draw_line_bgra(
        surf.pixels_mut(),
        bw,
        bh,
        x,
        baseline,
        clip_max_x,
        shown,
        logical_px,
        scale,
        role,
        color,
    )
}

/// Draw multi-line wrapped text starting at `(x, y)` and return total height consumed.
#[allow(clippy::too_many_arguments)]
pub fn draw_wrapped_text(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
) -> i32 {
    let lines = wrap_lines(text_engine, text, max_w, logical_px, scale, role);
    let (asc, _, lh) = text_engine.line_metrics(logical_px, scale, role);
    let step = lh.max(px(logical_px + 3.5, scale));
    let bw = surf.width();
    let bh = surf.height();
    for (i, line) in lines.iter().enumerate() {
        let base = y + (i as i32) * step + asc;
        if !line.is_empty() {
            text_engine.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                x,
                base,
                x + max_w,
                line,
                logical_px,
                scale,
                role,
                color,
            );
        }
    }
    (lines.len() as i32) * step
}

/// Draw a **Code C** full-pill button (accent primary when `is_default`, elevated surface otherwise).
#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    icons: &mut IconLoader,
    rect: Rect,
    label: &str,
    shield: bool,
    enabled: bool,
    hovered: bool,
    is_default: bool,
    scale: f32,
    pal: &Palette,
) {
    let bw = px(1.0, scale).max(1);
    let rad = ModernTokens::radius_px(pal.tok.r_pill, rect.w, rect.h, scale);
    let (bg, bdr_opt, fg, role) = if !enabled {
        (
            pal.tok.card2,
            Some(pal.tok.border),
            pal.disabled_text,
            if is_default {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            },
        )
    } else if is_default {
        (
            if hovered { pal.accent_hover } else { pal.accent },
            None,
            pal.accent_ink,
            FontRole::UiBold,
        )
    } else {
        (
            if hovered {
                pal.button_hover
            } else {
                pal.button
            },
            Some(if hovered {
                pal.tok.border_strong
            } else {
                pal.tok.border
            }),
            pal.text,
            FontRole::UiRegular,
        )
    };

    fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, bg);
    if let Some(bdr) = bdr_opt {
        stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, bw, bdr);
    }

    let ic_sz = if shield { px(14.0, scale) } else { 0 };
    let gap = if shield { px(6.0, scale) } else { 0 };
    let tw = text_engine.measure_width(label, 12.0, scale, role);
    let total_w = ic_sz + gap + tw;
    let start_x = rect.x + (rect.w - total_w) / 2;
    if shield {
        pictures::draw_admin_shield(
            surf,
            icons,
            start_x,
            rect.y + (rect.h - ic_sz) / 2,
            ic_sz,
            !enabled,
        );
    }
    draw_text_vcenter(
        surf,
        text_engine,
        start_x + ic_sz + gap,
        rect.y,
        rect.h,
        rect.x + rect.w - px(8.0, scale),
        label,
        12.0,
        scale,
        role,
        fg,
    );
}

/// Draw a **Code C** destructive full-pill danger button (e.g. Delete Account).
#[allow(clippy::too_many_arguments)]
pub fn draw_danger_button(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    icons: &mut IconLoader,
    rect: Rect,
    label: &str,
    shield: bool,
    enabled: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) {
    let bw = px(1.0, scale).max(1);
    let rad = ModernTokens::radius_px(pal.tok.r_pill, rect.w, rect.h, scale);
    if !enabled {
        fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, pal.tok.card2);
        stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, bw, pal.tok.border);
    } else {
        let bg = if hovered {
            pal.danger_hover
        } else {
            pal.tok.danger
        };
        fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, bg);
    }

    let fg = if enabled {
        (255, 255, 255)
    } else {
        pal.disabled_text
    };
    let ic_sz = if shield { px(14.0, scale) } else { 0 };
    let gap = if shield { px(6.0, scale) } else { 0 };
    let tw = text_engine.measure_width(label, 12.0, scale, FontRole::UiBold);
    let total_w = ic_sz + gap + tw;
    let start_x = rect.x + (rect.w - total_w) / 2;
    if shield {
        pictures::draw_admin_shield(
            surf,
            icons,
            start_x,
            rect.y + (rect.h - ic_sz) / 2,
            ic_sz,
            !enabled,
        );
    }
    draw_text_vcenter(
        surf,
        text_engine,
        start_x + ic_sz + gap,
        rect.y,
        rect.h,
        rect.x + rect.w - px(8.0, scale),
        label,
        12.0,
        scale,
        FontRole::UiBold,
        fg,
    );
}

/// Measure & draw a semantic **Code C** full-pill badge (with optional leading status dot).
#[allow(clippy::too_many_arguments)]
pub fn draw_pill_badge(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    bg: (u8, u8, u8),
    fg: (u8, u8, u8),
    dot: Option<(u8, u8, u8)>,
    scale: f32,
    pal: &Palette,
) -> (i32, i32) {
    let h = px(22.0, scale);
    let pad_x = px(9.0, scale);
    let dot_sz = px(6.0, scale).max(5);
    let dot_gap = px(5.0, scale);
    let tw = text_engine.measure_width(label, 11.0, scale, FontRole::UiBold);
    let w = pad_x * 2 + tw + if dot.is_some() { dot_sz + dot_gap } else { 0 };
    let rad = ModernTokens::radius_px(pal.tok.r_pill, w, h, scale);
    let bw = px(1.0, scale).max(1);
    fill_rounded_rect(surf, x, y, w, h, rad, bg);
    let bdr = mix_rgb(bg, dot.unwrap_or(fg), 0.28);
    stroke_rounded_rect(surf, x, y, w, h, rad, bw, bdr);

    let mut tx = x + pad_x;
    if let Some(dc) = dot {
        fill_rounded_rect(surf, tx, y + (h - dot_sz) / 2, dot_sz, dot_sz, dot_sz / 2, dc);
        tx += dot_sz + dot_gap;
    }
    draw_text_vcenter(
        surf,
        text_engine,
        tx,
        y,
        h,
        x + w - px(4.0, scale),
        label,
        11.0,
        scale,
        FontRole::UiBold,
        fg,
    );
    (w, h)
}

/// Draw a sidebar navigation pill with active accent-soft surface and left accent bar.
#[allow(clippy::too_many_arguments)]
pub fn draw_nav_pill(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    rect: Rect,
    label: &str,
    badge_count: Option<usize>,
    active: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) {
    let rad = ModernTokens::radius_px(pal.tok.r_input, rect.w, rect.h, scale);
    let bw = px(1.0, scale).max(1);
    if active {
        fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, pal.accent_soft);
        let bdr = mix_rgb(pal.tok.border, pal.accent, if pal.light { 0.30 } else { 0.45 });
        stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, bw, bdr);
        let bar_w = px(pal.tok.accent_bar_w as f32, scale).max(3);
        let bar_h = (rect.h - px(12.0, scale)).max(px(10.0, scale));
        let bar_rad = if pal.corners.is_sharp() { 0 } else { bar_w / 2 };
        fill_rounded_rect(
            surf,
            rect.x + px(3.0, scale),
            rect.y + (rect.h - bar_h) / 2,
            bar_w,
            bar_h,
            bar_rad,
            pal.accent,
        );
    } else if hovered {
        fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, pal.tok.hover);
    }

    let role = if active {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let fg = if active || hovered {
        pal.text
    } else {
        pal.text_dim
    };

    let mut right_clip = rect.x + rect.w - px(10.0, scale);
    if let Some(cnt) = badge_count {
        let cs = cnt.to_string();
        let cw = text_engine.measure_width(&cs, 10.5, scale, FontRole::UiBold) + px(12.0, scale);
        let ch = px(18.0, scale);
        let cx = rect.x + rect.w - cw - px(8.0, scale);
        let cy = rect.y + (rect.h - ch) / 2;
        let bg = if active { pal.accent } else { pal.tok.card2 };
        let cfg = if active { pal.accent_ink } else { pal.text_dim };
        let badge_rad = pal.radius(pal.tok.r_pill, cw, ch, scale);
        fill_rounded_rect(surf, cx, cy, cw, ch, badge_rad, bg);
        draw_text_vcenter(
            surf,
            text_engine,
            cx + px(6.0, scale),
            cy,
            ch,
            cx + cw,
            &cs,
            10.5,
            scale,
            FontRole::UiBold,
            cfg,
        );
        right_clip = cx - px(6.0, scale);
    }

    draw_text_vcenter(
        surf,
        text_engine,
        rect.x + px(14.0, scale),
        rect.y,
        rect.h,
        right_clip,
        label,
        12.5,
        scale,
        role,
        fg,
    );
}

/// Measure & draw a group membership pill chip (active/accent or muted surface).
#[allow(clippy::too_many_arguments)]
pub fn draw_chip(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    active: bool,
    powerful: bool,
    hovered: bool,
    enabled: bool,
    scale: f32,
    pal: &Palette,
) -> Rect {
    let h = px(24.0, scale);
    let pad_x = px(10.0, scale);
    let dot_sz = px(6.0, scale).max(5);
    let dot_gap = px(6.0, scale);
    let role = if active {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let tw = text_engine.measure_width(label, 11.5, scale, role);
    let w = pad_x * 2 + dot_sz + dot_gap + tw;
    let rad = ModernTokens::radius_px(pal.tok.r_pill, w, h, scale);
    let bw = px(1.0, scale).max(1);

    let (bg, bdr, dot_col, fg) = if active {
        let base_col = if powerful { pal.tok.danger } else { pal.tok.success };
        let fill = if hovered && enabled {
            mix_rgb(pal.tok.card, base_col, if pal.light { 0.22 } else { 0.30 })
        } else {
            mix_rgb(pal.tok.card, base_col, if pal.light { 0.14 } else { 0.20 })
        };
        let border = mix_rgb(pal.tok.border, base_col, 0.55);
        (fill, border, base_col, pal.text)
    } else {
        let fill = if hovered && enabled {
            pal.tok.hover
        } else {
            pal.tok.card2
        };
        let border = if powerful {
            mix_rgb(pal.tok.border, pal.tok.danger, 0.45)
        } else if hovered && enabled {
            pal.tok.border_strong
        } else {
            pal.tok.border
        };
        let dot_c = if powerful {
            mix_rgb(pal.tok.danger, pal.tok.card2, 0.20)
        } else {
            mix_rgb(pal.tok.muted, pal.tok.card2, 0.35)
        };
        (
            fill,
            border,
            dot_c,
            if enabled { pal.text_dim } else { pal.disabled_text },
        )
    };

    fill_rounded_rect(surf, x, y, w, h, rad, bg);
    stroke_rounded_rect(surf, x, y, w, h, rad, bw, bdr);
    fill_rounded_rect(
        surf,
        x + pad_x,
        y + (h - dot_sz) / 2,
        dot_sz,
        dot_sz,
        dot_sz / 2,
        dot_col,
    );
    draw_text_vcenter(
        surf,
        text_engine,
        x + pad_x + dot_sz + dot_gap,
        y,
        h,
        x + w - px(6.0, scale),
        label,
        11.5,
        scale,
        role,
        fg,
    );
    Rect::new(x, y, w, h)
}

/// Draw a **Code C** `10 lpx` rounded text input box with accent focus ring and caret.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_field(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    rect: Rect,
    field: &TextField,
    focused: bool,
    enabled: bool,
    scale: f32,
    pal: &Palette,
) {
    let t = px(1.0, scale).max(1);
    let rad = ModernTokens::radius_px(pal.tok.r_input, rect.w, rect.h, scale);
    let editable = enabled && !field.readonly;
    let bg = if editable {
        pal.field
    } else {
        pal.tok.sidebar
    };
    let (bdr, bt) = if focused && editable {
        (pal.field_border_focus, px(2.0, scale).max(2))
    } else {
        (pal.tok.border_strong, t)
    };
    fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, bg);
    stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, bt, bdr);

    let pad = px(10.0, scale);
    let inner_x = rect.x + pad;
    let clip_x = rect.x + rect.w - pad;
    let full = field.display_text();
    // Scroll horizontally so the caret stays inside the field when the text is wider than it.
    let cursor = field.cursor.min(full.chars().count());
    let start = if focused && editable {
        field_scroll_start(
            |n| {
                let pre: String = full.chars().take(n).collect();
                text_engine.measure_width(&pre, 12.0, scale, FontRole::UiRegular)
            },
            cursor,
            clip_x - inner_x - px(2.0, scale),
        )
    } else {
        0
    };
    let disp: String = full.chars().skip(start).collect();
    if disp.is_empty() && !field.placeholder.is_empty() && full.is_empty() {
        draw_text_vcenter(
            surf,
            text_engine,
            inner_x,
            rect.y,
            rect.h,
            clip_x,
            &field.placeholder,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.disabled_text,
        );
    } else if !disp.is_empty() {
        let fg = if enabled {
            pal.field_text
        } else {
            pal.disabled_text
        };
        draw_text_vcenter_clipped(
            surf,
            text_engine,
            inner_x,
            rect.y,
            rect.h,
            clip_x,
            &disp,
            12.0,
            scale,
            FontRole::UiRegular,
            fg,
        );
    }

    if focused && editable {
        let prefix: String = disp.chars().take(cursor - start).collect();
        let cx = inner_x + text_engine.measure_width(&prefix, 12.0, scale, FontRole::UiRegular);
        if cx < clip_x {
            let ch = (rect.h - px(10.0, scale)).max(px(12.0, scale));
            surf.fill_rect(cx, rect.y + (rect.h - ch) / 2, t, ch, pal.accent);
        }
    }
}

/// First visible character of a single-line field so the caret at `cursor` fits in `avail`
/// pixels. `prefix_w(n)` is the width of the first `n` characters.
pub fn field_scroll_start(mut prefix_w: impl FnMut(usize) -> i32, cursor: usize, avail: i32) -> usize {
    let caret_w = prefix_w(cursor);
    if caret_w <= avail {
        return 0;
    }
    let mut start = 0;
    while start < cursor && caret_w - prefix_w(start) > avail {
        start += 1;
    }
    start
}

/// Draw a modern rounded checkbox with smooth checkmark.
#[allow(clippy::too_many_arguments)]
pub fn draw_checkbox(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    label: &str,
    checked: bool,
    enabled: bool,
    scale: f32,
    pal: &Palette,
) -> Rect {
    let box_sz = px(16.0, scale);
    let row_h = px(22.0, scale);
    let t = px(1.0, scale).max(1);
    let rad = pal.radius(5, box_sz, box_sz, scale);
    let by = y + (row_h - box_sz) / 2;
    let bdr = if !enabled {
        pal.tok.border
    } else if checked {
        pal.accent
    } else {
        pal.field_border
    };
    let fill = if checked && enabled {
        pal.accent
    } else if checked {
        pal.tok.border_strong
    } else {
        pal.field
    };
    fill_rounded_rect(surf, x, by, box_sz, box_sz, rad, fill);
    if !checked || !enabled {
        stroke_rounded_rect(surf, x, by, box_sz, box_sz, rad, t, bdr);
    }
    if checked {
        let ck = if enabled {
            pal.accent_ink
        } else {
            pal.disabled_text
        };
        let cx = x + px(3.5, scale);
        let cy = by + px(8.0, scale);
        let l1 = px(3.2, scale).max(2);
        let l2 = px(6.5, scale).max(4);
        let st = px(1.5, scale).max(1);
        for i in 0..=l1 {
            surf.fill_rect(cx + i, cy + i, st, st, ck);
        }
        for i in 0..=l2 {
            surf.fill_rect(cx + l1 + i, cy + l1 - i, st, st, ck);
        }
    }
    let tx = x + box_sz + px(8.0, scale);
    let fg = if enabled { pal.text } else { pal.disabled_text };
    let tw = draw_text_vcenter(
        surf,
        text_engine,
        tx,
        y,
        row_h,
        x + max_w,
        label,
        12.0,
        scale,
        FontRole::UiRegular,
        fg,
    );
    Rect::new(x, y, (box_sz + px(8.0, scale) + tw).min(max_w), row_h)
}

/// Draw a smooth anti-aliased **Code C** radio button with label.
#[allow(clippy::too_many_arguments)]
pub fn draw_radio(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    label: &str,
    selected: bool,
    enabled: bool,
    scale: f32,
    pal: &Palette,
) -> Rect {
    let sz = px(16.0, scale);
    let row_h = px(22.0, scale);
    let by = y + (row_h - sz) / 2;
    let bdr = if !enabled {
        pal.tok.border
    } else if selected {
        pal.accent
    } else {
        pal.field_border
    };
    let bw = if selected {
        px(2.0, scale).max(2)
    } else {
        px(1.5, scale).max(1)
    };
    fill_rounded_rect(surf, x, by, sz, sz, sz / 2, pal.field);
    stroke_rounded_rect(surf, x, by, sz, sz, sz / 2, bw, bdr);
    if selected {
        let dot = (sz / 2).max(4);
        let off = (sz - dot) / 2;
        fill_rounded_rect(
            surf,
            x + off,
            by + off,
            dot,
            dot,
            dot / 2,
            if enabled { pal.accent } else { pal.disabled_text },
        );
    }
    let tx = x + sz + px(8.0, scale);
    let fg = if enabled { pal.text } else { pal.disabled_text };
    let tw = draw_text_vcenter(
        surf,
        text_engine,
        tx,
        y,
        row_h,
        x + max_w,
        label,
        12.0,
        scale,
        if selected {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        },
        fg,
    );
    Rect::new(x, y, (sz + px(8.0, scale) + tw).min(max_w), row_h)
}

/// Draw a **Code C** pill toggle row (label left, `draw_toggle_switch` pill right) and return the
/// clickable toggle rect.
#[allow(clippy::too_many_arguments)]
pub fn draw_toggle_row(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    label: &str,
    on: bool,
    enabled: bool,
    scale: f32,
    pal: &Palette,
) -> Rect {
    let row_h = px(26.0, scale);
    let sw_w = px(42.0, scale);
    let sw_h = px(22.0, scale);
    let sw_x = x + w - sw_w;
    let sw_y = y + (row_h - sw_h) / 2;

    let fg = if enabled { pal.text } else { pal.disabled_text };
    draw_text_vcenter(
        surf,
        text_engine,
        x,
        y,
        row_h,
        sw_x - px(12.0, scale),
        label,
        12.5,
        scale,
        FontRole::UiBold,
        fg,
    );

    if enabled {
        draw_toggle_switch(surf, sw_x, sw_y, sw_w, sw_h, on, &pal.tok);
    } else {
        // Muted disabled pill switch
        let r = sw_h / 2;
        fill_rounded_rect(surf, sw_x, sw_y, sw_w, sw_h, r, pal.tok.border);
        let pad = (sw_h / 8).max(2);
        let knob = (sw_h - pad * 2).max(4);
        let kx = if on {
            sw_x + sw_w - pad - knob
        } else {
            sw_x + pad
        };
        fill_rounded_rect(surf, kx, sw_y + pad, knob, knob, knob / 2, pal.disabled_text);
    }
    Rect::new(x, y, w, row_h)
}

/// Draw a **Code C** `12 lpx` elevated card section with bold header title.
#[allow(clippy::too_many_arguments)]
pub fn draw_group_box(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    rect: Rect,
    title: &str,
    scale: f32,
    pal: &Palette,
) {
    draw_card(surf, rect.x, rect.y, rect.w, rect.h, scale, &pal.tok);
    draw_text_vcenter(
        surf,
        text_engine,
        rect.x + px(14.0, scale),
        rect.y + px(8.0, scale),
        px(20.0, scale),
        rect.x + rect.w - px(14.0, scale),
        title,
        12.5,
        scale,
        FontRole::UiBold,
        pal.text,
    );
}

/// Draw a sleek **Code C** `14 lpx` modal dialog frame with crisp border.
pub fn draw_modal_frame(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
    pal: &Palette,
) {
    let rad = ModernTokens::radius_px(pal.tok.r_window, w, h, scale);
    let bw = px(1.0, scale).max(1);
    fill_rounded_rect(surf, x, y, w, h, rad, pal.tok.card);
    stroke_rounded_rect(surf, x, y, w, h, rad, bw, pal.tok.border_strong);
}

#[cfg(test)]
mod qa_tests {
    use super::*;

    #[test]
    fn field_scroll_keeps_the_caret_inside_the_field() {
        // 10 px per character, 50 px wide field.
        let w = |n: usize| n as i32 * 10;
        assert_eq!(field_scroll_start(w, 0, 50), 0);
        assert_eq!(field_scroll_start(w, 5, 50), 0);
        // Caret after 12 chars needs the first 7 scrolled out (12 - 7 = 5 chars = 50 px).
        assert_eq!(field_scroll_start(w, 12, 50), 7);
        let start = field_scroll_start(w, 40, 50);
        assert!(w(40) - w(start) <= 50);
        assert_eq!(start, 35);
        // Caret back at Home: nothing scrolled.
        assert_eq!(field_scroll_start(w, 0, 50), 0);
    }

    #[test]
    fn long_labels_are_elided_not_cut() {
        let Some(mut eng) = TextEngine::new(None) else {
            return;
        };
        let name = "A Very Long Display Name That Should Be Elided Somewhere In The UI";
        let max = px(120.0, 2.0);
        let shown = eng.elide_right(name, max, 12.5, 2.0, FontRole::UiBold);
        assert!(shown.ends_with('…'), "{shown}");
        assert!(eng.measure_width(&shown, 12.5, 2.0, FontRole::UiBold) <= max);
        // Short Ukrainian text that fits stays untouched.
        let short = "Олена Ґудзь";
        assert_eq!(
            eng.elide_right(short, px(400.0, 2.0), 12.5, 2.0, FontRole::UiBold),
            short
        );
    }

    #[test]
    fn secret_string_and_masked_textfield_zeroize_and_redact() {
        let mut s = String::from("hunter2-secret-pw");
        zeroize_string(&mut s);
        assert!(s.is_empty());

        let mut sec = SecretString::new("top-secret-password".into());
        assert_eq!(format!("{sec:?}"), "SecretString([REDACTED])");
        assert_eq!(sec.as_str(), "top-secret-password");
        sec.clear();
        assert!(sec.is_empty());

        let mut tf = TextField::password(64);
        tf.insert_str("my-pass");
        let moved = tf.take_secret();
        assert!(tf.value.is_empty());
        assert_eq!(moved.as_str(), "my-pass");
    }
}
