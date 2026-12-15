//! Dual-mode (`Classic` | `Modern` `C6 — Titanium Neon`) rendering & hit-testing for `nfua-run-rs`:
//! - Main Run dialog (`397 x 141` logical -> `794 x 282` @ 200% HiDPI)
//! - MRU History dropdown popup (override-redirect X11 popup, up to 10 visible items + scrollbar)
//! - Live semantic suggestions popup (up to 6 items: `label  —  detail`)
//! - Modal Error Box (`'<name>' was not found`, `"Did you mean…?"` buttons, `"Search NFUA OS"`, `OK`)

use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::UiStyle;

use crate::complete::Suggestion;
use crate::edit::TextEdit;
use crate::theme_pal::{px, Palette, Rgb};

pub const LOGICAL_W: i32 = 397;
pub const LOGICAL_H: i32 = 141;
pub const FONT_PX: f32 = 12.0;
pub const DESCRIPTION: &str =
    "Enter the name of a program, folder, document or web address, and it opens.";

#[inline]
fn focus_border_px(scale: f32) -> i32 {
    (1.5 * scale).round().max(1.0) as i32
}

#[inline]
fn modern_outer_matte(tok: &ModernTokens) -> Rgb {
    if tok.is_light {
        (0xe6, 0xea, 0xf1)
    } else {
        (0x02, 0x03, 0x05)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Combo,
    Ok,
    Cancel,
    Browse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainHit {
    ComboText,
    ComboArrow,
    Ok,
    Cancel,
    Browse,
}

#[derive(Debug, Clone, Copy)]
pub struct RectI {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl RectI {
    pub fn contains(self, px_x: i32, px_y: i32) -> bool {
        px_x >= self.x && px_x < self.x + self.w && px_y >= self.y && px_y < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MainLayout {
    pub combo: RectI,
    pub combo_text: RectI,
    pub combo_arrow: RectI,
    pub ok: RectI,
    pub cancel: RectI,
    pub browse: RectI,
    pub strip_y: i32,
}

impl MainLayout {
    pub fn compute(scale: f32, ui_style: UiStyle) -> Self {
        let l = |v: i32| px(v, scale);
        let b1 = l(1);
        if ui_style.is_modern() {
            let arrow_w = l(26);
            let combo = RectI {
                x: l(62),
                y: l(55),
                w: l(315),
                h: l(28),
            };
            let combo_arrow = RectI {
                x: combo.x + combo.w - arrow_w - b1,
                y: combo.y + b1,
                w: arrow_w,
                h: combo.h - 2 * b1,
            };
            let combo_text = RectI {
                x: combo.x + l(10),
                y: combo.y + b1,
                w: (combo.w - l(10) - arrow_w - l(2)).max(1),
                h: combo.h - 2 * b1,
            };
            let strip_y = l(91);
            let btn_y = l(101);
            let btn_h = l(28);
            return Self {
                combo,
                combo_text,
                combo_arrow,
                ok: RectI {
                    x: l(131),
                    y: btn_y,
                    w: l(78),
                    h: btn_h,
                },
                cancel: RectI {
                    x: l(217),
                    y: btn_y,
                    w: l(78),
                    h: btn_h,
                },
                browse: RectI {
                    x: l(303),
                    y: btn_y,
                    w: l(84),
                    h: btn_h,
                },
                strip_y,
            };
        }

        let arrow_w = l(17);
        let combo = RectI {
            x: l(54),
            y: l(59),
            w: l(332),
            h: l(23),
        };
        let combo_arrow = RectI {
            x: combo.x + combo.w - arrow_w - b1,
            y: combo.y + b1,
            w: arrow_w,
            h: combo.h - 2 * b1,
        };
        let combo_text = RectI {
            x: combo.x + b1 + l(4),
            y: combo.y + b1,
            w: (combo.w - 2 * b1 - l(4) - arrow_w).max(1),
            h: combo.h - 2 * b1,
        };
        let strip_y = l(97);
        let btn_y = l(108);
        let btn_w = l(75);
        let btn_h = l(23);
        Self {
            combo,
            combo_text,
            combo_arrow,
            ok: RectI {
                x: l(149),
                y: btn_y,
                w: btn_w,
                h: btn_h,
            },
            cancel: RectI {
                x: l(230),
                y: btn_y,
                w: btn_w,
                h: btn_h,
            },
            browse: RectI {
                x: l(311),
                y: btn_y,
                w: btn_w,
                h: btn_h,
            },
            strip_y,
        }
    }

    pub fn compute_for_engine(engine: &mut TextEngine, scale: f32, ui_style: UiStyle) -> Self {
        let mut layout = Self::compute(scale, ui_style);
        let l = |v: i32| px(v, scale);
        let modern = ui_style.is_modern();
        let open_x = if modern { l(20) } else { l(11) };
        let open_max_x = if modern { l(60) } else { l(53) };
        let open_lbl = i18n::tr("Open:");
        let open_w = engine.measure_width(open_lbl, FONT_PX, scale, FontRole::UiRegular);
        let gap = l(4);
        let extra = ((open_x + open_w + gap) - open_max_x).max(0).min(l(64));
        if extra > 0 {
            layout.combo.x += extra;
            layout.combo.w = (layout.combo.w - extra).max(l(120));
            layout.combo_text.x += extra;
            layout.combo_text.w = (layout.combo_text.w - extra).max(l(80));
        }

        // Expand OK / Cancel / Browse... leftwards if translated labels exceed default button width.
        let btn_pad = l(16);
        let gap_btn = if modern { l(8) } else { l(6) };
        let right_edge = layout.browse.x + layout.browse.w;
        let browse_w = layout
            .browse
            .w
            .max(engine.measure_width(i18n::tr("Browse..."), FONT_PX, scale, FontRole::UiRegular) + btn_pad);
        let cancel_w = layout
            .cancel
            .w
            .max(engine.measure_width(i18n::tr("Cancel"), FONT_PX, scale, FontRole::UiRegular) + btn_pad);
        let ok_w = layout
            .ok
            .w
            .max(engine.measure_width(i18n::tr("OK"), FONT_PX, scale, FontRole::UiRegular) + btn_pad);

        let left_limit = if modern { l(10) } else { l(11) };
        if browse_w > layout.browse.w || cancel_w > layout.cancel.w || ok_w > layout.ok.w {
            let bx = (right_edge - browse_w).max(left_limit);
            let cx = (bx - gap_btn - cancel_w).max(left_limit);
            let ox = (cx - gap_btn - ok_w).max(left_limit);
            layout.browse.x = bx;
            layout.browse.w = right_edge - bx;
            layout.cancel.x = cx;
            layout.cancel.w = bx - gap_btn - cx;
            layout.ok.x = ox;
            layout.ok.w = cx - gap_btn - ox;
        }
        layout
    }

    pub fn hit_test(&self, x: i32, y: i32) -> Option<MainHit> {
        if self.combo_arrow.contains(x, y) {
            Some(MainHit::ComboArrow)
        } else if self.combo.contains(x, y) {
            Some(MainHit::ComboText)
        } else if self.ok.contains(x, y) {
            Some(MainHit::Ok)
        } else if self.cancel.contains(x, y) {
            Some(MainHit::Cancel)
        } else if self.browse.contains(x, y) {
            Some(MainHit::Browse)
        } else {
            None
        }
    }
}

/// Word-wrap plain text (honoring explicit `\n`) to `max_w` physical pixels.
pub fn wrap_text(
    engine: &mut TextEngine,
    text: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let mut lines = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in para.split_whitespace() {
            let cand = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            let w = engine.measure_width(&cand, logical_px, scale, role);
            if !current.is_empty() && w > max_w {
                lines.push(current);
                current = word.to_string();
            } else {
                current = cand;
            }
        }
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Draw a crisp diagonal line segment with thickness `thick` (square cap look matching Qt).
fn draw_thick_line(
    surf: &mut ShmSurface,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    thick: i32,
    rgb: Rgb,
) {
    let dx = (x1 - x0).abs();
    let dy = (y1 - y0).abs();
    let steps = dx.max(dy).max(1);
    let half = thick / 2;
    for i in 0..=steps {
        let px_x = x0 + ((x1 - x0) * i + steps / 2) / steps;
        let px_y = y0 + ((y1 - y0) * i + steps / 2) / steps;
        surf.fill_rect(px_x - half, px_y - half, thick.max(1), thick.max(1), rgb);
    }
}

/// Draw text clipped cleanly to `[clip_x0, clip_x1)` (for scrolled text boxes).
#[allow(clippy::too_many_arguments)]
fn draw_text_clipped_x(
    surf: &mut ShmSurface,
    engine: &mut TextEngine,
    origin_x: i32,
    baseline_y: i32,
    clip_x0: i32,
    clip_x1: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: Rgb,
) {
    if text.is_empty() || clip_x0 >= clip_x1 {
        return;
    }
    let layout = engine.layout_line(text, logical_px, scale, role);
    if origin_x >= clip_x0 {
        surf.draw_text(
            engine, origin_x, baseline_y, clip_x1, text, logical_px, scale, role, rgb,
        );
        return;
    }
    // Render only glyphs overlapping [clip_x0, clip_x1) by finding the first visible char
    let mut start_char = 0usize;
    let mut start_x = origin_x;
    for (i, g) in layout.glyphs.iter().enumerate() {
        if origin_x + g.x_phys + g.advance_phys >= clip_x0 {
            start_char = i;
            start_x = origin_x + g.x_phys;
            break;
        }
    }
    if let Some((byte_idx, _)) = text.char_indices().nth(start_char) {
        let sub = &text[byte_idx..];
        // Mask out left overhang by saving/restoring pixels left of clip_x0 if needed
        let bw = surf.width() as usize;
        let bh = surf.height() as i32;
        let save_x0 = (start_x - 4).max(0);
        let save_x1 = clip_x0.min(surf.width() as i32);
        let y0 = (baseline_y - layout.ascent_phys - 2).max(0);
        let y1 = (baseline_y + layout.descent_phys + 4).min(bh);
        let mut saved = Vec::new();
        if save_x0 < save_x1 && y0 < y1 {
            let sw = (save_x1 - save_x0) as usize;
            saved.resize(sw * (y1 - y0) as usize * 4, 0);
            let pix = surf.pixels();
            for row in 0..(y1 - y0) as usize {
                let src_off = (((y0 as usize + row) * bw) + save_x0 as usize) * 4;
                let dst_off = row * sw * 4;
                saved[dst_off..dst_off + sw * 4].copy_from_slice(&pix[src_off..src_off + sw * 4]);
            }
        }
        surf.draw_text(
            engine, start_x, baseline_y, clip_x1, sub, logical_px, scale, role, rgb,
        );
        if !saved.is_empty() {
            let sw = (save_x1 - save_x0) as usize;
            let pix = surf.pixels_mut();
            for row in 0..(y1 - y0) as usize {
                let dst_off = (((y0 as usize + row) * bw) + save_x0 as usize) * 4;
                let src_off = row * sw * 4;
                pix[dst_off..dst_off + sw * 4].copy_from_slice(&saved[src_off..src_off + sw * 4]);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    engine: &mut TextEngine,
    rect: RectI,
    label: &str,
    accel_idx: Option<usize>,
    alt_held: bool,
    enabled: bool,
    is_default: bool,
    focused: bool,
    hovered: bool,
    pressed: bool,
    pal: &Palette,
    scale: f32,
) {
    let b1 = px(1, scale);
    if pal.is_modern() {
        let tok = &pal.tok;
        let bf = focus_border_px(scale);
        let r_pill = ModernTokens::radius_px(tok.r_pill, rect.w, rect.h, scale);
        let (ink, role) = if is_default {
            if !enabled {
                fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r_pill, tok.card);
                stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r_pill, b1, tok.border);
                (tok.muted, FontRole::UiRegular)
            } else {
                let bg = if pressed {
                    mix_rgb(tok.accent, (0, 0, 0), 0.18)
                } else if hovered {
                    if tok.is_light {
                        mix_rgb(tok.accent, (0, 0, 0), 0.10)
                    } else {
                        mix_rgb(tok.accent, (255, 255, 255), 0.12)
                    }
                } else {
                    tok.accent
                };
                fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r_pill, bg);
                if focused {
                    stroke_rounded_rect(
                        surf,
                        rect.x,
                        rect.y,
                        rect.w,
                        rect.h,
                        r_pill,
                        bf,
                        mix_rgb(tok.accent, tok.text, 0.55),
                    );
                }
                (tok.accent_ink, FontRole::UiBold)
            }
        } else if !enabled {
            fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r_pill, tok.card);
            stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r_pill, b1, tok.border);
            (tok.muted, FontRole::UiRegular)
        } else {
            let bg = if pressed {
                mix_rgb(tok.card2, tok.accent, 0.22)
            } else if hovered {
                tok.hover
            } else {
                tok.card2
            };
            let (bw, border_col) = if focused {
                (bf, tok.accent)
            } else if pressed {
                (b1, tok.accent)
            } else if hovered {
                (b1, mix_rgb(tok.border_strong, tok.accent, 0.45))
            } else {
                (b1, tok.border_strong)
            };
            fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r_pill, bg);
            stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r_pill, bw, border_col);
            (tok.text, FontRole::UiRegular)
        };

        let layout = engine.layout_line(label, FONT_PX, scale, role);
        let tx = rect.x + (rect.w - layout.width_phys) / 2;
        let baseline = rect.y + (rect.h + layout.ascent_phys - layout.descent_phys) / 2;
        surf.draw_text(
            engine,
            tx,
            baseline,
            rect.x + rect.w - b1,
            label,
            FONT_PX,
            scale,
            role,
            ink,
        );
        if alt_held && enabled {
            if let Some(ai) = accel_idx {
                if let Some(g) = layout.glyphs.get(ai) {
                    surf.fill_rect(
                        tx + g.x_phys,
                        baseline + b1,
                        g.advance_phys.max(px(4, scale)),
                        b1,
                        ink,
                    );
                }
            }
        }
        return;
    }

    let b2 = px(2, scale);
    let bg = if !enabled {
        pal.button
    } else if pressed {
        pal.pressed
    } else if hovered {
        pal.button_hover
    } else {
        pal.button
    };
    let (bw, border_col) = if !enabled {
        (b1, pal.button_border_disabled)
    } else if is_default {
        (b2, if hovered { pal.accent_hover } else { pal.accent })
    } else if focused {
        (b2, pal.focus_line)
    } else if hovered {
        (b1, pal.button_hover_line)
    } else {
        (b1, pal.button_border)
    };
    let ink = if enabled { pal.text } else { pal.text_disabled };

    surf.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
    surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, bw, border_col);

    let layout = engine.layout_line(label, FONT_PX, scale, FontRole::UiRegular);
    let tx = rect.x + (rect.w - layout.width_phys) / 2;
    let baseline = rect.y + (rect.h + layout.ascent_phys - layout.descent_phys) / 2;
    surf.draw_text(
        engine,
        tx,
        baseline,
        rect.x + rect.w - b1,
        label,
        FONT_PX,
        scale,
        FontRole::UiRegular,
        ink,
    );
    if alt_held && enabled {
        if let Some(ai) = accel_idx {
            if let Some(g) = layout.glyphs.get(ai) {
                surf.fill_rect(
                    tx + g.x_phys,
                    baseline + b1,
                    g.advance_phys.max(px(4, scale)),
                    b1,
                    ink,
                );
            }
        }
    }
}

pub struct MainRenderState<'a> {
    pub pal: &'a Palette,
    pub scale: f32,
    pub run_icon: Option<&'a IconPixmap>,
    pub edit: &'a mut TextEdit,
    pub focus: Focus,
    pub hover: Option<MainHit>,
    pub pressed: Option<MainHit>,
    pub alt_held: bool,
    pub dropdown_open: bool,
    pub caret_visible: bool,
}

/// Render the main `397 x 141` logical Run dialog into `surf`.
pub fn render_main(surf: &mut ShmSurface, engine: &mut TextEngine, st: &mut MainRenderState<'_>) {
    let s = st.scale;
    let l = |v: i32| px(v, s);
    let pal = st.pal;
    let modern = pal.is_modern();
    let tok = &pal.tok;
    let layout = MainLayout::compute_for_engine(engine, s, pal.ui_style);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let b1 = l(1);

    // 1. Background / container & inner card
    if modern {
        surf.clear(modern_outer_matte(tok));
        let cont_x = l(2);
        let cont_y = l(2);
        let cont_w = (w - l(4)).max(1);
        let cont_h = (h - l(4)).max(1);
        let r_win = ModernTokens::radius_px(tok.r_window, cont_w, cont_h, s);
        fill_rounded_rect(surf, cont_x, cont_y, cont_w, cont_h, r_win, tok.canvas);
        stroke_rounded_rect(surf, cont_x, cont_y, cont_w, cont_h, r_win, b1, tok.border);

        // Elevated 12 lpx inner form card
        draw_card(surf, l(10), l(9), (w - l(20)).max(1), l(82), s, tok);
    } else {
        surf.fill_rect(0, 0, w, layout.strip_y, pal.body);
        surf.fill_rect(0, layout.strip_y, w, b1, pal.strip_line);
        surf.fill_rect(
            0,
            layout.strip_y + b1,
            w,
            h - layout.strip_y - b1,
            pal.strip,
        );
    }

    // 2. Top-left real `app-run` icon
    let icon_x = if modern { l(20) } else { l(11) };
    if let Some(ic) = st.run_icon {
        surf.blit_icon(icon_x, l(17), ic);
    }

    // 3. Explanatory description (2 lines at default 12 lpx; tightens to 11 lpx only if locale wraps to 3)
    let (desc_x, desc_w, desc_col) = if modern {
        (l(62), l(315), tok.muted)
    } else {
        (l(54), l(332), pal.text)
    };
    let desc_text = i18n::tr(DESCRIPTION);
    let mut desc_font_px = FONT_PX;
    let mut desc_lines = wrap_text(engine, desc_text, desc_w, desc_font_px, s, FontRole::UiRegular);
    if desc_lines.len() > 2 {
        let smaller = wrap_text(engine, desc_text, desc_w, 11.0, s, FontRole::UiRegular);
        if smaller.len() <= 2 {
            desc_font_px = 11.0;
            desc_lines = smaller;
        }
    }
    let (asc_d, desc_d, lh_d) = engine.line_metrics(desc_font_px, s, FontRole::UiRegular);
    let line_step = lh_d.max(asc_d + desc_d);
    let desc_top = if desc_lines.len() > 2 { l(12) } else { l(17) };
    let max_desc_lines = if desc_lines.len() > 2 { 3 } else { 2 };
    for (idx, ln) in desc_lines.iter().take(max_desc_lines).enumerate() {
        let base_y = desc_top + asc_d + (idx as i32) * line_step;
        surf.draw_text(
            engine,
            desc_x,
            base_y,
            desc_x + desc_w,
            ln,
            desc_font_px,
            s,
            FontRole::UiRegular,
            desc_col,
        );
    }
    let (asc, desc, _) = engine.line_metrics(FONT_PX, s, FontRole::UiRegular);

    // 4. "Open:" label vertically centered with combo
    let text_col = if modern { tok.text } else { pal.text };
    let open_x = if modern { l(20) } else { l(11) };
    let open_max_x = (layout.combo.x - l(2)).max(open_x + l(20));
    let open_lbl = i18n::tr("Open:");
    let open_layout = engine.layout_line(open_lbl, FONT_PX, s, FontRole::UiRegular);
    let open_base = layout.combo.y + (layout.combo.h + asc - desc) / 2;
    surf.draw_text(
        engine,
        open_x,
        open_base,
        open_max_x,
        open_lbl,
        FONT_PX,
        s,
        FontRole::UiRegular,
        text_col,
    );
    if st.alt_held {
        if let Some(g) = open_layout.glyphs.first() {
            surf.fill_rect(
                open_x + g.x_phys,
                open_base + b1,
                g.advance_phys.max(l(5)),
                b1,
                text_col,
            );
        }
    }

    // 5. Editable ComboBox
    let combo = layout.combo;
    let combo_hovered = matches!(st.hover, Some(MainHit::ComboText | MainHit::ComboArrow));
    let combo_focused = st.focus == Focus::Combo && !st.dropdown_open;
    if modern {
        let r_input = ModernTokens::radius_px(tok.r_input, combo.w, combo.h, s);
        let input_bg = if combo_hovered && !combo_focused {
            mix_rgb(tok.sidebar, tok.card2, 0.55)
        } else {
            tok.sidebar
        };
        let (cbw, combo_border) = if combo_focused {
            (focus_border_px(s), tok.accent)
        } else if combo_hovered {
            (b1, tok.border_strong)
        } else {
            (b1, tok.border)
        };
        fill_rounded_rect(surf, combo.x, combo.y, combo.w, combo.h, r_input, input_bg);
        stroke_rounded_rect(
            surf,
            combo.x,
            combo.y,
            combo.w,
            combo.h,
            r_input,
            cbw,
            combo_border,
        );
    } else {
        let combo_border = if combo_focused {
            pal.accent
        } else if combo_hovered {
            pal.edit_hover
        } else {
            pal.edit_border
        };
        surf.fill_rect(combo.x, combo.y, combo.w, combo.h, pal.edit);
        surf.stroke_rect(combo.x, combo.y, combo.w, combo.h, b1, combo_border);
    }

    // Ensure caret fits inside visible text area
    let text_area = layout.combo_text;
    st.edit
        .ensure_caret_visible(text_area.w - l(2), engine, FONT_PX, s);
    let text_origin_x = text_area.x - st.edit.scroll_x;
    let text_clip_x0 = text_area.x;
    let text_clip_x1 = text_area.x + text_area.w;
    let text_base = engine.optical_baseline_y(combo.y, combo.h, FONT_PX, s, FontRole::UiRegular);
    let sel_bg = if modern { tok.accent } else { pal.accent };
    let sel_ink = if modern { tok.accent_ink } else { pal.on_accent };

    // Selection highlight + text rendering
    if let Some((sel_s, sel_e)) = st.edit.selection_range() {
        let sx0 = (text_origin_x + st.edit.char_x_phys(sel_s, engine, FONT_PX, s))
            .max(text_clip_x0)
            .min(text_clip_x1);
        let sx1 = (text_origin_x + st.edit.char_x_phys(sel_e, engine, FONT_PX, s))
            .max(text_clip_x0)
            .min(text_clip_x1);
        let sel_h = (asc + desc + l(2)).min(combo.h - 2 * b1 - l(2));
        let sel_y = combo.y + (combo.h - sel_h) / 2;
        if sx1 > sx0 {
            if modern {
                let sr = ModernTokens::radius_px(4, sx1 - sx0, sel_h, s);
                fill_rounded_rect(surf, sx0, sel_y, sx1 - sx0, sel_h, sr, sel_bg);
            } else {
                surf.fill_rect(sx0, sel_y, sx1 - sx0, sel_h, sel_bg);
            }
        }

        // Draw unselected prefix, selected middle in contrast ink, unselected suffix
        let sb = st.edit.byte_index(sel_s);
        let eb = st.edit.byte_index(sel_e);
        let pre = &st.edit.text[..sb];
        let mid = &st.edit.text[sb..eb];
        let post = &st.edit.text[eb..];
        let mid_x = text_origin_x + st.edit.char_x_phys(sel_s, engine, FONT_PX, s);
        let post_x = text_origin_x + st.edit.char_x_phys(sel_e, engine, FONT_PX, s);

        draw_text_clipped_x(
            surf,
            engine,
            text_origin_x,
            text_base,
            text_clip_x0,
            text_clip_x1,
            pre,
            FONT_PX,
            s,
            FontRole::UiRegular,
            text_col,
        );
        draw_text_clipped_x(
            surf,
            engine,
            mid_x,
            text_base,
            text_clip_x0,
            text_clip_x1,
            mid,
            FONT_PX,
            s,
            FontRole::UiRegular,
            sel_ink,
        );
        draw_text_clipped_x(
            surf,
            engine,
            post_x,
            text_base,
            text_clip_x0,
            text_clip_x1,
            post,
            FONT_PX,
            s,
            FontRole::UiRegular,
            text_col,
        );
    } else {
        draw_text_clipped_x(
            surf,
            engine,
            text_origin_x,
            text_base,
            text_clip_x0,
            text_clip_x1,
            &st.edit.text,
            FONT_PX,
            s,
            FontRole::UiRegular,
            text_col,
        );
        // Blinking caret when focused without full selection
        if combo_focused && st.caret_visible {
            let cx = text_origin_x + st.edit.char_x_phys(st.edit.cursor, engine, FONT_PX, s);
            if cx >= text_clip_x0 && cx < text_clip_x1 {
                let cap_h = engine.cap_height_phys(FONT_PX, s, FontRole::UiRegular);
                let (cy, ch) = nfua_common_rs::text::caret_rect(text_base, cap_h);
                surf.fill_rect(cx, cy, b1, ch, text_col);
            }
        }
    }

    // Dropdown chevron V
    let ar = layout.combo_arrow;
    if modern && (st.hover == Some(MainHit::ComboArrow) || st.dropdown_open) {
        let pad = l(3);
        let pw = (ar.w - 2 * pad).max(1);
        let ph = (ar.h - 2 * pad).max(1);
        let hr = ModernTokens::radius_px(6, pw, ph, s);
        let hbg = if st.dropdown_open {
            tok.accent_soft
        } else {
            tok.hover
        };
        fill_rounded_rect(surf, ar.x + pad, ar.y + pad, pw, ph, hr, hbg);
    }
    let chev_col = if modern {
        if st.dropdown_open {
            tok.accent
        } else if st.hover == Some(MainHit::ComboArrow) {
            tok.text
        } else {
            tok.muted
        }
    } else {
        pal.text
    };
    let cx = ar.x + (ar.w - 1) / 2 + 1;
    let cy = ar.y + (ar.h - 1) / 2 + 1;
    let a = l(4);
    draw_thick_line(surf, cx - a, cy - a / 2, cx, cy + a / 2, b1, chev_col);
    draw_thick_line(surf, cx, cy + a / 2, cx + a, cy - a / 2, b1, chev_col);

    // 6. Action buttons: OK, Cancel, Browse...
    let ok_enabled = !st.edit.text.trim().is_empty();
    let ok_is_default =
        ok_enabled && !matches!(st.focus, Focus::Cancel | Focus::Browse);
    draw_button(
        surf,
        engine,
        layout.ok,
        i18n::tr("OK"),
        None,
        st.alt_held,
        ok_enabled,
        ok_is_default,
        st.focus == Focus::Ok,
        st.hover == Some(MainHit::Ok),
        st.pressed == Some(MainHit::Ok) && st.hover == Some(MainHit::Ok),
        pal,
        s,
    );
    draw_button(
        surf,
        engine,
        layout.cancel,
        i18n::tr("Cancel"),
        None,
        st.alt_held,
        true,
        false,
        st.focus == Focus::Cancel,
        st.hover == Some(MainHit::Cancel),
        st.pressed == Some(MainHit::Cancel) && st.hover == Some(MainHit::Cancel),
        pal,
        s,
    );
    draw_button(
        surf,
        engine,
        layout.browse,
        i18n::tr("Browse..."),
        Some(0),
        st.alt_held,
        true,
        false,
        st.focus == Focus::Browse,
        st.hover == Some(MainHit::Browse),
        st.pressed == Some(MainHit::Browse) && st.hover == Some(MainHit::Browse),
        pal,
        s,
    );
}

// ---------------------------------------------------------------------------
// MRU History Dropdown Popup
// ---------------------------------------------------------------------------

pub const DROPDOWN_MAX_VISIBLE: usize = 10;

pub fn dropdown_size_for_width(
    combo_w: i32,
    item_count: usize,
    scale: f32,
    ui_style: UiStyle,
) -> (u32, u32) {
    let vis = item_count.clamp(1, DROPDOWN_MAX_VISIBLE) as i32;
    let w = combo_w.max(1) as u32;
    if ui_style.is_modern() {
        let h = (vis * px(26, scale) + 2 * px(4, scale)).max(1) as u32;
        (w, h)
    } else {
        let h = (vis * px(20, scale) + 2 * px(1, scale)).max(1) as u32;
        (w, h)
    }
}

#[cfg(test)]
pub fn dropdown_size(item_count: usize, scale: f32, ui_style: UiStyle) -> (u32, u32) {
    let w = if ui_style.is_modern() {
        px(315, scale)
    } else {
        px(332, scale)
    };
    dropdown_size_for_width(w, item_count, scale, ui_style)
}

pub fn dropdown_scrollbar(
    w: i32,
    h: i32,
    item_count: usize,
    scroll_top: usize,
    scale: f32,
    ui_style: UiStyle,
) -> Option<VScrollbar> {
    if item_count <= DROPDOWN_MAX_VISIBLE {
        return None;
    }
    let l = |v: i32| px(v, scale);
    let min_hit_w = l(14).max(14);
    if ui_style.is_modern() {
        let pad_x = l(4);
        let pad_y = l(4);
        let sb_w = l(6).max(5);
        let track_x = w - pad_x - sb_w;
        let track_y = pad_y + l(2);
        let track_h = (h - 2 * pad_y - l(4)).max(1);
        VScrollbar::from_counts(
            track_x,
            track_y,
            sb_w + pad_x,
            track_h,
            DROPDOWN_MAX_VISIBLE as i32,
            item_count as i32,
            scroll_top as i32,
            l(24),
            min_hit_w,
        )
    } else {
        let b1 = l(1);
        let sb_w = l(17);
        let track_x = w - b1 - sb_w;
        let track_y = b1;
        let track_h = (h - 2 * b1).max(1);
        VScrollbar::from_counts(
            track_x,
            track_y,
            sb_w,
            track_h,
            DROPDOWN_MAX_VISIBLE as i32,
            item_count as i32,
            scroll_top as i32,
            l(24),
            min_hit_w,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_dropdown(
    surf: &mut ShmSurface,
    engine: &mut TextEngine,
    items: &[String],
    scroll_top: usize,
    selected: Option<usize>,
    hovered: Option<usize>,
    sb_hot: bool,
    pal: &Palette,
    scale: f32,
) {
    let l = |v: i32| px(v, scale);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let need_sb = items.len() > DROPDOWN_MAX_VISIBLE;
    let (asc, desc, _) = engine.line_metrics(FONT_PX, scale, FontRole::UiRegular);
    let vis = items.len().min(DROPDOWN_MAX_VISIBLE);

    if pal.is_modern() {
        let tok = &pal.tok;
        surf.clear(tok.canvas);
        draw_card(surf, 0, 0, w, h, scale, tok);

        let pad_x = l(4);
        let pad_y = l(4);
        let row_h = l(26);
        let sb_w = if need_sb { l(6).max(5) } else { 0 };
        let sb_gap = if need_sb { l(4) } else { 0 };
        let content_w = (w - 2 * pad_x - sb_w - sb_gap).max(1);

        for slot in 0..vis {
            let idx = scroll_top + slot;
            let Some(item) = items.get(idx) else { break };
            let ry = pad_y + (slot as i32) * row_h;
            let is_sel = selected == Some(idx);
            let is_hov = hovered == Some(idx);
            let pill_h = (row_h - l(2)).max(1);
            let row_r = ModernTokens::radius_px(8, content_w, pill_h, scale);
            let (ink, role) = if is_sel {
                fill_rounded_rect(surf, pad_x, ry + l(1), content_w, pill_h, row_r, tok.accent);
                (tok.accent_ink, FontRole::UiBold)
            } else if is_hov {
                fill_rounded_rect(surf, pad_x, ry + l(1), content_w, pill_h, row_r, tok.hover);
                (tok.text, FontRole::UiRegular)
            } else {
                (tok.text, FontRole::UiRegular)
            };
            let base_y = ry + (row_h + asc - desc) / 2;
            surf.draw_text(
                engine,
                pad_x + l(8),
                base_y,
                pad_x + content_w - l(8),
                item,
                FONT_PX,
                scale,
                role,
                ink,
            );
        }

        if let Some(sb) = dropdown_scrollbar(w, h, items.len(), scroll_top, scale, pal.ui_style) {
            let sb_r = (sb_w / 2).max(1);
            fill_rounded_rect(
                surf,
                sb.track_x,
                sb.track_y,
                sb_w,
                sb.track_h,
                sb_r,
                mix_rgb(tok.card, tok.border, 0.45),
            );
            let handle_col = if sb_hot {
                mix_rgb(tok.border_strong, tok.text, 0.35)
            } else {
                tok.border_strong
            };
            fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb_w, sb.thumb_h, sb_r, handle_col);
        }
        return;
    }

    let b1 = l(1);
    let row_h = l(20);
    surf.fill_rect(0, 0, w, h, pal.list);
    surf.stroke_rect(0, 0, w, h, b1, pal.list_border);

    let sb_w = if need_sb { l(17) } else { 0 };
    let content_w = (w - 2 * b1 - sb_w).max(1);

    for slot in 0..vis {
        let idx = scroll_top + slot;
        let Some(item) = items.get(idx) else { break };
        let ry = b1 + (slot as i32) * row_h;
        let is_sel = selected == Some(idx);
        let is_hov = hovered == Some(idx);
        let ink = if is_sel {
            surf.fill_rect(b1, ry, content_w, row_h, pal.accent);
            pal.on_accent
        } else if is_hov {
            surf.fill_rect(b1, ry, content_w, row_h, pal.hover);
            pal.text
        } else {
            pal.text
        };
        let base_y = ry + (row_h + asc - desc) / 2;
        surf.draw_text(
            engine,
            b1 + l(4),
            base_y,
            b1 + content_w - l(4),
            item,
            FONT_PX,
            scale,
            FontRole::UiRegular,
            ink,
        );
    }

    if let Some(sb) = dropdown_scrollbar(w, h, items.len(), scroll_top, scale, pal.ui_style) {
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
        let handle_col = if sb_hot {
            mix_rgb(pal.scroll_handle, pal.text, 0.3)
        } else {
            pal.scroll_handle
        };
        surf.fill_rect(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, handle_col);
    }
}

pub fn dropdown_hit_row(
    y: i32,
    item_count: usize,
    scroll_top: usize,
    scale: f32,
    ui_style: UiStyle,
) -> Option<usize> {
    let (top, row_h) = if ui_style.is_modern() {
        (px(4, scale), px(26, scale))
    } else {
        (px(1, scale), px(20, scale))
    };
    if y < top {
        return None;
    }
    let slot = ((y - top) / row_h) as usize;
    let idx = scroll_top + slot;
    if slot < DROPDOWN_MAX_VISIBLE && idx < item_count {
        Some(idx)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Live Suggestions Popup
// ---------------------------------------------------------------------------

pub const SUGGEST_MAX_VISIBLE: usize = 6;

/// Key hint shown in the footer of the live suggestions dropdown.
pub const SUGGEST_HINT: &str = "Enter: Run \u{00b7} Ctrl+Enter: Admin \u{00b7} Tab: Complete";
const HINT_PX: f32 = 11.0;

/// Footer height (logical px) that carries `SUGGEST_HINT` under the rows.
fn suggest_footer_h(ui_style: UiStyle) -> i32 {
    if ui_style.is_modern() {
        22
    } else {
        18
    }
}

pub fn suggest_size_for_width(
    combo_w: i32,
    count: usize,
    scale: f32,
    ui_style: UiStyle,
) -> (u32, u32) {
    let rows = count.clamp(1, SUGGEST_MAX_VISIBLE) as i32;
    let foot = px(suggest_footer_h(ui_style), scale);
    let w = combo_w.max(1) as u32;
    if ui_style.is_modern() {
        let h = (rows * px(26, scale) + 2 * px(4, scale) + foot).max(1) as u32;
        (w, h)
    } else {
        let h = (rows * px(22, scale) + px(4, scale) + foot).max(1) as u32;
        (w, h)
    }
}

#[cfg(test)]
pub fn suggest_size(count: usize, scale: f32, ui_style: UiStyle) -> (u32, u32) {
    let w = if ui_style.is_modern() {
        px(315, scale)
    } else {
        px(332, scale)
    };
    suggest_size_for_width(w, count, scale, ui_style)
}

/// Subtle one-line key hint along the bottom of the suggestions dropdown.
#[allow(clippy::too_many_arguments)]
fn draw_suggest_hint(
    surf: &mut ShmSurface,
    engine: &mut TextEngine,
    w: i32,
    h: i32,
    inset: i32,
    line: Rgb,
    ink: Rgb,
    scale: f32,
    ui_style: UiStyle,
) {
    let l = |v: i32| px(v, scale);
    let foot_h = l(suggest_footer_h(ui_style));
    let top = h - inset - foot_h;
    if top <= 0 {
        return;
    }
    surf.fill_rect(inset + l(6), top, (w - 2 * inset - l(12)).max(1), l(1).max(1), line);
    let (asc, desc, _) = engine.line_metrics(HINT_PX, scale, FontRole::UiRegular);
    let base_y = top + (foot_h + asc - desc) / 2;
    surf.draw_text(
        engine,
        inset + l(10),
        base_y,
        w - inset - l(6),
        i18n::tr(SUGGEST_HINT),
        HINT_PX,
        scale,
        FontRole::UiRegular,
        ink,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn render_suggest(
    surf: &mut ShmSurface,
    engine: &mut TextEngine,
    sugs: &[Suggestion],
    selected: Option<usize>,
    hovered: Option<usize>,
    pal: &Palette,
    scale: f32,
) {
    let l = |v: i32| px(v, scale);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let (asc, desc, _) = engine.line_metrics(FONT_PX, scale, FontRole::UiRegular);

    if pal.is_modern() {
        let tok = &pal.tok;
        surf.clear(tok.canvas);
        draw_card(surf, 0, 0, w, h, scale, tok);

        let pad_x = l(4);
        let pad_y = l(4);
        let row_h = l(26);
        let content_w = (w - 2 * pad_x).max(1);

        for (idx, sug) in sugs.iter().take(SUGGEST_MAX_VISIBLE).enumerate() {
            let ry = pad_y + (idx as i32) * row_h;
            let is_sel = selected == Some(idx);
            let is_hov = hovered == Some(idx);
            let pill_h = (row_h - l(2)).max(1);
            let row_r = ModernTokens::radius_px(8, content_w, pill_h, scale);
            let (ink, det_ink, role) = if is_sel {
                fill_rounded_rect(surf, pad_x, ry + l(1), content_w, pill_h, row_r, tok.accent);
                (
                    tok.accent_ink,
                    mix_rgb(tok.accent_ink, tok.accent, 0.25),
                    FontRole::UiBold,
                )
            } else if is_hov {
                fill_rounded_rect(surf, pad_x, ry + l(1), content_w, pill_h, row_r, tok.hover);
                (tok.text, tok.muted, FontRole::UiRegular)
            } else {
                (tok.text, tok.muted, FontRole::UiRegular)
            };
            let base_y = ry + (row_h + asc - desc) / 2;
            let tx = pad_x + l(8);
            let max_x = pad_x + content_w - l(8);
            surf.draw_text(
                engine,
                tx,
                base_y,
                max_x,
                &sug.label,
                FONT_PX,
                scale,
                role,
                ink,
            );
            if !sug.detail.is_empty() && !sug.detail.eq_ignore_ascii_case(&sug.label) {
                let lw = engine.measure_width(&sug.label, FONT_PX, scale, role);
                let det_x = tx + lw;
                if det_x + l(12) < max_x {
                    let det_tr = i18n::tr_dyn(&sug.detail);
                    let suffix = format!("  \u{2014}  {det_tr}");
                    surf.draw_text(
                        engine,
                        det_x,
                        base_y,
                        max_x,
                        &suffix,
                        FONT_PX,
                        scale,
                        FontRole::UiRegular,
                        det_ink,
                    );
                }
            }
        }
        draw_suggest_hint(surf, engine, w, h, l(4), tok.border, tok.muted, scale, pal.ui_style);
        return;
    }

    let b1 = l(1);
    let row_h = l(22);
    surf.fill_rect(0, 0, w, h, pal.list);
    surf.stroke_rect(0, 0, w, h, b1, pal.list_border);

    let content_w = (w - 2 * b1).max(1);

    for (idx, sug) in sugs.iter().take(SUGGEST_MAX_VISIBLE).enumerate() {
        let ry = b1 + l(1) + (idx as i32) * row_h;
        let is_sel = selected == Some(idx);
        let is_hov = hovered == Some(idx);
        let ink = if is_sel {
            surf.fill_rect(b1, ry, content_w, row_h, pal.accent);
            pal.on_accent
        } else if is_hov {
            surf.fill_rect(b1, ry, content_w, row_h, pal.hover);
            pal.text
        } else {
            pal.text
        };
        let label = if !sug.detail.is_empty() && !sug.detail.eq_ignore_ascii_case(&sug.label) {
            let det_tr = i18n::tr_dyn(&sug.detail);
            format!("{}  —  {det_tr}", sug.label)
        } else {
            sug.label.clone()
        };
        let base_y = ry + (row_h + asc - desc) / 2;
        surf.draw_text(
            engine,
            b1 + l(4),
            base_y,
            b1 + content_w - l(4),
            &label,
            FONT_PX,
            scale,
            FontRole::UiRegular,
            ink,
        );
    }
    draw_suggest_hint(surf, engine, w, h, b1, pal.list_border, pal.text_disabled, scale, pal.ui_style);
}

pub fn suggest_hit_row(y: i32, count: usize, scale: f32, ui_style: UiStyle) -> Option<usize> {
    let (top, row_h) = if ui_style.is_modern() {
        (px(4, scale), px(26, scale))
    } else {
        (px(2, scale), px(22, scale))
    };
    if y < top {
        return None;
    }
    let idx = ((y - top) / row_h) as usize;
    if idx < count.min(SUGGEST_MAX_VISIBLE) {
        Some(idx)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Modal Error Box ("'xyz' was not found")
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorHit {
    Ok,
    Search,
    Suggest(usize),
}

pub struct ErrorLayout {
    pub width: u32,
    pub height: u32,
    pub strip_y: i32,
    pub msg_lines: Vec<String>,
    pub msg_y: i32,
    pub line_step: i32,
    pub sug_hdr_y: Option<i32>,
    pub sug_rects: Vec<RectI>,
    pub search_rect: Option<RectI>,
    pub ok_rect: RectI,
}

impl ErrorLayout {
    pub fn compute(
        engine: &mut TextEngine,
        message: &str,
        sugs: &[Suggestion],
        show_search: bool,
        scale: f32,
        ui_style: UiStyle,
    ) -> Self {
        let l = |v: i32| px(v, scale);
        let modern = ui_style.is_modern();
        let text_w = l(330);
        let (asc, desc, lh) = engine.line_metrics(FONT_PX, scale, FontRole::UiRegular);
        let line_step = (lh + l(1)).max(asc + desc + l(2));
        let msg_tr = i18n::tr_dyn(message);
        let msg_lines = wrap_text(engine, &msg_tr, text_w, FONT_PX, scale, FontRole::UiRegular);
        let text_h = (msg_lines.len() as i32) * line_step;
        let msg_y = if text_h < l(32) {
            l(26) + (l(32) - text_h) / 2
        } else {
            l(26)
        };
        let mut body = (l(26) + l(32)).max(msg_y + text_h);
        let mut sug_hdr_y = None;
        let mut sug_rects = Vec::new();
        let count = sugs.len().min(3);
        let sug_h = if modern { l(28) } else { l(25) };
        let sug_step = if modern { l(34) } else { l(29) };
        if count > 0 {
            body += l(14);
            sug_hdr_y = Some(body);
            body += l(24);
            for _ in 0..count {
                sug_rects.push(RectI {
                    x: l(70),
                    y: body,
                    w: text_w,
                    h: sug_h,
                });
                body += sug_step;
            }
            body += l(14);
        } else {
            body += l(26);
        }

        let w = l(70) + text_w + l(25);
        let strip_h = if modern { l(48) } else { l(42) };
        let btn_h = if modern { l(28) } else { l(23) };
        let margin_x = if modern { l(10) } else { l(11) };
        let btn_pad = l(16);
        let search_w = (if modern { l(146) } else { l(138) })
            .max(engine.measure_width(i18n::tr("Search NFUA OS"), FONT_PX, scale, FontRole::UiRegular) + btn_pad);
        let ok_w = (if modern { l(80) } else { l(75) })
            .max(engine.measure_width(i18n::tr("OK"), FONT_PX, scale, FontRole::UiRegular) + btn_pad);
        let search_rect = show_search.then(|| RectI {
            x: margin_x,
            y: body + l(10),
            w: search_w,
            h: btn_h,
        });
        let ok_rect = RectI {
            x: w - margin_x - ok_w,
            y: body + l(10),
            w: ok_w,
            h: btn_h,
        };
        Self {
            width: w as u32,
            height: (body + strip_h) as u32,
            strip_y: body,
            msg_lines,
            msg_y,
            line_step,
            sug_hdr_y,
            sug_rects,
            search_rect,
            ok_rect,
        }
    }

    pub fn hit_test(&self, x: i32, y: i32) -> Option<ErrorHit> {
        if self.ok_rect.contains(x, y) {
            return Some(ErrorHit::Ok);
        }
        if let Some(sr) = self.search_rect {
            if sr.contains(x, y) {
                return Some(ErrorHit::Search);
            }
        }
        for (i, r) in self.sug_rects.iter().enumerate() {
            if r.contains(x, y) {
                return Some(ErrorHit::Suggest(i));
            }
        }
        None
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_error_box(
    surf: &mut ShmSurface,
    engine: &mut TextEngine,
    layout: &ErrorLayout,
    error_icon: &IconPixmap,
    sugs: &[Suggestion],
    hover: Option<ErrorHit>,
    pressed: Option<ErrorHit>,
    focus: ErrorHit,
    pal: &Palette,
    scale: f32,
) {
    let l = |v: i32| px(v, scale);
    let b1 = l(1);
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let modern = pal.is_modern();
    let tok = &pal.tok;
    let (asc, desc, _) = engine.line_metrics(FONT_PX, scale, FontRole::UiRegular);

    if modern {
        surf.clear(modern_outer_matte(tok));
        let cont_x = l(2);
        let cont_y = l(2);
        let cont_w = (w - l(4)).max(1);
        let cont_h = (h - l(4)).max(1);
        let r_win = ModernTokens::radius_px(tok.r_window, cont_w, cont_h, scale);
        fill_rounded_rect(surf, cont_x, cont_y, cont_w, cont_h, r_win, tok.canvas);
        stroke_rounded_rect(surf, cont_x, cont_y, cont_w, cont_h, r_win, b1, tok.border);

        let card_h = (layout.strip_y - l(10)).max(l(44));
        draw_card(surf, l(10), l(9), (w - l(20)).max(1), card_h, scale, tok);
    } else {
        surf.fill_rect(0, 0, w, layout.strip_y, pal.body);
        surf.fill_rect(0, layout.strip_y, w, b1, pal.strip_line);
        surf.fill_rect(
            0,
            layout.strip_y + b1,
            w,
            h - layout.strip_y - b1,
            pal.strip,
        );
    }

    surf.blit_icon(l(25), l(26), error_icon);

    let text_col = if modern { tok.text } else { pal.text };
    for (i, ln) in layout.msg_lines.iter().enumerate() {
        let base_y = layout.msg_y + asc + (i as i32) * layout.line_step;
        surf.draw_text(
            engine,
            l(70),
            base_y,
            w - l(20),
            ln,
            FONT_PX,
            scale,
            FontRole::UiRegular,
            text_col,
        );
    }

    if let Some(hy) = layout.sug_hdr_y {
        surf.draw_text(
            engine,
            l(70),
            hy + asc,
            w - l(20),
            i18n::tr("Did you mean\u{2026}?"),
            FONT_PX,
            scale,
            FontRole::UiRegular,
            if modern { tok.muted } else { pal.text },
        );
        for (i, r) in layout.sug_rects.iter().enumerate() {
            let Some(sug) = sugs.get(i) else { break };
            let is_hov = hover == Some(ErrorHit::Suggest(i));
            let is_prs = pressed == Some(ErrorHit::Suggest(i));
            let is_foc = focus == ErrorHit::Suggest(i);
            if modern {
                let bg = if is_prs {
                    mix_rgb(tok.card2, tok.accent, 0.22)
                } else if is_hov {
                    tok.hover
                } else {
                    tok.card2
                };
                let (bw, bdr) = if is_prs || is_foc {
                    (focus_border_px(scale), tok.accent)
                } else if is_hov {
                    (b1, mix_rgb(tok.border_strong, tok.accent, 0.45))
                } else {
                    (b1, tok.border_strong)
                };
                let rr = ModernTokens::radius_px(tok.r_input, r.w, r.h, scale);
                fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rr, bg);
                stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rr, bw, bdr);
            } else {
                let bg = if is_prs {
                    pal.pressed
                } else if is_hov {
                    pal.button_hover
                } else {
                    pal.button
                };
                let bdr = if is_foc {
                    pal.accent
                } else if is_hov {
                    pal.button_hover_line
                } else {
                    pal.button_border
                };
                surf.fill_rect(r.x, r.y, r.w, r.h, bg);
                surf.stroke_rect(r.x, r.y, r.w, r.h, if is_foc { b1.max(2) } else { b1 }, bdr);
            }
            let lbl = if !sug.detail.is_empty() && !sug.detail.eq_ignore_ascii_case(&sug.label) {
                let det_tr = i18n::tr_dyn(&sug.detail);
                format!("{}  ({det_tr})", sug.label)
            } else {
                sug.label.clone()
            };
            let base_y = r.y + (r.h + asc - desc) / 2;
            let pad_l = if modern { l(10) } else { l(8) };
            let pad_r = if modern { l(8) } else { l(6) };
            surf.draw_text(
                engine,
                r.x + pad_l,
                base_y,
                r.x + r.w - pad_r,
                &lbl,
                FONT_PX,
                scale,
                FontRole::UiRegular,
                text_col,
            );
        }
    }

    if let Some(sr) = layout.search_rect {
        draw_button(
            surf,
            engine,
            sr,
            i18n::tr("Search NFUA OS"),
            None,
            false,
            true,
            focus == ErrorHit::Search,
            focus == ErrorHit::Search,
            hover == Some(ErrorHit::Search),
            pressed == Some(ErrorHit::Search),
            pal,
            scale,
        );
    }
    draw_button(
        surf,
        engine,
        layout.ok_rect,
        i18n::tr("OK"),
        None,
        false,
        true,
        focus == ErrorHit::Ok,
        focus == ErrorHit::Ok,
        hover == Some(ErrorHit::Ok),
        pressed == Some(ErrorHit::Ok),
        pal,
        scale,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classic_and_modern_layouts_and_hit_testing() {
        // Classic 200% coordinates must stay pixel-exact for existing tests.
        let cl = MainLayout::compute(2.0, UiStyle::Classic);
        assert_eq!((cl.combo.x, cl.combo.y, cl.combo.w, cl.combo.h), (108, 118, 664, 46));
        assert_eq!(cl.hit_test(754, 141), Some(MainHit::ComboArrow));
        assert_eq!(cl.hit_test(200, 141), Some(MainHit::ComboText));
        assert_eq!(cl.hit_test(350, 230), Some(MainHit::Ok));
        assert_eq!(cl.hit_test(520, 230), Some(MainHit::Cancel));
        assert_eq!(cl.hit_test(680, 230), Some(MainHit::Browse));
        assert_eq!(dropdown_size(4, 2.0, UiStyle::Classic), (664, 164));
        assert_eq!(dropdown_hit_row(102, 4, 0, 2.0, UiStyle::Classic), Some(2));

        // Modern 200% layout stays inside 794x282 with rounded input + pill buttons.
        let ml = MainLayout::compute(2.0, UiStyle::Modern);
        assert_eq!(ml.combo.w, 630);
        assert_eq!(ml.combo.h, 56);
        assert_eq!(
            ml.hit_test(ml.combo_arrow.x + 10, ml.combo_arrow.y + 10),
            Some(MainHit::ComboArrow)
        );
        assert_eq!(
            ml.hit_test(ml.combo_text.x + 10, ml.combo_text.y + 10),
            Some(MainHit::ComboText)
        );
        assert_eq!(ml.hit_test(ml.ok.x + 10, ml.ok.y + 10), Some(MainHit::Ok));
        assert_eq!(
            ml.hit_test(ml.cancel.x + 10, ml.cancel.y + 10),
            Some(MainHit::Cancel)
        );
        assert_eq!(
            ml.hit_test(ml.browse.x + 10, ml.browse.y + 10),
            Some(MainHit::Browse)
        );
        assert!(ml.browse.x + ml.browse.w <= px(LOGICAL_W, 2.0));
        assert!(ml.browse.y + ml.browse.h <= px(LOGICAL_H, 2.0));

        // Modern dropdown & suggest dimensions & hit-testing match combo width.
        assert_eq!(dropdown_size(4, 2.0, UiStyle::Modern), (630, 224));
        assert_eq!(dropdown_hit_row(8 + 2 * 52 + 10, 4, 0, 2.0, UiStyle::Modern), Some(2));
        assert_eq!(suggest_size(3, 2.0, UiStyle::Modern), (630, 172 + 44));
        assert_eq!(suggest_hit_row(8 + 52 + 10, 3, 2.0, UiStyle::Modern), Some(1));
    }

    #[test]
    fn test_uk_i18n_translations_and_locale_layout() {
        assert_eq!(i18n::tr_locale("uk", "Run"), "Виконати");
        assert_eq!(
            i18n::tr_locale("uk", DESCRIPTION),
            "Введіть назву програми, теки, документа або вебадресу, і вона відкриється."
        );
        assert_eq!(i18n::tr_locale("uk", "Open:"), "Відкрити:");
        assert_eq!(i18n::tr_locale("uk", "Browse..."), "Огляд...");
        assert_eq!(i18n::tr_locale("uk", "OK"), "Гаразд");
        assert_eq!(i18n::tr_locale("uk", "Cancel"), "Скасувати");
        assert_eq!(i18n::tr_locale("uk", "Did you mean\u{2026}?"), "Можливо, ви мали на увазі…?");
        assert_eq!(i18n::tr_locale("uk", "Search NFUA OS"), "Пошук у NFUA OS");
        assert_eq!(
            i18n::tr_locale("uk", SUGGEST_HINT),
            "Enter: Виконати · Ctrl+Enter: Адмін · Tab: Доповнити"
        );
        assert_eq!(i18n::tr_locale("uk", "Recent"), "Нещодавні");

        // Verify TextEngine fits UK description and widens combo left edge cleanly for "Відкрити:".
        struct LocaleGuard(String);
        impl Drop for LocaleGuard {
            fn drop(&mut self) {
                let _ = i18n::set_active_locale(&self.0);
            }
        }
        let prev = i18n::active_locale();
        i18n::set_active_locale("uk").expect("set_active_locale uk");
        let _lg = LocaleGuard(prev);

        let mut te = TextEngine::new(None).expect("TextEngine");
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for scale in [1.0f32, 2.0f32] {
                let lay = MainLayout::compute_for_engine(&mut te, scale, style);
                let open_x = if style.is_modern() {
                    px(20, scale)
                } else {
                    px(11, scale)
                };
                let open_w = te.measure_width(i18n::tr("Open:"), FONT_PX, scale, FontRole::UiRegular);
                assert!(
                    open_x + open_w <= lay.combo.x - px(2, scale),
                    "Open: label overlaps combo in {style:?}@{scale}: {} > {}",
                    open_x + open_w,
                    lay.combo.x
                );
                assert!(lay.ok.x + lay.ok.w <= lay.cancel.x);
                assert!(lay.cancel.x + lay.cancel.w <= lay.browse.x);
                assert!(lay.browse.x + lay.browse.w <= px(LOGICAL_W, scale));

                for (lbl, rect) in [
                    (i18n::tr("OK"), lay.ok),
                    (i18n::tr("Cancel"), lay.cancel),
                    (i18n::tr("Browse..."), lay.browse),
                ] {
                    let lw = te.measure_width(lbl, FONT_PX, scale, FontRole::UiRegular);
                    assert!(
                        lw + px(8, scale) <= rect.w,
                        "Button '{lbl}' ({lw}px) does not fit in {}px ({style:?}@{scale})",
                        rect.w
                    );
                }

                let desc_w = if style.is_modern() {
                    px(315, scale)
                } else {
                    px(332, scale)
                };
                let mut desc_lines = wrap_text(&mut te, i18n::tr(DESCRIPTION), desc_w, FONT_PX, scale, FontRole::UiRegular);
                if desc_lines.len() > 2 {
                    desc_lines = wrap_text(&mut te, i18n::tr(DESCRIPTION), desc_w, 11.0, scale, FontRole::UiRegular);
                }
                assert!(
                    desc_lines.len() <= 2,
                    "UK DESCRIPTION wrapped to {} lines ({style:?}@{scale}): {desc_lines:?}",
                    desc_lines.len()
                );
            }
        }
    }
}
