//! NFUA OS 5.0 (Titanium Neon C6) X11 widget primitives on `ShmSurface`:
//! pill tab track, elevated cards with accent-bar headers, pill buttons,
//! rounded text inputs/combos/spinboxes, checkboxes, anti-aliased radio buttons,
//! modern tables with pill scrollbars, and word-wrapped text.

use crate::palette::{self, Palette, Rgb};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::modern_ui::{draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DELETE, XK_END, XK_HOME, XK_LEFT, XK_RIGHT,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use std::time::Duration;
use x11rb::protocol::xproto::{KeyButMask, KeyPressEvent, Window};
use x11rb::rust_connection::RustConnection;

pub const UI_FONT_LPX: f32 = 12.0;
pub const CARD_TITLE_LPX: f32 = 12.5;
pub const SUB_FONT_LPX: f32 = 11.0;
pub const TITLE_FONT_LPX: f32 = 15.0;
pub const MONO_FONT_LPX: f32 = 11.5;

const TABLE_HEADER_LPX: i32 = 26;
const TABLE_ROW_LPX: i32 = 24;

const XK_BACKSPACE: u32 = 0xff08;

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

pub fn spx(logical: i32, scale: f32) -> i32 {
    ((logical as f32) * scale).round() as i32
}

pub fn bdr_px(scale: f32) -> i32 {
    (1.0 * scale).round().max(1.0) as i32
}

// ---------------------------------------------------------------------------
// Word wrapping & clipped text rendering
// ---------------------------------------------------------------------------

pub fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_width_px: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let mut lines = Vec::new();
    let max_w = max_width_px.max(24);
    for para in s.split('\n') {
        if para.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text.measure_width(&cand, logical_px, scale, role) <= max_w || cur.is_empty() {
                cur = cand;
            } else {
                lines.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[allow(clippy::too_many_arguments)]
pub fn draw_wrapped_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
) -> i32 {
    let lines = wrap_lines(text, s, max_w, logical_px, scale, role);
    let (asc, _desc, lh) = text.line_metrics(logical_px, scale, role);
    let step = lh + (2.0 * scale).round() as i32;
    for (i, ln) in lines.iter().enumerate() {
        let base_y = y + (i as i32) * step + asc;
        surf.draw_text(text, x, base_y, x + max_w, ln, logical_px, scale, role, color);
    }
    (lines.len() as i32) * step
}

pub fn measure_wrapped_height(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> i32 {
    let lines = wrap_lines(text, s, max_w, logical_px, scale, role);
    let (_, _, lh) = text.line_metrics(logical_px, scale, role);
    let step = lh + (2.0 * scale).round() as i32;
    (lines.len() as i32) * step
}

pub fn ellipsize(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> String {
    if text.measure_width(s, logical_px, scale, role) <= max_w {
        return s.to_string();
    }
    let ell = "...";
    let ell_w = text.measure_width(ell, logical_px, scale, role);
    let avail = (max_w - ell_w).max(0);
    let mut out = String::new();
    for ch in s.chars() {
        let mut next = out.clone();
        next.push(ch);
        if text.measure_width(&next, logical_px, scale, role) > avail {
            break;
        }
        out = next;
    }
    out.push_str(ell);
    out
}

// ---------------------------------------------------------------------------
// NFUA 5.0 Segmented Pill Tab Bar & Card Pane
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn draw_tab_widget(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    titles: &[&str],
    active: usize,
    hovered_tab: Option<usize>,
    scale: f32,
    pal: &Palette,
) -> (Vec<Rect>, Rect) {
    let b = bdr_px(scale);
    let track_h = spx(34, scale);
    let track_pad = spx(3, scale);
    let pill_h = (track_h - track_pad * 2).max(spx(20, scale));
    let pill_y = y + track_pad;
    let gap = spx(3, scale);
    let n = titles.len().max(1);

    // Draw outer capsule tab track
    let track_rad = track_h / 2;
    fill_rounded_rect(surf, x, y, w, track_h, track_rad, pal.sidebar);
    stroke_rounded_rect(surf, x, y, w, track_h, track_rad, b, pal.border);

    // Measure natural bold widths and gracefully tighten padding if track is narrow
    let text_widths: Vec<i32> = titles
        .iter()
        .map(|t| text.measure_width(t, UI_FONT_LPX, scale, FontRole::UiBold))
        .collect();
    let avail_w = (w - track_pad * 2 - gap * (n as i32 - 1)).max(40);
    let sum_txt: i32 = text_widths.iter().sum();
    let pad_x = if sum_txt + spx(18, scale) * (n as i32) <= avail_w {
        spx(9, scale)
    } else {
        ((avail_w - sum_txt) / (n as i32 * 2)).max(spx(4, scale))
    };

    let raw_total: i32 = text_widths.iter().map(|&tw| tw + pad_x * 2).sum();
    let mut tab_rects = Vec::with_capacity(titles.len());
    let mut cx = x + track_pad;
    for (i, &tw_txt) in text_widths.iter().enumerate() {
        let mut tw = tw_txt + pad_x * 2;
        if raw_total > avail_w && raw_total > 0 {
            tw = ((tw as i64 * avail_w as i64) / raw_total as i64).max(spx(32, scale) as i64) as i32;
        }
        if cx + tw > x + w - track_pad || i + 1 == titles.len() && raw_total > avail_w {
            tw = (x + w - track_pad - cx).max(20);
        }
        tab_rects.push(Rect::new(cx, pill_y, tw, pill_h));
        cx += tw + gap;
    }

    let pill_rad = pill_h / 2;
    for (i, title) in titles.iter().enumerate() {
        let r = tab_rects[i];
        let is_act = i == active;
        let is_hov = !is_act && hovered_tab == Some(i);
        if is_act {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, pill_rad, pal.accent);
        } else if is_hov {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, pill_rad, pal.tok.hover);
        }
        let role = if is_act { FontRole::UiBold } else { FontRole::UiRegular };
        let fg = if is_act {
            pal.on_accent
        } else if is_hov {
            pal.text
        } else {
            pal.text_dim
        };
        let shown = ellipsize(text, title, (r.w - spx(8, scale)).max(12), UI_FONT_LPX, scale, role);
        let tw = text.measure_width(&shown, UI_FONT_LPX, scale, role);
        let tx = r.x + ((r.w - tw) / 2).max(spx(4, scale));
        let baseline = text.optical_baseline_y(r.y, r.h, UI_FONT_LPX, scale, role);
        surf.draw_text(
            text,
            tx,
            baseline,
            r.x + r.w - spx(4, scale),
            &shown,
            UI_FONT_LPX,
            scale,
            role,
            fg,
        );
    }

    let pane_gap = spx(10, scale);
    let pane_y = y + track_h + pane_gap;
    let pane_h = (h - track_h - pane_gap).max(1);
    let pane_inner = Rect::new(x, pane_y, w, pane_h);
    (tab_rects, pane_inner)
}

// ---------------------------------------------------------------------------
// NFUA 5.0 Elevated Section Cards, Sub-Cards, Banners & Footer Bar
// ---------------------------------------------------------------------------

/// Draw an elevated NFUA 5.0 section card with a 3px accent bar + bold header
/// and return the usable interior content rect below the header.
#[allow(clippy::too_many_arguments)]
pub fn draw_section_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    title: &str,
    subtitle: Option<&str>,
    scale: f32,
    pal: &Palette,
    enabled: bool,
) -> Rect {
    draw_card(surf, r.x, r.y, r.w, r.h, scale, &pal.tok);
    let pad_x = spx(14, scale);
    let pad_top = spx(11, scale);
    let pad_bot = spx(12, scale);

    if title.is_empty() && subtitle.is_none() {
        return Rect::new(
            r.x + pad_x,
            r.y + pad_top,
            (r.w - pad_x * 2).max(1),
            (r.h - pad_top - pad_bot).max(1),
        );
    }

    let bar_w = spx(3, scale).max(2);
    let bar_gap = spx(9, scale);
    let (_, _, lh_t) = text.line_metrics(CARD_TITLE_LPX, scale, FontRole::UiBold);
    let sub_h = if let Some(sub) = subtitle {
        measure_wrapped_height(text, sub, (r.w - pad_x * 2 - bar_w - bar_gap).max(40), SUB_FONT_LPX, scale, FontRole::UiRegular)
    } else {
        0
    };
    let head_h = lh_t + if sub_h > 0 { spx(2, scale) + sub_h } else { 0 };
    let bar_x = r.x + pad_x;
    let bar_y = r.y + pad_top + spx(1, scale);
    let bar_col = if enabled { pal.accent } else { pal.disabled_text };
    fill_rounded_rect(surf, bar_x, bar_y, bar_w, (head_h - spx(2, scale)).max(spx(14, scale)), bar_w / 2, bar_col);

    let tx = bar_x + bar_w + bar_gap;
    let max_r = r.x + r.w - pad_x;
    let tcol = if enabled { pal.text } else { pal.disabled_text };
    let t_base = text.optical_baseline_y(r.y + pad_top, lh_t, CARD_TITLE_LPX, scale, FontRole::UiBold);
    let shown = ellipsize(text, title, (max_r - tx).max(20), CARD_TITLE_LPX, scale, FontRole::UiBold);
    surf.draw_text(text, tx, t_base, max_r, &shown, CARD_TITLE_LPX, scale, FontRole::UiBold, tcol);

    if let Some(sub) = subtitle {
        draw_wrapped_text(
            surf,
            text,
            tx,
            r.y + pad_top + lh_t + spx(2, scale),
            (max_r - tx).max(20),
            sub,
            SUB_FONT_LPX,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    let content_y = r.y + pad_top + head_h + spx(9, scale);
    Rect::new(
        r.x + pad_x,
        content_y,
        (r.w - pad_x * 2).max(1),
        (r.y + r.h - pad_bot - content_y).max(1),
    )
}

/// Draw a subtle inset sub-card inside a parent card (`pal.card2`, 8 lpx radius).
#[allow(clippy::too_many_arguments)]
pub fn draw_sub_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    title: &str,
    scale: f32,
    pal: &Palette,
    enabled: bool,
) -> Rect {
    let rad = spx(8, scale).min((r.w.min(r.h) / 2).max(0));
    let b = bdr_px(scale);
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.card2);
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, b, pal.border);

    let pad_x = spx(10, scale);
    let pad_top = spx(9, scale);
    let pad_bot = spx(9, scale);
    if title.is_empty() {
        return Rect::new(
            r.x + pad_x,
            r.y + pad_top,
            (r.w - pad_x * 2).max(1),
            (r.h - pad_top - pad_bot).max(1),
        );
    }
    let bar_w = spx(3, scale).max(2);
    let bar_gap = spx(7, scale);
    let (_, _, lh) = text.line_metrics(UI_FONT_LPX, scale, FontRole::UiBold);
    fill_rounded_rect(
        surf,
        r.x + pad_x,
        r.y + pad_top + spx(1, scale),
        bar_w,
        (lh - spx(2, scale)).max(spx(11, scale)),
        bar_w / 2,
        if enabled { pal.accent } else { pal.disabled_text },
    );
    let tx = r.x + pad_x + bar_w + bar_gap;
    let max_r = r.x + r.w - pad_x;
    let shown = ellipsize(text, title, (max_r - tx).max(20), UI_FONT_LPX, scale, FontRole::UiBold);
    let baseline = text.optical_baseline_y(r.y + pad_top, lh, UI_FONT_LPX, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        tx,
        baseline,
        max_r,
        &shown,
        UI_FONT_LPX,
        scale,
        FontRole::UiBold,
        if enabled { pal.text } else { pal.disabled_text },
    );
    let cy = r.y + pad_top + lh + spx(6, scale);
    Rect::new(
        r.x + pad_x,
        cy,
        (r.w - pad_x * 2).max(1),
        (r.y + r.h - pad_bot - cy).max(1),
    )
}

/// Legacy signature preserved as an alias onto modern elevated card framing.
#[allow(clippy::too_many_arguments, dead_code)]
pub fn draw_group_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    title: &str,
    _bg_under: Rgb,
    scale: f32,
    pal: &Palette,
    enabled: bool,
) {
    let _ = draw_section_card(surf, text, r, title, None, scale, pal, enabled);
}

/// Draw pinned footer bar (`pal.sidebar` + 1px `pal.border` top hairline).
pub fn draw_footer_bar(surf: &mut ShmSurface, y: i32, w: i32, h: i32, scale: f32, pal: &Palette) {
    surf.fill_rect(0, y, w, h.max(1), pal.sidebar);
    surf.fill_rect(0, y, w, bdr_px(scale), pal.border);
}

/// Draw a rounded soft banner (note or warning) and return its rendered rect.
#[allow(clippy::too_many_arguments)]
pub fn draw_banner(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    msg: &str,
    bg: Rgb,
    border: Rgb,
    fg: Rgb,
    scale: f32,
) -> Rect {
    let pad_x = spx(11, scale);
    let pad_y = spx(8, scale);
    let th = measure_wrapped_height(text, msg, (w - pad_x * 2).max(24), UI_FONT_LPX, scale, FontRole::UiRegular);
    let h = th + pad_y * 2;
    let rad = spx(8, scale).min((w.min(h) / 2).max(0));
    fill_rounded_rect(surf, x, y, w, h, rad, bg);
    stroke_rounded_rect(surf, x, y, w, h, rad, bdr_px(scale), border);
    draw_wrapped_text(surf, text, x + pad_x, y + pad_y, (w - pad_x * 2).max(24), msg, UI_FONT_LPX, scale, FontRole::UiRegular, fg);
    Rect::new(x, y, w, h)
}

/// Render a pill-styled vertical scrollbar inside `sb` geometry.
pub fn draw_pill_scrollbar(
    surf: &mut ShmSurface,
    sb: &VScrollbar,
    dragging: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) {
    let rad = (sb.track_w / 2).max(2);
    fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, rad, pal.scroll_track);
    let inset = spx(2, scale).max(1);
    let tw = (sb.track_w - inset * 2).max(3);
    let thumb_col = if dragging {
        pal.scroll_handle_active
    } else if hovered {
        pal.scroll_handle_hover
    } else {
        pal.scroll_handle
    };
    fill_rounded_rect(surf, sb.track_x + inset, sb.thumb_y, tw, sb.thumb_h, (tw / 2).max(2), thumb_col);
}

// ---------------------------------------------------------------------------
// NFUA 5.0 Pill Buttons (Primary Accent, Secondary, Danger, Shield, Link)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonStyle {
    Secondary,
    Primary,
    Danger,
}

#[allow(clippy::too_many_arguments)]
pub fn draw_button_styled(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    r: Rect,
    label: &str,
    style: ButtonStyle,
    scale: f32,
    pal: &Palette,
    enabled: bool,
    hovered: bool,
    pressed: bool,
    shield: bool,
) {
    let b = bdr_px(scale);
    let rad = r.h / 2;
    let is_filled_cta = enabled && style != ButtonStyle::Secondary;
    let (bg, bdr_col, fg, role) = if !enabled {
        (
            mix_rgb(pal.page, pal.dialog, 0.45),
            pal.button_border_disabled,
            pal.disabled_text,
            FontRole::UiRegular,
        )
    } else {
        match style {
            ButtonStyle::Primary => {
                let fill = if pressed {
                    mix_rgb(pal.accent, (0, 0, 0), 0.14)
                } else if hovered {
                    mix_rgb(pal.accent, if pal.light { (0, 0, 0) } else { (255, 255, 255) }, 0.14)
                } else {
                    pal.accent
                };
                (fill, fill, pal.on_accent, FontRole::UiBold)
            }
            ButtonStyle::Danger => {
                let base = pal.tok.danger;
                let fill = if pressed {
                    mix_rgb(base, (0, 0, 0), 0.16)
                } else if hovered {
                    mix_rgb(base, (255, 255, 255), 0.12)
                } else {
                    base
                };
                (fill, fill, (255, 255, 255), FontRole::UiBold)
            }
            ButtonStyle::Secondary => {
                let fill = if pressed {
                    pal.button_pressed
                } else if hovered {
                    pal.button_hover
                } else {
                    pal.button
                };
                let bdr = if hovered { pal.button_border_hover } else { pal.button_border };
                (fill, bdr, pal.text, FontRole::UiRegular)
            }
        }
    };

    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if !is_filled_cta {
        stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, b, bdr_col);
    }

    let sh_sz = if shield { spx(15, scale) } else { 0 };
    let sh_gap = if shield { spx(5, scale) } else { 0 };
    let max_tw = (r.w - spx(14, scale) - sh_sz - sh_gap).max(16);
    let shown = ellipsize(text, label, max_tw, UI_FONT_LPX, scale, role);
    let tw = text.measure_width(&shown, UI_FONT_LPX, scale, role);
    let total_w = sh_sz + sh_gap + tw;
    let start_x = r.x + ((r.w - total_w) / 2).max(spx(6, scale));

    if shield {
        let sy = r.y + (r.h - sh_sz) / 2;
        palette::draw_shield_icon(surf, icons, start_x, sy, sh_sz, !enabled);
    }
    let baseline = text.optical_baseline_y(r.y, r.h, UI_FONT_LPX, scale, role);
    surf.draw_text(
        text,
        start_x + sh_sz + sh_gap,
        baseline,
        r.x + r.w - spx(6, scale),
        &shown,
        UI_FONT_LPX,
        scale,
        role,
        fg,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    r: Rect,
    label: &str,
    scale: f32,
    pal: &Palette,
    enabled: bool,
    default: bool,
    hovered: bool,
    pressed: bool,
    shield: bool,
) {
    let style = if default { ButtonStyle::Primary } else { ButtonStyle::Secondary };
    draw_button_styled(surf, text, icons, r, label, style, scale, pal, enabled, hovered, pressed, shield);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_link_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    y: i32,
    max_w: i32,
    label: &str,
    scale: f32,
    pal: &Palette,
    enabled: bool,
    hovered: bool,
    shield: bool,
) -> Rect {
    let (_, _, lh) = text.line_metrics(UI_FONT_LPX, scale, FontRole::UiRegular);
    let sh_sz = if shield { spx(16, scale) } else { 0 };
    let sh_gap = if shield { spx(5, scale) } else { 0 };
    let tw = text
        .measure_width(label, UI_FONT_LPX, scale, FontRole::UiRegular)
        .min((max_w - sh_sz - sh_gap).max(20));
    let h = lh.max(sh_sz) + spx(4, scale);
    let col = if enabled { pal.link } else { pal.disabled_text };

    if hovered && enabled {
        let pad_h = spx(5, scale);
        fill_rounded_rect(
            surf,
            (x - pad_h / 2).max(0),
            y,
            (sh_sz + sh_gap + tw + pad_h).min(max_w),
            h,
            h / 2,
            pal.accent_soft,
        );
    }
    if shield {
        let sy = y + (h - sh_sz) / 2;
        palette::draw_shield_icon(surf, icons, x, sy, sh_sz, !enabled);
    }
    let tx = x + sh_sz + sh_gap;
    let baseline = text.optical_baseline_y(y, h, UI_FONT_LPX, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        tx,
        baseline,
        tx + tw,
        label,
        UI_FONT_LPX,
        scale,
        FontRole::UiRegular,
        col,
    );
    if hovered && enabled {
        surf.fill_rect(tx, baseline + spx(1, scale), tw, bdr_px(scale), col);
    }
    Rect::new(x, y, sh_sz + sh_gap + tw, h)
}

// ---------------------------------------------------------------------------
// Checkbox & Anti-Aliased Radio Button
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn draw_checkbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    label: &str,
    checked: bool,
    enabled: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) -> Rect {
    let sz = spx(15, scale);
    let rad = spx(4, scale);
    let gap = spx(7, scale);
    let b = bdr_px(scale);
    let (_, _, lh) = text.line_metrics(UI_FONT_LPX, scale, FontRole::UiRegular);
    let row_h = lh.max(sz) + spx(2, scale);
    let by = y + (row_h - sz) / 2;

    if checked {
        let fill = if enabled { pal.accent } else { pal.box_disabled };
        fill_rounded_rect(surf, x, by, sz, sz, rad, fill);
        let ck = if enabled { pal.on_accent } else { (0xd0, 0xd0, 0xd0) };
        let t = (scale * 1.4).round().max(1.0) as i32;
        let x1 = x + (sz * 22) / 100;
        let y1 = by + (sz * 52) / 100;
        let x2 = x + (sz * 42) / 100;
        let y2 = by + (sz * 74) / 100;
        let x3 = x + (sz * 80) / 100;
        let y3 = by + (sz * 28) / 100;
        draw_line(surf, x1, y1, x2, y2, t, ck);
        draw_line(surf, x2, y2, x3, y3, t, ck);
    } else {
        let bg = if enabled { pal.box_bg } else { pal.box_disabled_bg };
        let bdr = if !enabled {
            pal.box_disabled
        } else if hovered {
            pal.box_hover
        } else {
            pal.box_border
        };
        fill_rounded_rect(surf, x, by, sz, sz, rad, bg);
        stroke_rounded_rect(surf, x, by, sz, sz, rad, b, bdr);
    }

    let tx = x + sz + gap;
    let baseline = text.optical_baseline_y(y, row_h, UI_FONT_LPX, scale, FontRole::UiRegular);
    let fg = if enabled { pal.text } else { pal.disabled_text };
    let drawn_w = surf.draw_text(
        text,
        tx,
        baseline,
        x + max_w,
        label,
        UI_FONT_LPX,
        scale,
        FontRole::UiRegular,
        fg,
    );
    Rect::new(x, y, (sz + gap + drawn_w).min(max_w), row_h)
}

#[allow(clippy::too_many_arguments)]
pub fn draw_radio(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    label: &str,
    checked: bool,
    enabled: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) -> Rect {
    let sz = spx(15, scale);
    let gap = spx(7, scale);
    let b = bdr_px(scale);
    let (_, _, lh) = text.line_metrics(UI_FONT_LPX, scale, FontRole::UiRegular);
    let row_h = lh.max(sz) + spx(2, scale);
    let by = y + (row_h - sz) / 2;
    let rad = sz / 2;

    let bg = if enabled { pal.box_bg } else { pal.box_disabled_bg };
    let ring = if !enabled {
        pal.box_disabled
    } else if checked {
        pal.accent
    } else if hovered {
        pal.box_hover
    } else {
        pal.box_border
    };
    fill_rounded_rect(surf, x, by, sz, sz, rad, bg);
    stroke_rounded_rect(surf, x, by, sz, sz, rad, if checked { (b * 2).max(2) } else { b }, ring);
    if checked {
        let dot_sz = (sz / 2).max(spx(6, scale)).min(sz - b * 4);
        let dx = x + (sz - dot_sz) / 2;
        let dy = by + (sz - dot_sz) / 2;
        let dot_col = if enabled { pal.accent } else { pal.box_disabled };
        fill_rounded_rect(surf, dx, dy, dot_sz, dot_sz, dot_sz / 2, dot_col);
    }

    let tx = x + sz + gap;
    let baseline = text.optical_baseline_y(y, row_h, UI_FONT_LPX, scale, FontRole::UiRegular);
    let fg = if enabled { pal.text } else { pal.disabled_text };
    let drawn_w = surf.draw_text(
        text,
        tx,
        baseline,
        x + max_w,
        label,
        UI_FONT_LPX,
        scale,
        FontRole::UiRegular,
        fg,
    );
    Rect::new(x, y, (sz + gap + drawn_w).min(max_w), row_h)
}

pub fn draw_line(surf: &mut ShmSurface, x0: i32, y0: i32, x1: i32, y1: i32, thick: i32, rgb: Rgb) {
    let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
    let half = thick / 2;
    for i in 0..=steps {
        let px = x0 + ((x1 - x0) * i) / steps;
        let py = y0 + ((y1 - y0) * i) / steps;
        surf.fill_rect(px - half, py - half, thick.max(1), thick.max(1), rgb);
    }
}

// ---------------------------------------------------------------------------
// Modern Rounded ComboBox & SpinBox
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn draw_combo_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    value: &str,
    enabled: bool,
    hovered: bool,
    focused: bool,
    scale: f32,
    pal: &Palette,
) {
    let b = bdr_px(scale);
    let rad = spx(8, scale).min((r.h / 2).max(0));
    let bg = if !enabled {
        mix_rgb(pal.field, pal.dialog, 0.35)
    } else if hovered {
        pal.button_hover
    } else {
        pal.field
    };
    let bdr = if !enabled {
        pal.button_border_disabled
    } else if focused {
        pal.field_border_focus
    } else if hovered {
        pal.field_border_hover
    } else {
        pal.field_border
    };
    let bw = if focused && enabled { b * 2 } else { b };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bdr);

    let arrow_w = spx(22, scale);
    let pad = spx(9, scale);
    let baseline = text.optical_baseline_y(r.y, r.h, UI_FONT_LPX, scale, FontRole::UiRegular);
    let shown = ellipsize(
        text,
        value,
        (r.w - arrow_w - pad * 2).max(16),
        UI_FONT_LPX,
        scale,
        FontRole::UiRegular,
    );
    surf.draw_text(
        text,
        r.x + pad,
        baseline,
        r.x + r.w - arrow_w,
        &shown,
        UI_FONT_LPX,
        scale,
        FontRole::UiRegular,
        if enabled { pal.field_text } else { pal.disabled_text },
    );

    let acx = r.x + r.w - arrow_w / 2;
    let acy = r.y + r.h / 2;
    let half = spx(4, scale).max(2);
    let tri_col = if enabled { pal.text_dim } else { pal.disabled_text };
    for row in 0..=half {
        let span = half - row;
        surf.fill_rect(acx - span, acy - half / 2 + row, span * 2 + 1, 1, tri_col);
    }
}

/// Draw a numeric SpinBox and return `(up_rect, down_rect)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_spinbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    value: i32,
    enabled: bool,
    hovered_up: bool,
    hovered_down: bool,
    focused: bool,
    scale: f32,
    pal: &Palette,
) -> (Rect, Rect) {
    let b = bdr_px(scale);
    let rad = spx(8, scale).min((r.h / 2).max(0));
    let bg = if enabled { pal.field } else { mix_rgb(pal.field, pal.dialog, 0.35) };
    let bdr = if !enabled {
        pal.button_border_disabled
    } else if focused {
        pal.field_border_focus
    } else {
        pal.field_border
    };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);

    let btn_w = spx(18, scale);
    let half_h = (r.h - 2 * b) / 2;
    let up_r = Rect::new(r.x + r.w - btn_w - b, r.y + b, btn_w, half_h);
    let down_r = Rect::new(r.x + r.w - btn_w - b, r.y + b + half_h, btn_w, r.h - 2 * b - half_h);

    if enabled && hovered_up {
        fill_rounded_rect(surf, up_r.x + b, up_r.y + b, (up_r.w - b * 2).max(2), (up_r.h - b).max(2), spx(3, scale), pal.button_hover);
    }
    if enabled && hovered_down {
        fill_rounded_rect(surf, down_r.x + b, down_r.y, (down_r.w - b * 2).max(2), (down_r.h - b).max(2), spx(3, scale), pal.button_hover);
    }
    surf.fill_rect(up_r.x, r.y + spx(4, scale), b, (r.h - spx(8, scale)).max(2), pal.border);
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, b, bdr);

    let arrow_col = if enabled { pal.text_dim } else { pal.disabled_text };
    let tri_h = spx(2, scale).max(2);
    let ucx = up_r.x + up_r.w / 2;
    let ucy = up_r.y + up_r.h / 2;
    for row in 0..=tri_h {
        surf.fill_rect(ucx - row, ucy - tri_h / 2 + row, row * 2 + 1, 1, arrow_col);
    }
    let dcx = down_r.x + down_r.w / 2;
    let dcy = down_r.y + down_r.h / 2;
    for row in 0..=tri_h {
        let span = tri_h - row;
        surf.fill_rect(dcx - span, dcy - tri_h / 2 + row, span * 2 + 1, 1, arrow_col);
    }

    let baseline = text.optical_baseline_y(r.y, r.h, UI_FONT_LPX, scale, FontRole::UiRegular);
    let s = value.to_string();
    surf.draw_text(
        text,
        r.x + spx(8, scale),
        baseline,
        up_r.x - spx(3, scale),
        &s,
        UI_FONT_LPX,
        scale,
        FontRole::UiRegular,
        if enabled { pal.field_text } else { pal.disabled_text },
    );

    (up_r, down_r)
}

// ---------------------------------------------------------------------------
// TextInputState with full editing, selection, clipboard & right-click menu
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TextInputState {
    pub text: String,
    pub cursor: usize,      // char index
    pub anchor: usize,      // selection anchor char index
    pub max_len: usize,
    pub read_only: bool,
    pub enabled: bool,
}

impl TextInputState {
    pub fn new(initial: impl Into<String>, max_len: usize) -> Self {
        let text = initial.into();
        let len = text.chars().count();
        Self {
            text,
            cursor: len,
            anchor: len,
            max_len,
            read_only: false,
            enabled: true,
        }
    }

    pub fn set_text(&mut self, s: impl Into<String>) {
        self.text = s.into();
        let len = self.text.chars().count();
        self.cursor = len;
        self.anchor = len;
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    fn byte_idx(&self, char_pos: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_pos)
            .map(|(i, _)| i)
            .unwrap_or(self.text.len())
    }

    pub fn sel_range(&self) -> (usize, usize) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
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

    pub fn delete_selection(&mut self) -> bool {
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

    pub fn insert_str(&mut self, s: &str) -> bool {
        if !self.enabled || self.read_only {
            return false;
        }
        let clean: String = s.chars().filter(|&c| c != '\n' && c != '\r' && c != '\0').collect();
        if clean.is_empty() {
            return false;
        }
        self.delete_selection();
        let cur_len = self.char_len();
        let avail = self.max_len.saturating_sub(cur_len);
        if avail == 0 {
            return false;
        }
        let add: String = clean.chars().take(avail).collect();
        let add_cnt = add.chars().count();
        let bidx = self.byte_idx(self.cursor);
        self.text.insert_str(bidx, &add);
        self.cursor += add_cnt;
        self.anchor = self.cursor;
        true
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.char_len();
    }

    pub fn place_cursor_from_x(
        &mut self,
        click_x: i32,
        rect: Rect,
        text_eng: &mut TextEngine,
        scale: f32,
        shift: bool,
    ) {
        let pad = spx(8, scale);
        let rel = (click_x - (rect.x + pad)).max(0);
        let mut best = self.char_len();
        let mut prev_w = 0;
        for (idx, (bidx, ch)) in self.text.char_indices().enumerate() {
            let next_b = bidx + ch.len_utf8();
            let w = text_eng.measure_width(&self.text[..next_b], UI_FONT_LPX, scale, FontRole::UiRegular);
            if rel < (prev_w + w) / 2 {
                best = idx;
                break;
            }
            prev_w = w;
        }
        self.cursor = best;
        if !shift {
            self.anchor = best;
        }
    }

    /// Handle a KeyPress event. Returns `true` if text or cursor/selection changed.
    pub fn handle_key(
        &mut self,
        ev: &KeyPressEvent,
        keys: &PhysicalKeys,
        clip: &mut ClipboardManager,
        conn: &RustConnection,
        win: Window,
    ) -> bool {
        let ctrl = ev.state.contains(KeyButMask::CONTROL);
        let shift = ev.state.contains(KeyButMask::SHIFT);
        let sym = keys.shifted_keysym(ev.detail, shift);
        let base_sym = keys.group0_keysym(ev.detail);

        if ctrl {
            match base_sym {
                0x0061 | 0x0041 => {
                    // Ctrl+A
                    self.select_all();
                    return true;
                }
                0x0063 | 0x0043 => {
                    // Ctrl+C
                    let sel = self.selected_text();
                    if !sel.is_empty() {
                        clip.set_text(conn, win, sel);
                    }
                    return false;
                }
                0x0078 | 0x0058 => {
                    // Ctrl+X
                    let sel = self.selected_text();
                    if !sel.is_empty() {
                        clip.set_text(conn, win, sel);
                        if self.enabled && !self.read_only {
                            return self.delete_selection();
                        }
                    }
                    return false;
                }
                0x0076 | 0x0056 => {
                    // Ctrl+V
                    if self.enabled && !self.read_only {
                        if let Some(pasted) = clip.read_text(conn, win, false, Duration::from_millis(200)) {
                            return self.insert_str(&pasted);
                        }
                    }
                    return false;
                }
                _ => return false,
            }
        }

        match sym {
            XK_LEFT => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                }
                if !shift {
                    self.anchor = self.cursor;
                }
                true
            }
            XK_RIGHT => {
                if self.cursor < self.char_len() {
                    self.cursor += 1;
                }
                if !shift {
                    self.anchor = self.cursor;
                }
                true
            }
            XK_HOME => {
                self.cursor = 0;
                if !shift {
                    self.anchor = 0;
                }
                true
            }
            XK_END => {
                self.cursor = self.char_len();
                if !shift {
                    self.anchor = self.cursor;
                }
                true
            }
            XK_BACKSPACE => {
                if !self.enabled || self.read_only {
                    return false;
                }
                if self.delete_selection() {
                    return true;
                }
                if self.cursor > 0 {
                    let prev = self.cursor - 1;
                    let b0 = self.byte_idx(prev);
                    let b1 = self.byte_idx(self.cursor);
                    self.text.replace_range(b0..b1, "");
                    self.cursor = prev;
                    self.anchor = prev;
                    return true;
                }
                false
            }
            XK_DELETE => {
                if !self.enabled || self.read_only {
                    return false;
                }
                if self.delete_selection() {
                    return true;
                }
                if self.cursor < self.char_len() {
                    let b0 = self.byte_idx(self.cursor);
                    let b1 = self.byte_idx(self.cursor + 1);
                    self.text.replace_range(b0..b1, "");
                    return true;
                }
                false
            }
            _ => self.type_key(ev.detail, u16::from(ev.state)),
        }
    }

    /// Insert the character `keycode` types under `state` in the active keyboard layout
    /// (Ukrainian letters with the Ukrainian layout, AltGr levels, Caps Lock).
    pub fn type_key(&mut self, keycode: u8, state: u16) -> bool {
        if !self.enabled || self.read_only {
            return false;
        }
        match crate::keymap::typed_char(keycode, state) {
            Some(ch) => {
                let mut buf = [0u8; 4];
                self.insert_str(ch.encode_utf8(&mut buf))
            }
            None => false,
        }
    }

    /// Show native right-click Cut/Copy/Paste/Select All menu on this text input.
    #[allow(clippy::too_many_arguments)]
    pub fn show_context_menu(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        text_eng: &mut TextEngine,
        icons: &mut IconLoader,
        clip: &mut ClipboardManager,
        root_x: i32,
        root_y: i32,
        scale: f32,
        light: bool,
    ) -> bool {
        let has_sel = self.anchor != self.cursor;
        let editable = self.enabled && !self.read_only;
        let items = vec![
            MenuItem::action("cut", crate::i18n::tr("Cut"))
                .with_shortcut("Ctrl+X")
                .with_enabled(editable && has_sel),
            MenuItem::action("copy", crate::i18n::tr("Copy"))
                .with_shortcut("Ctrl+C")
                .with_enabled(has_sel || !self.text.is_empty()),
            MenuItem::action("paste", crate::i18n::tr("Paste"))
                .with_shortcut("Ctrl+V")
                .with_enabled(editable),
            MenuItem::Separator,
            MenuItem::action("select_all", crate::i18n::tr("Select All"))
                .with_shortcut("Ctrl+A")
                .with_enabled(!self.text.is_empty()),
        ];
        if let Some(pick) = context_menu::show_context_menu_themed(
            conn,
            screen_num,
            text_eng,
            icons,
            &items,
            root_x,
            root_y,
            scale,
            None,
            Some(light),
        ) {
            match pick.as_str() {
                "cut" => {
                    let s = self.selected_text();
                    if !s.is_empty() {
                        clip.set_text(conn, win, s);
                        return self.delete_selection();
                    }
                }
                "copy" => {
                    let s = if has_sel {
                        self.selected_text()
                    } else {
                        self.text.clone()
                    };
                    if !s.is_empty() {
                        clip.set_text(conn, win, s);
                    }
                }
                "paste" => {
                    if let Some(pasted) = clip.read_text(conn, win, false, Duration::from_millis(200)) {
                        return self.insert_str(&pasted);
                    }
                }
                "select_all" => {
                    self.select_all();
                    return true;
                }
                _ => {}
            }
        }
        false
    }
}


#[allow(clippy::too_many_arguments)]
pub fn draw_text_input(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    state: &TextInputState,
    focused: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) {
    let b = bdr_px(scale);
    let rad = spx(8, scale).min((r.h / 2).max(0));
    let bg = if state.read_only {
        pal.card2
    } else if !state.enabled {
        mix_rgb(pal.field, pal.dialog, 0.35)
    } else {
        pal.field
    };
    let bdr = if !state.enabled {
        pal.button_border_disabled
    } else if focused {
        pal.field_border_focus
    } else if hovered {
        pal.field_border_hover
    } else {
        pal.field_border
    };
    let bw = if focused && state.enabled && !state.read_only {
        b * 2
    } else {
        b
    };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, bdr);

    let pad = spx(8, scale);
    let inner_x = r.x + pad;
    let inner_max = r.x + r.w - pad;
    let baseline = text.optical_baseline_y(r.y, r.h, UI_FONT_LPX, scale, FontRole::UiRegular);

    let fg = if state.enabled {
        pal.field_text
    } else {
        pal.disabled_text
    };
    surf.draw_text(
        text,
        inner_x,
        baseline,
        inner_max,
        &state.text,
        UI_FONT_LPX,
        scale,
        FontRole::UiRegular,
        fg,
    );

    // Selection highlight
    if focused && state.anchor != state.cursor {
        let (a, b_idx) = state.sel_range();
        let ba = state.byte_idx(a);
        let bb = state.byte_idx(b_idx);
        let x0 = inner_x + text.measure_width(&state.text[..ba], UI_FONT_LPX, scale, FontRole::UiRegular);
        let x1 = inner_x + text.measure_width(&state.text[..bb], UI_FONT_LPX, scale, FontRole::UiRegular);
        let sx0 = x0.min(inner_max);
        let sx1 = x1.min(inner_max);
        if sx1 > sx0 {
            fill_rounded_rect(
                surf,
                sx0,
                r.y + bw + spx(2, scale),
                sx1 - sx0,
                r.h - 2 * bw - spx(4, scale),
                spx(3, scale),
                pal.accent,
            );
            surf.draw_text(
                text,
                x0,
                baseline,
                sx1,
                &state.text[ba..bb],
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.on_accent,
            );
        }
    }

    // Caret
    if focused && state.enabled && !state.read_only {
        let cb = state.byte_idx(state.cursor);
        let cx = inner_x + text.measure_width(&state.text[..cb], UI_FONT_LPX, scale, FontRole::UiRegular);
        if cx < inner_max {
            surf.fill_rect(cx, r.y + bw + spx(3, scale), b.max(2), r.h - 2 * bw - spx(6, scale), pal.accent);
        }
    }
}

// ---------------------------------------------------------------------------
// Multi-column Table Widget (TreeWidget 1:1 visual parity)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct TableState {
    pub selected: Option<usize>,
    pub scroll: usize,
    pub hovered: Option<usize>,
    pub sb_drag: Option<i32>,
    pub sb_hover: bool,
    pub sb_geom: Option<VScrollbar>,
}

#[derive(Debug, Clone)]
pub struct TableRowData {
    pub cells: Vec<String>,
    pub disabled: bool,
    pub icon: Option<&'static str>,
}

impl TableState {
    pub fn ensure_visible(&mut self, total: usize, visible_rows: usize) {
        let max_scroll = total.saturating_sub(visible_rows);
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
        if let Some(sel) = self.selected {
            if sel < self.scroll {
                self.scroll = sel;
            } else if visible_rows > 0 && sel >= self.scroll + visible_rows {
                self.scroll = sel + 1 - visible_rows;
            }
        }
    }

    pub fn scroll_by(&mut self, delta: i32, total: usize, visible_rows: usize) {
        let max_scroll = total.saturating_sub(visible_rows) as i32;
        self.scroll = (self.scroll as i32 + delta).clamp(0, max_scroll.max(0)) as usize;
    }

    pub fn row_at(&self, r: Rect, py: i32, has_header: bool, scale: f32) -> Option<usize> {
        let b = bdr_px(scale);
        let header_h = if has_header { spx(TABLE_HEADER_LPX, scale) } else { 0 };
        let row_h = spx(TABLE_ROW_LPX, scale);
        let body_y = r.y + b + header_h;
        if py < body_y || py >= r.y + r.h - b {
            return None;
        }
        let rel = ((py - body_y) / row_h) as usize;
        Some(self.scroll + rel)
    }

    pub fn visible_count(&self, r: Rect, has_header: bool, scale: f32) -> usize {
        let b = bdr_px(scale);
        let header_h = if has_header { spx(TABLE_HEADER_LPX, scale) } else { 0 };
        let row_h = spx(TABLE_ROW_LPX, scale).max(1);
        let body_h = (r.h - 2 * b - header_h).max(0);
        (body_h / row_h) as usize
    }

    pub fn compute_sb(&self, r: Rect, has_header: bool, total: usize, scale: f32) -> Option<VScrollbar> {
        let b = bdr_px(scale);
        let header_h = if has_header { spx(TABLE_HEADER_LPX, scale) } else { 0 };
        let visible = self.visible_count(r, has_header, scale);
        if total <= visible || visible == 0 {
            return None;
        }
        let sb_w = spx(12, scale);
        let body_y = r.y + b + header_h + spx(2, scale);
        let body_bottom = r.y + r.h - b - spx(2, scale);
        let sbx = r.x + r.w - b - sb_w - spx(2, scale);
        let sbh = (body_bottom - body_y).max(1);
        VScrollbar::from_counts(
            sbx,
            body_y,
            sb_w,
            sbh,
            visible as i32,
            total as i32,
            self.scroll as i32,
            VScrollbar::min_thumb_px(sb_w, sbh),
            sb_w.max(spx(16, scale)).max(16),
        )
    }

    pub fn sb_press(
        &mut self,
        r: Rect,
        has_header: bool,
        total: usize,
        scale: f32,
        mx: i32,
        my: i32,
    ) -> bool {
        let Some(sb) = self.compute_sb(r, has_header, total, scale) else {
            self.sb_geom = None;
            return false;
        };
        if let Some((grab, jump)) = sb.on_press(mx, my) {
            self.sb_geom = Some(sb);
            self.sb_drag = Some(grab);
            self.sb_hover = true;
            if let Some(ns) = jump {
                self.scroll = ns.max(0) as usize;
            }
            return true;
        }
        false
    }

    pub fn sb_motion(
        &mut self,
        r: Rect,
        has_header: bool,
        total: usize,
        scale: f32,
        mx: i32,
        my: i32,
    ) -> bool {
        if let Some(grab) = self.sb_drag {
            let sb = self.sb_geom.or_else(|| self.compute_sb(r, has_header, total, scale));
            if let Some(sb) = sb {
                let ns = sb.drag_scroll(my, grab).max(0) as usize;
                if ns != self.scroll {
                    self.scroll = ns;
                    return true;
                }
            }
            return false;
        }
        let hov = self
            .compute_sb(r, has_header, total, scale)
            .is_some_and(|sb| sb.hit_track(mx, my));
        if hov != self.sb_hover {
            self.sb_hover = hov;
            return true;
        }
        false
    }

    pub fn sb_release(&mut self, mx: i32, my: i32) -> bool {
        if self.sb_drag.take().is_some() {
            self.sb_hover = self.sb_geom.is_some_and(|sb| sb.hit_track(mx, my));
            self.sb_geom = None;
            return true;
        }
        false
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_table(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    headers: &[&str],
    col_widths_logical: &[i32],
    rows: &[TableRowData],
    state: &TableState,
    scale: f32,
    pal: &Palette,
) {
    let b = bdr_px(scale);
    let rad = spx(8, scale).min((r.w.min(r.h) / 2).max(0));
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.table);

    let has_header = !headers.is_empty();
    let header_h = if has_header { spx(TABLE_HEADER_LPX, scale) } else { 0 };
    let row_h = spx(TABLE_ROW_LPX, scale);
    let _visible = state.visible_count(r, has_header, scale);
    let sb = state.compute_sb(r, has_header, rows.len(), scale);
    let sb_w = sb.map(|s| s.track_w + spx(4, scale)).unwrap_or(0);
    let content_w = (r.w - 2 * b - sb_w).max(20);

    // Compute physical column widths (last column stretches, bounded within content_w)
    let ncols = headers.len().max(col_widths_logical.len()).max(1);
    let mut col_w = Vec::with_capacity(ncols);
    let min_col = spx(24, scale).min(content_w / ncols as i32).max(1);
    let mut used = 0;
    for i in 0..ncols {
        if i + 1 == ncols {
            col_w.push((content_w - used).max(0));
        } else {
            let max_here = (content_w - used - min_col * (ncols - 1 - i) as i32).max(0);
            let w = spx(*col_widths_logical.get(i).unwrap_or(&120), scale).min(max_here);
            col_w.push(w);
            used += w;
        }
    }

    let pad = spx(8, scale);

    // Header bar
    if has_header {
        let hy = r.y + b;
        fill_rounded_rect(surf, r.x + b, hy, (r.w - 2 * b).max(4), header_h, (rad - b).max(0), pal.card2);
        // Flatten header bottom edge cleanly
        surf.fill_rect(r.x + b, hy + header_h / 2, (r.w - 2 * b).max(4), header_h - header_h / 2, pal.card2);
        let mut cx = r.x + b;
        let baseline = text.optical_baseline_y(hy, header_h, SUB_FONT_LPX, scale, FontRole::UiBold);
        for (i, hdr) in headers.iter().enumerate() {
            let cw = col_w[i];
            let shown = ellipsize(text, hdr, (cw - pad * 2).max(12), SUB_FONT_LPX, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                cx + pad,
                baseline,
                cx + cw - pad,
                &shown,
                SUB_FONT_LPX,
                scale,
                FontRole::UiBold,
                pal.text_dim,
            );
            if i + 1 < headers.len() {
                surf.fill_rect(cx + cw - b, hy + spx(5, scale), b, (header_h - spx(10, scale)).max(2), pal.header_line);
            }
            cx += cw;
        }
        surf.fill_rect(r.x + b, hy + header_h - b, r.w - 2 * b, b, pal.header_line);
    }

    // Rows
    let body_y = r.y + b + header_h;
    let body_bottom = r.y + r.h - b;
    let bar_w = spx(3, scale).max(2);
    let eff_scroll = state.scroll.min(rows.len().saturating_sub(_visible));
    for (vis_idx, row) in rows.iter().skip(eff_scroll).enumerate() {
        let ry = body_y + (vis_idx as i32) * row_h;
        if ry + row_h > body_bottom {
            break;
        }
        let abs_idx = eff_scroll + vis_idx;
        let is_sel = state.selected == Some(abs_idx);
        let is_hov = state.hovered == Some(abs_idx);
        if is_sel {
            fill_rounded_rect(surf, r.x + b + spx(3, scale), ry + spx(1, scale), (content_w - spx(5, scale)).max(4), row_h - spx(2, scale), spx(5, scale), pal.table_sel);
            fill_rounded_rect(surf, r.x + b + spx(3, scale), ry + spx(4, scale), bar_w, (row_h - spx(8, scale)).max(4), bar_w / 2, pal.accent);
        } else if is_hov {
            fill_rounded_rect(surf, r.x + b + spx(3, scale), ry + spx(1, scale), (content_w - spx(5, scale)).max(4), row_h - spx(2, scale), spx(5, scale), pal.table_hover);
        }
        let fg = if is_sel {
            pal.table_sel_text
        } else if row.disabled {
            pal.row_dim
        } else {
            pal.table_text
        };

        let mut cx = r.x + b;
        let baseline = text.optical_baseline_y(ry, row_h, UI_FONT_LPX, scale, FontRole::UiRegular);
        for (ci, cell) in row.cells.iter().enumerate().take(ncols) {
            let cw = col_w[ci];
            let mut text_x = cx + pad + if ci == 0 { spx(2, scale) } else { 0 };
            if ci == 0 {
                if let Some(ic) = row.icon {
                    let isz = spx(15, scale);
                    let iy = ry + (row_h - isz) / 2;
                    match ic {
                        "drive" => palette::draw_drive_icon(surf, text_x, iy, isz),
                        "cloud" => palette::draw_cloud_icon(surf, text_x, iy, isz),
                        _ => {}
                    }
                    text_x += isz + spx(5, scale);
                }
            }
            let avail = (cx + cw - pad - text_x).max(8);
            let shown = ellipsize(text, cell, avail, UI_FONT_LPX, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                text_x,
                baseline,
                cx + cw - pad,
                &shown,
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                fg,
            );
            cx += cw;
        }
    }

    // Pill vertical scrollbar
    if let Some(sb) = sb {
        draw_pill_scrollbar(surf, &sb, state.sb_drag.is_some(), state.sb_hover, scale, pal);
    }

    // Stroke outer container last so rounded corners look crisp
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, b, pal.field_border);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{install_for_test, TextKeymap};

    #[test]
    fn text_boxes_type_ukrainian_letters_in_the_ukrainian_layout() {
        // keycode 10: a/A + ф/Ф, keycode 11: g/G + п/П, keycode 12: AltGr level г -> ґ.
        install_for_test(TextKeymap::from_parts(
            10,
            6,
            vec![
                0x61, 0x41, 0x06c6, 0x06e6, 0, 0, //
                0x67, 0x47, 0x06d0, 0x06f0, 0, 0, //
                0x75, 0x55, 0x06c7, 0x06e7, 0x06ad, 0x06bd,
            ],
        ));
        let g2 = 1u16 << 13;
        let mut t = TextInputState::new("", 64);
        assert!(t.type_key(10, g2));
        assert!(t.type_key(11, g2 | 1));
        assert!(t.type_key(12, g2 | 0x80));
        assert!(t.type_key(10, 0));
        assert_eq!(t.text, "фПґa");
        assert!(!t.type_key(200, 0), "keys without a character type nothing");

        let mut off = TextInputState::new("x", 64);
        off.enabled = false;
        assert!(!off.type_key(10, g2));
        assert_eq!(off.text, "x");
    }

    #[test]
    fn table_scrollbar_and_narrow_columns_respect_bounds() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let pal = Palette::for_mode(nfua_common_rs::theme::ThemeMode::Dark, "#0078d7");
        let tbl_rect = Rect::new(10, 10, 180, 160);
        let mut st = TableState {
            selected: Some(0),
            scroll: 20,
            hovered: None,
            sb_drag: None,
            sb_hover: false,
            sb_geom: None,
        };
        let rows: Vec<TableRowData> = (0..30)
            .map(|i| TableRowData {
                cells: vec![format!("Drive {i}"), "On".into()],
                disabled: false,
                icon: None,
            })
            .collect();
        let sb = st.compute_sb(tbl_rect, true, rows.len(), 1.0).expect("table sb");
        assert!(sb.hit_w >= 16, "hit width {} < 16", sb.hit_w);
        assert!(sb.thumb_h >= VScrollbar::min_thumb_px(sb.track_w, sb.track_h));

        // Clamp scroll on resize-grow
        let tall = Rect::new(10, 10, 180, 1200);
        let vis_tall = st.visible_count(tall, true, 1.0);
        st.ensure_visible(rows.len(), vis_tall);
        assert_eq!(st.scroll, 0);

        // Render narrow table at multiple widths: must not panic or bleed
        let mut surf = ShmSurface::new_offscreen(200, 200);
        draw_table(&mut surf, &mut text, tbl_rect, &["Name", "State"], &[295, 100], &rows, &st, 1.0, &pal);
        let by = text.optical_baseline_y(10, 30, UI_FONT_LPX, 1.0, FontRole::UiRegular);
        assert!(by > 10 && by < 40);
    }
}
