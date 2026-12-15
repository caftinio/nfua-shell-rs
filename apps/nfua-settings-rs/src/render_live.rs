//! Live system-backed custom widgets for `nfua-settings-rs`.
//!
//! Renders real-time interactive controls and telemetry cards for Mouse, Update Auto,
//! Display Brightness, GPU Tuning (NVIDIA / AMD / Intel), CPU clocks, Sound (pactl), Visual Effects & Accessibility
//! (live xfconf), AutoPlay, Battery, Laptop, Performance (Mitigations + Memory/ZRAM), Accounts,
//! Time & Language, Default Apps, Network Status, Gaming Live Status, Touchpad, and Bluetooth.

use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;
use nfua_common_rs::xcursor::CursorKind;

use crate::assets::{draw_radio_circle, draw_toggle_switch, fill_round_rect, stroke_round_rect};
use crate::backends;
use crate::catalog::CustomKind;
use crate::render::{
    blend_rgb, darken_rgb, draw_flat_btn, draw_live_toggle_block, draw_styled_btn,
    draw_styled_card, draw_styled_combo, draw_wrapped_dim, sc, wrap_lines, AdvTheme, HitRect,
    Palette, RenderView, SliderTrack,
};
use crate::sys_backends;

#[allow(clippy::too_many_arguments)]
fn draw_live_slider_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    sliders: &mut Vec<SliderTrack>,
    pal: &Palette,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    key: &str,
    label: &str,
    val: i64,
    min: i64,
    max: i64,
    step: i64,
    val_label: &str,
    desc: &str,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    y += s(8);
    let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
    if vis(y, llh) {
        surf.draw_text(text, x, y + la, x + w, label, 15.0, scale, FontRole::UiRegular, pal.text);
    }
    y += llh + s(8);

    let max = max.max(min);
    let clamped = val.clamp(min, max);
    let tw = s(300).min(w - s(110)).max(s(140));
    let th = s(24);
    if vis(y, th) {
        let frac = if max > min {
            ((clamped - min) as f32 / (max - min) as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let cy = y + th / 2;
        let fill_w = ((tw as f32) * frac).round() as i32;
        surf.fill_rect(x, cy - s(1).max(1), tw, s(2).max(2), pal.groove);
        surf.fill_rect(x, cy - s(1).max(1), fill_w, s(2).max(2), pal.accent);
        let kx = x + fill_w;
        fill_round_rect(surf, kx - s(4), cy - s(11), s(8), s(22), s(4) as f32, pal.accent, 255);
        let (va, _, vlh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x + tw + s(14),
            y + (th - vlh) / 2 + va,
            x + w,
            val_label,
            13.5,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        hits.push(HitRect {
            id: format!("slider:{key}"),
            x: x - s(6),
            y,
            w: tw + s(12),
            h: th,
            cursor: CursorKind::Pointer,
        });
        sliders.push(SliderTrack {
            key: key.to_string(),
            x,
            w: tw,
            min,
            max,
            step,
        });
    }
    y += th + s(6);
    if !desc.is_empty() {
        y = draw_wrapped_dim(surf, text, x, y, w, ph, desc, 13.0, pal.dim, scale);
    }
    y + s(8)
}

#[allow(clippy::too_many_arguments)]
fn draw_live_combo_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    at: &AdvTheme,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    choice_key: &str,
    label: &str,
    current_label: &str,
    desc: &str,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    y += s(8);
    let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
    if vis(y, llh) {
        surf.draw_text(text, x, y + la, x + w, label, 15.0, scale, FontRole::UiRegular, pal.text);
    }
    y += llh + s(6);
    let cw = s(340).min(w);
    let ch = s(32);
    let hid = format!("choice:{choice_key}");
    if vis(y, ch) {
        draw_styled_combo(
            surf,
            text,
            at,
            x,
            y,
            cw,
            ch,
            current_label,
            view.hover_id == Some(hid.as_str()),
            scale,
        );
        hits.push(HitRect {
            id: hid,
            x,
            y,
            w: cw,
            h: ch,
            cursor: CursorKind::Pointer,
        });
    }
    y += ch + s(6);
    if !desc.is_empty() {
        y = draw_wrapped_dim(surf, text, x, y, w, ph, desc, 13.0, pal.dim, scale);
    }
    y + s(6)
}

/// The numbered active layouts (↑ / ↓ / × per row, all on release) and the searchable Add picker.
#[allow(clippy::too_many_arguments)]
fn draw_layout_list(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    at: &AdvTheme,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    pairs: &[sys_backends::LayoutPair],
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    let loc = crate::l10n::view_locale(view.active_locale);
    y += s(8);
    let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
    if vis(y, llh) {
        surf.draw_text(
            text,
            x,
            y + la,
            x + w,
            crate::l10n::tr_for(loc, "Active keyboard layouts"),
            15.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    y += llh + s(4);
    y = draw_wrapped_dim(
        surf,
        text,
        x,
        y,
        w,
        ph,
        crate::l10n::tr_for(
            loc,
            "Up to 4 layouts. The first one is the default; the switch key goes through them in this order. Every change applies at once and is kept for every sign-in (~/.config/nfua/session/keyboard.json).",
        ),
        13.0,
        pal.dim,
        scale,
    );
    y += s(6);

    let n = pairs.len();
    let cw = s(560).min(w);
    let row_h = s(40);
    let card_h = (n.max(1) as i32) * row_h + s(2);
    if vis(y, card_h) {
        draw_styled_card(surf, at, x, y, cw, card_h, at.card_bg, at.border);
    }
    let (ra, _, rlh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
    let (bw, bh, gap) = (s(30), s(28), s(6));
    let btn_x0 = x + cw - s(10) - 3 * bw - 2 * gap;
    if n == 0 && vis(y, row_h) {
        let empty_el = text.elide_right(
            crate::l10n::tr_for(loc, "No layouts reported by the X server"),
            (cw - s(28)).max(s(60)),
            14.0,
            scale,
            FontRole::UiRegular,
        );
        surf.draw_text(text, x + s(14), y + s(1) + (row_h - rlh) / 2 + ra, x + cw - s(14), &empty_el, 14.0, scale, FontRole::UiRegular, at.dim);
    }
    for (i, pair) in pairs.iter().enumerate() {
        let ry = y + s(1) + (i as i32) * row_h;
        if !vis(ry, row_h) {
            continue;
        }
        let row_bg = if i % 2 == 1 { at.card_alt } else { at.card_bg };
        if i % 2 == 1 {
            surf.fill_rect(x + 1, ry, cw - 2, row_h, row_bg);
        }
        let ink = theme::ensure_visible_on_bg(at.text, row_bg, 4.5);
        let code_badge = pair.0.to_ascii_uppercase();
        let (ba, _, blh) = text.line_metrics(11.5, scale, FontRole::Mono);
        let btw = text.measure_width(&code_badge, 11.5, scale, FontRole::Mono);
        let badge_w = (btw + s(12)).max(s(36));
        let badge_h = s(22);
        let badge_x = x + s(12);
        let badge_y = ry + (row_h - badge_h) / 2;
        let badge_tone = if i == 0 { at.accent } else { at.dim };
        let badge_bg = blend_rgb(badge_tone, row_bg, if at.light { 0.16 } else { 0.22 });
        let badge_ink = theme::ensure_visible_on_bg(badge_tone, badge_bg, 4.5);
        let br = if at.modern { s(6) as f32 } else { 0.0 };
        if br > 0.0 {
            fill_round_rect(surf, badge_x, badge_y, badge_w, badge_h, br, badge_bg, 255);
        } else {
            surf.fill_rect(badge_x, badge_y, badge_w, badge_h, badge_bg);
        }
        surf.draw_text(
            text,
            badge_x + (badge_w - btw) / 2,
            badge_y + (badge_h - blh) / 2 + ba,
            badge_x + badge_w - s(2),
            &code_badge,
            11.5,
            scale,
            FontRole::Mono,
            badge_ink,
        );
        let label = crate::l10n::tr_xkb_layout_row(i, pair, loc);
        let text_x = badge_x + badge_w + s(10);
        let mut tx_max = btn_x0 - s(10);
        if i == 0 {
            let tag = crate::l10n::tr_for(loc, "Default");
            let tw = text.measure_width(tag, 12.0, scale, FontRole::UiRegular);
            let (ta, _, tlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let tag_x = btn_x0 - s(12) - tw;
            let dim = theme::ensure_visible_on_bg(at.dim, row_bg, 3.5);
            surf.draw_text(text, tag_x, ry + (row_h - tlh) / 2 + ta, btn_x0, tag, 12.0, scale, FontRole::UiRegular, dim);
            tx_max = tag_x - s(10);
        }
        let el = text.elide_right(&label, (tx_max - text_x).max(s(40)), 14.0, scale, FontRole::UiRegular);
        surf.draw_text(text, text_x, ry + (row_h - rlh) / 2 + ra, tx_max, &el, 14.0, scale, FontRole::UiRegular, ink);
        let by = ry + (row_h - bh) / 2;
        let btns = [
            (format!("live:kbl_up:{i}"), "\u{2191}", i > 0),
            (format!("live:kbl_down:{i}"), "\u{2193}", i + 1 < n),
            (format!("live:kbl_rm:{i}"), "\u{00d7}", n > 1),
        ];
        for (k, (id, glyph, enabled)) in btns.iter().enumerate() {
            let bx = btn_x0 + (k as i32) * (bw + gap);
            draw_styled_btn(surf, text, hits, at, id, glyph, bx, by, bw, bh, false, *enabled, view.hover_id, scale);
        }
    }
    y += card_h + s(10);

    let full = n >= sys_backends::MAX_XKB_GROUPS;
    let combo_w = s(340).min(w);
    let ch = s(32);
    let add_lbl = crate::l10n::tr_for(loc, "+ Add layout…");
    if vis(y, ch) {
        if full {
            draw_styled_btn(surf, text, hits, at, "choice:live_xkb_add", add_lbl, x, y, combo_w, ch, false, false, view.hover_id, scale);
        } else {
            let hid = "choice:live_xkb_add";
            draw_styled_combo(surf, text, at, x, y, combo_w, ch, add_lbl, view.hover_id == Some(hid), scale);
            hits.push(HitRect { id: hid.into(), x, y, w: combo_w, h: ch, cursor: CursorKind::Pointer });
        }
    }
    y += ch + s(6);
    let hint = crate::l10n::tr_for(
        loc,
        if full {
            "X11 keeps at most 4 layouts at once: remove one to add another."
        } else {
            "Search by language or code, for example: ger or de, pol or pl, sp or es."
        },
    );
    y = draw_wrapped_dim(surf, text, x, y, w, ph, hint, 13.0, pal.dim, scale);
    y + s(6)
}

/// Active XKB layout list + quick preset selector + layout-switch shortcut selector, shared
/// cleanly between the standalone Keyboard Layouts page and the unified Language settings page.
#[allow(clippy::too_many_arguments)]
fn draw_xkb_controls(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    at: &AdvTheme,
    view: &RenderView<'_>,
    dt: &sys_backends::TimeLangState,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    include_xkb_kv: bool,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let loc = crate::l10n::view_locale(view.active_locale);
    let pairs = sys_backends::active_layout_pairs(&dt.xkb_layout, &dt.xkb_variant);
    y = draw_layout_list(surf, text, hits, pal, at, view, x, y, w, ph, &pairs, scale);
    let layout_lbl = crate::l10n::tr_xkb_layouts_preset_label(loc, &dt.xkb_layout);
    y = draw_live_combo_row(
        surf,
        text,
        hits,
        pal,
        at,
        view,
        x,
        y,
        w,
        ph,
        "live_xkb_layouts",
        crate::l10n::tr_for(loc, "Quick presets"),
        &layout_lbl,
        crate::l10n::tr_for(loc, "Replaces the whole list with a ready-made set."),
        scale,
    );
    let sw_raw = sys_backends::switch_label(&dt.xkb_switch);
    let sw_lbl = crate::l10n::tr_xkb_switch_label(loc, &sw_raw);
    y = draw_live_combo_row(
        surf,
        text,
        hits,
        pal,
        at,
        view,
        x,
        y,
        w,
        ph,
        "live_xkb_switch",
        crate::l10n::tr_for(loc, "Switch input language shortcut"),
        &sw_lbl,
        crate::l10n::tr_for(
            loc,
            "Recommended: Ctrl + Shift on release never breaks Ctrl+Shift+<key> shortcuts of apps.",
        ),
        scale,
    );
    if include_xkb_kv {
        let rows = vec![
            (crate::l10n::tr_for(loc, "Current XKB layout"), dt.xkb_layout.clone()),
            (
                crate::l10n::tr_for(loc, "Variants"),
                if dt.xkb_variant.is_empty() {
                    crate::l10n::tr_for(loc, "Default").into()
                } else {
                    dt.xkb_variant.clone()
                },
            ),
            (
                crate::l10n::tr_for(loc, "XKB options"),
                if dt.xkb_options.is_empty() {
                    crate::l10n::tr_for(loc, "None").into()
                } else {
                    dt.xkb_options.clone()
                },
            ),
            (
                crate::l10n::tr_for(loc, "Keyboard model"),
                if dt.xkb_model.is_empty() { "pc105".into() } else { dt.xkb_model.clone() },
            ),
        ];
        y = draw_kv_card(surf, text, at, x, y + s(4), w, ph, &rows, scale);
    }
    y
}

#[allow(clippy::too_many_arguments)]
fn draw_section_heading(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    title: &str,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    y += s(8);
    if vis(y, 2) {
        surf.fill_rect(x, y, w, 1, pal.popup_border);
    }
    y += s(14);
    let (a, _, lh) = text.line_metrics(18.0, scale, FontRole::UiRegular);
    if vis(y, lh) {
        let el = text.elide_right(title, w, 18.0, scale, FontRole::UiRegular);
        surf.draw_text(text, x, y + a, x + w, &el, 18.0, scale, FontRole::UiRegular, pal.text);
    }
    y + lh + s(4)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_kv_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    at: &AdvTheme,
    x: i32,
    y: i32,
    w: i32,
    ph: i32,
    rows: &[(&str, String)],
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    if rows.is_empty() {
        return y;
    }
    let label_w = s(216).min(w / 2);
    let val_x = x + s(16) + label_w;
    let val_w = (w - label_w - s(32)).max(s(100));
    let (ra, _, rlh) = text.line_metrics(13.0, scale, FontRole::UiRegular);
    let v_step = rlh + s(2);

    let mut wrapped_rows: Vec<(&str, Vec<String>, i32)> = Vec::with_capacity(rows.len());
    let mut card_h = s(12);
    for (lbl, val) in rows {
        let mut lines = wrap_lines(text, val, val_w, 13.0, scale, FontRole::UiRegular, 3);
        if lines.is_empty() {
            lines.push("—".into());
        }
        let rh = ((lines.len() as i32) * v_step - s(2) + s(10)).max(s(26));
        card_h += rh;
        wrapped_rows.push((*lbl, lines, rh));
    }

    if vis(y, card_h) {
        draw_styled_card(surf, at, x, y, w, card_h, at.card_bg, at.border);
        let mut ry = y + s(6);
        for (idx, (lbl, lines, rh)) in wrapped_rows.iter().enumerate() {
            let row_bg = if idx % 2 == 1 { at.card_alt } else { at.card_bg };
            if idx % 2 == 1 && ry + rh > 0 && ry < ph {
                surf.fill_rect(x + 1, ry, w - 2, *rh, row_bg);
            }
            if ry + rh > 0 && ry < ph {
                let l_col = theme::ensure_visible_on_bg(at.dim, row_bg, 3.5);
                let v_col = theme::ensure_visible_on_bg(at.text, row_bg, 4.5);
                let lel = text.elide_right(lbl, label_w - s(10), 13.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    x + s(14),
                    ry + s(5) + ra,
                    val_x - s(8),
                    &lel,
                    13.0,
                    scale,
                    FontRole::UiRegular,
                    l_col,
                );
                let mut ly = ry + s(5);
                for ln in lines {
                    let vel = text.elide_right(ln, val_w, 13.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        val_x,
                        ly + ra,
                        x + w - s(14),
                        &vel,
                        13.0,
                        scale,
                        FontRole::UiRegular,
                        v_col,
                    );
                    ly += v_step;
                }
            }
            ry += *rh;
        }
    }
    y + card_h + s(12)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_loading_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    at: &AdvTheme,
    x: i32,
    y: i32,
    w: i32,
    ph: i32,
    msg: &str,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let ch = s(46);
    if y + ch > 0 && y < ph {
        draw_styled_card(surf, at, x, y, w, ch, at.card_bg, at.border);
        let (a, _, lh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
        let col = theme::ensure_visible_on_bg(at.dim, at.card_bg, 3.5);
        surf.draw_text(
            text,
            x + s(14),
            y + (ch - lh) / 2 + a,
            x + w - s(14),
            msg,
            13.5,
            scale,
            FontRole::UiRegular,
            col,
        );
    }
    y + ch + s(10)
}

/// A bold sub-heading inside a live widget.
#[allow(clippy::too_many_arguments)]
fn draw_live_subhead(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    y: i32,
    w: i32,
    ph: i32,
    title: &str,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let y = y + s(12);
    let (a, _, lh) = text.line_metrics(16.0, scale, FontRole::UiBold);
    if y + lh > 0 && y < ph {
        surf.draw_text(text, x, y + a, x + w, title, 16.0, scale, FontRole::UiBold, pal.text);
    }
    y + lh + s(4)
}

/// One row of 1-click choice buttons; the active one is filled with the accent colour. Wraps when
/// the row is too narrow. `items` = `(hit id, label, active)`.
#[allow(clippy::too_many_arguments)]
fn draw_live_pill_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    at: &AdvTheme,
    view: &RenderView<'_>,
    x: i32,
    y: i32,
    w: i32,
    ph: i32,
    items: &[(String, String, bool)],
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let bh = s(32);
    let gap = s(8);
    let (mut cx, mut cy) = (x, y + s(6));
    for (id, label, active) in items {
        let bw = (text.measure_width(label, 13.5, scale, FontRole::UiRegular) + s(32)).max(s(84)).min(w);
        if cx > x && cx + bw > x + w {
            cx = x;
            cy += bh + gap;
        }
        if cy + bh > 0 && cy < ph {
            draw_styled_btn(surf, text, hits, at, id, label, cx, cy, bw, bh, *active, true, view.hover_id, scale);
        }
        cx += bw + gap;
    }
    cy + bh + s(8)
}

/// `[−] [value] [+]` nudge buttons around a read-only value box.
#[allow(clippy::too_many_arguments)]
fn draw_nudge_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    at: &AdvTheme,
    view: &RenderView<'_>,
    x: i32,
    y: i32,
    ph: i32,
    dec: (&str, &str),
    value: &str,
    inc: (&str, &str),
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let bh = s(30);
    if y + bh > 0 && y < ph {
        let bw = |t: &mut TextEngine, l: &str| (t.measure_width(l, 13.5, scale, FontRole::UiRegular) + s(24)).max(s(76));
        let mut cx = x;
        let dw = bw(text, dec.1);
        draw_styled_btn(surf, text, hits, at, dec.0, dec.1, cx, y, dw, bh, false, true, view.hover_id, scale);
        cx += dw + s(6);
        let box_w = (text.measure_width(value, 13.5, scale, FontRole::UiRegular) + s(24)).max(s(100));
        if at.modern {
            fill_round_rect(surf, cx, y, box_w, bh, at.r_input, at.field_bg, 255);
            crate::assets::stroke_round_rect(surf, cx, y, box_w, bh, at.r_input, 1.0, at.field_border);
        } else {
            surf.fill_rect(cx, y, box_w, bh, at.field_bg);
            surf.stroke_rect(cx, y, box_w, bh, 1, at.field_border);
        }
        let ink = theme::ensure_visible_on_bg(at.text, at.field_bg, 4.5);
        let (va, _, vlh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
        let tw = text.measure_width(value, 13.5, scale, FontRole::UiRegular);
        surf.draw_text(text, cx + (box_w - tw) / 2, y + (bh - vlh) / 2 + va, cx + box_w, value, 13.5, scale, FontRole::UiRegular, ink);
        cx += box_w + s(6);
        let iw = bw(text, inc.1);
        draw_styled_btn(surf, text, hits, at, inc.0, inc.1, cx, y, iw, bh, false, true, view.hover_id, scale);
    }
    y + bh + s(8)
}

/// A status line in a card with a coloured edge: green = done, red = error, accent = waiting.
#[allow(clippy::too_many_arguments)]
fn draw_status_banner(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    at: &AdvTheme,
    x: i32,
    y: i32,
    w: i32,
    ph: i32,
    msg: &str,
    edge: (u8, u8, u8),
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let lines = wrap_lines(text, msg, w - s(36), 13.0, scale, FontRole::UiRegular, 4);
    let (a, _, lh) = text.line_metrics(13.0, scale, FontRole::UiRegular);
    let h = (lines.len().max(1) as i32) * (lh + s(2)) + s(16);
    if y + h > 0 && y < ph {
        draw_styled_card(surf, at, x, y, w, h, at.card_bg, at.border);
        surf.fill_rect(x + 1, y + 1, s(4).max(3), h - 2, edge);
        let ink = theme::ensure_visible_on_bg(at.text, at.card_bg, 4.5);
        let mut ly = y + s(8);
        for ln in &lines {
            surf.draw_text(text, x + s(18), ly + a, x + w - s(12), ln, 13.0, scale, FontRole::UiRegular, ink);
            ly += lh + s(2);
        }
    }
    y + h + s(10)
}

/// Small non-clickable chips (the GPU Tuning header badges).
#[allow(clippy::too_many_arguments)]
fn draw_badge_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    at: &AdvTheme,
    x: i32,
    y: i32,
    w: i32,
    ph: i32,
    badges: &[(String, bool)],
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let bh = s(26);
    let gap = s(8);
    let (a, _, lh) = text.line_metrics(12.5, scale, FontRole::UiRegular);
    let (mut cx, mut cy) = (x, y + s(4));
    for (label, accent) in badges {
        let bw = (text.measure_width(label, 12.5, scale, FontRole::UiRegular) + s(24)).min(w);
        if cx > x && cx + bw > x + w {
            cx = x;
            cy += bh + gap;
        }
        if cy + bh > 0 && cy < ph {
            let edge = if *accent { at.accent } else { at.border };
            draw_styled_card(surf, at, cx, cy, bw, bh, at.card_alt, edge);
            let ink = theme::ensure_visible_on_bg(at.text, at.card_alt, 4.5);
            let lbl = text.elide_right(label, bw - s(20), 12.5, scale, FontRole::UiRegular);
            surf.draw_text(text, cx + s(12), cy + (bh - lh) / 2 + a, cx + bw - s(8), &lbl, 12.5, scale, FontRole::UiRegular, ink);
        }
        cx += bw + gap;
    }
    cy + bh + s(10)
}

/// A row of plain action buttons `(id, label, primary, enabled)`; disabled ones get no hit.
#[allow(clippy::too_many_arguments)]
fn draw_action_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    at: &AdvTheme,
    view: &RenderView<'_>,
    x: i32,
    y: i32,
    w: i32,
    ph: i32,
    buttons: &[(&str, &str, bool, bool)],
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let bh = s(32);
    let gap = s(8);
    let (mut cx, mut cy) = (x, y);
    for (id, lbl, primary, enabled) in buttons {
        let bw = (text.measure_width(lbl, 13.5, scale, FontRole::UiRegular) + s(32)).max(s(110)).min(w);
        if cx > x && cx + bw > x + w {
            cx = x;
            cy += bh + gap;
        }
        if cy + bh > 0 && cy < ph {
            draw_styled_btn(surf, text, hits, at, id, lbl, cx, cy, bw, bh, *primary && *enabled, *enabled, view.hover_id, scale);
        }
        cx += bw + gap;
    }
    cy + bh + s(10)
}

/// GPU Power Limit (NVIDIA): `−10 W` / value / `+10 W` / Apply / Default.
#[allow(clippy::too_many_arguments)]
fn draw_gpu_power_limit(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    sliders: &mut Vec<SliderTrack>,
    pal: &Palette,
    at: &AdvTheme,
    view: &RenderView<'_>,
    gpu: &sys_backends::GpuPowerLimitState,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    let loc = crate::l10n::view_locale(view.active_locale);
    y = draw_live_subhead(
        surf,
        text,
        pal,
        x,
        y,
        w,
        ph,
        crate::l10n::tr_for(loc, "Power Limit (Watts)"),
        scale,
    );
    let target_w = view
        .gpu_pl_draft
        .unwrap_or_else(|| gpu.current_w.round() as u32)
        .clamp(gpu.min_w.ceil() as u32, (gpu.max_w.floor() as u32).max(gpu.min_w.ceil() as u32));
    let boot_s = crate::l10n::format_gpu_power_boot(loc, gpu.boot_w);
    let rows = vec![
        (
            crate::l10n::tr_for(loc, "Active limit"),
            crate::l10n::format_gpu_power_active(loc, gpu.current_w, gpu.default_w),
        ),
        (
            crate::l10n::tr_for(loc, "Allowed range"),
            crate::l10n::format_gpu_power_range(loc, gpu.min_w, gpu.max_w),
        ),
        (crate::l10n::tr_for(loc, "Boot persistence"), boot_s),
    ];
    y = draw_kv_card(surf, text, at, x, y, w, ph, &rows, scale);

    let lo_w = gpu.min_w.ceil() as i64;
    let hi_w = gpu.max_w.floor() as i64;
    if hi_w > lo_w {
        let sl_lbl = crate::l10n::format_watts(loc, target_w);
        y = draw_live_slider_row(
            surf, text, hits, sliders, pal, x, y, w, ph,
            "live_gpu_pl",
            crate::l10n::tr_for(loc, "Target power limit"),
            i64::from(target_w),
            lo_w,
            hi_w,
            1,
            &sl_lbl,
            "",
            scale,
        );
    }

    let bh = s(30);
    let dec_lbl = crate::l10n::tr_for(loc, "−10 W");
    let inc_lbl = crate::l10n::tr_for(loc, "+10 W");
    let apply_lbl = crate::l10n::tr_for(loc, "Apply");
    let def_lbl = crate::l10n::tr_for(loc, "Default");
    let dec_w = (text.measure_width(dec_lbl, 13.5, scale, FontRole::UiRegular) + s(20)).max(s(66));
    let inc_w = (text.measure_width(inc_lbl, 13.5, scale, FontRole::UiRegular) + s(20)).max(s(66));
    let apply_w = (text.measure_width(apply_lbl, 13.5, scale, FontRole::UiRegular) + s(26)).max(s(86));
    let def_w = (text.measure_width(def_lbl, 13.5, scale, FontRole::UiRegular) + s(26)).max(s(86));
    let txt_s = crate::l10n::format_watts(loc, target_w);
    let box_w = (text.measure_width(&txt_s, 13.5, scale, FontRole::UiRegular) + s(24)).max(s(84));
    let wrap_actions = x + dec_w + s(6) + box_w + s(6) + inc_w + s(8) + apply_w + s(6) + def_w > x + w;
    if vis(y, bh) {
        let mut cx = x;
        draw_styled_btn(surf, text, hits, at, "live:gpu_pl_dec", dec_lbl, cx, y, dec_w, bh, false, true, view.hover_id, scale);
        cx += dec_w + s(6);
        if at.modern {
            fill_round_rect(surf, cx, y, box_w, bh, at.r_input, at.field_bg, 255);
            crate::assets::stroke_round_rect(surf, cx, y, box_w, bh, at.r_input, 1.0, at.field_border);
        } else {
            surf.fill_rect(cx, y, box_w, bh, at.field_bg);
            surf.stroke_rect(cx, y, box_w, bh, 1, at.field_border);
        }
        let ink = theme::ensure_visible_on_bg(at.text, at.field_bg, 4.5);
        let (va, _, vlh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
        let tw = text.measure_width(&txt_s, 13.5, scale, FontRole::UiRegular);
        surf.draw_text(text, cx + (box_w - tw) / 2, y + (bh - vlh) / 2 + va, cx + box_w, &txt_s, 13.5, scale, FontRole::UiRegular, ink);
        cx += box_w + s(6);
        draw_styled_btn(surf, text, hits, at, "live:gpu_pl_inc", inc_lbl, cx, y, inc_w, bh, false, true, view.hover_id, scale);
        let changed = target_w != gpu.current_w.round() as u32;
        if !wrap_actions {
            cx += inc_w + s(8);
            draw_styled_btn(surf, text, hits, at, "live:gpu_pl_apply", apply_lbl, cx, y, apply_w, bh, changed, true, view.hover_id, scale);
            cx += apply_w + s(6);
            draw_styled_btn(surf, text, hits, at, "live:gpu_pl_reset", def_lbl, cx, y, def_w, bh, false, true, view.hover_id, scale);
        }
    }
    if wrap_actions {
        y += bh + s(8);
        if vis(y, bh) {
            let changed = target_w != gpu.current_w.round() as u32;
            draw_styled_btn(surf, text, hits, at, "live:gpu_pl_apply", apply_lbl, x, y, apply_w, bh, changed, true, view.hover_id, scale);
            draw_styled_btn(surf, text, hits, at, "live:gpu_pl_reset", def_lbl, x + apply_w + s(6), y, def_w, bh, false, true, view.hover_id, scale);
        }
    }
    y + bh + s(8)
}

/// The GPU helper result / busy line shared by every vendor section.
#[allow(clippy::too_many_arguments)]
fn draw_gpu_result(surf: &mut ShmSurface, text: &mut TextEngine, at: &AdvTheme, view: &RenderView<'_>, x: i32, mut y: i32, w: i32, ph: i32, scale: f32) -> i32 {
    let loc = crate::l10n::view_locale(view.active_locale);
    if view.gpu_clk_busy {
        y = draw_status_banner(
            surf, text, at, x, y, w, ph,
            crate::l10n::tr_for(
                loc,
                "Applying GPU settings… confirm the password prompt (Polkit) if one appears.",
            ),
            at.accent,
            scale,
        );
    } else if let Some((ok, msg)) = view.gpu_clk_result {
        let translated = crate::l10n::translate_backend_message(loc, msg);
        y = draw_status_banner(surf, text, at, x, y, w, ph, &translated, if *ok { at.ok } else { at.err }, scale);
    }
    y
}

/// NVIDIA: telemetry, Power Limit, VRAM Idle Floor (anti-jelly), Core Clock Cap, PowerMizer, boot step.
#[allow(clippy::too_many_arguments)]
fn draw_gpu_clocks(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    sliders: &mut Vec<SliderTrack>,
    pal: &Palette,
    at: &AdvTheme,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    use crate::gpu_clocks::{self, ClockDraft, ClockMode};
    let loc = crate::l10n::view_locale(view.active_locale);
    let Some(gc) = view.gpu_clocks else {
        if let Some(gpu) = view.gpu_power {
            return draw_gpu_power_limit(surf, text, hits, sliders, pal, at, view, gpu, x, y, w, ph, scale);
        }
        return draw_loading_card(
            surf, text, at, x, y, w, ph,
            crate::l10n::tr_for(loc, "Reading GPU telemetry and clocks (GPU helper / nvidia-smi)…"),
            scale,
        );
    };

    let rows = crate::l10n::tr_gpu_telemetry_rows(loc, gc);
    y = draw_kv_card(surf, text, at, x, y, w, ph, &rows, scale);
    if let Some(gpu) = view.gpu_power {
        y = draw_gpu_power_limit(surf, text, hits, sliders, pal, at, view, gpu, x, y, w, ph, scale);
    }

    let clocks = gc.clocks.as_ref();
    let draft = clocks.map(|c| view.gpu_clk_draft.unwrap_or_else(|| ClockDraft::from_info(c)));
    if let (Some(c), Some(d)) = (clocks, draft) {
        // VRAM idle floor presets.
        y = draw_live_subhead(
            surf, text, pal, x, y, w, ph,
            crate::l10n::tr_for(loc, "Desktop Snappiness — VRAM Idle Floor (Anti-Jelly)"),
            scale,
        );
        let pills: Vec<(String, String, bool)> = ClockMode::ALL
            .iter()
            .map(|m| {
                (
                    format!("live:gpuclk_mode:{}", m.as_str()),
                    crate::l10n::tr_gpu_clock_mode_btn(loc, *m).to_string(),
                    d.mode == *m,
                )
            })
            .collect();
        y = draw_live_pill_row(surf, text, hits, at, view, x, y, w, ph, &pills, scale);
        let note = match d.mode {
            ClockMode::Stock => crate::l10n::tr_for(
                loc,
                "The driver lowers VRAM clocks freely when idle (lowest power).",
            )
            .to_string(),
            ClockMode::Snappy => crate::l10n::format_gpu_vram_snappy_note(
                loc,
                c.recommended_vram_floor_mhz,
                c.min_mem_mhz,
            ),
            ClockMode::Max => crate::l10n::format_gpu_vram_max_note(loc, c.max_mem_mhz),
            ClockMode::Custom => {
                crate::l10n::format_gpu_vram_custom_note(loc, c.min_mem_mhz, c.max_mem_mhz)
            }
        };
        y = draw_wrapped_dim(surf, text, x, y, w, ph, &note, 13.0, pal.dim, scale);
        if d.mode == ClockMode::Custom && c.max_mem_mhz > c.min_mem_mhz {
            let v = d.vram_floor.clamp(c.min_mem_mhz, c.max_mem_mhz);
            let lbl = crate::l10n::format_mhz(loc, v);
            y = draw_live_slider_row(
                surf, text, hits, sliders, pal, x, y, w, ph,
                "live_gpuclk_floor",
                crate::l10n::tr_for(loc, "VRAM idle floor"),
                i64::from(v),
                i64::from(c.min_mem_mhz),
                i64::from(c.max_mem_mhz),
                1,
                &lbl,
                "",
                scale,
            );
            y = draw_nudge_row(
                surf, text, hits, at, view, x, y, ph,
                ("live:gpuclk_floor_dec", crate::l10n::tr_for(loc, "−250 MHz")),
                &lbl,
                ("live:gpuclk_floor_inc", crate::l10n::tr_for(loc, "+250 MHz")),
                scale,
            );
        } else {
            y += sc(6, scale);
        }

        // Core clock cap.
        y = draw_live_subhead(
            surf, text, pal, x, y, w, ph,
            crate::l10n::tr_for(loc, "Core Clock Cap (Optional Efficiency / Cool & Quiet)"),
            scale,
        );
        let cap_pills = vec![
            ("live:gpuclk_cap:off".to_string(), crate::l10n::tr_for(loc, "Unlimited (Stock)").to_string(), !d.cap_on),
            ("live:gpuclk_cap:on".to_string(), crate::l10n::tr_for(loc, "Cap Max Core").to_string(), d.cap_on),
        ];
        y = draw_live_pill_row(surf, text, hits, at, view, x, y, w, ph, &cap_pills, scale);
        if d.cap_on && c.max_gr_mhz > c.min_gr_mhz {
            let v = d.core_cap.clamp(c.min_gr_mhz, c.max_gr_mhz);
            let lbl = crate::l10n::format_mhz(loc, v);
            y = draw_live_slider_row(
                surf, text, hits, sliders, pal, x, y, w, ph,
                "live_gpuclk_cap",
                crate::l10n::tr_for(loc, "Maximum core clock"),
                i64::from(v),
                i64::from(c.min_gr_mhz),
                i64::from(c.max_gr_mhz),
                1,
                &lbl,
                "",
                scale,
            );
            y = draw_nudge_row(
                surf, text, hits, at, view, x, y, ph,
                ("live:gpuclk_cap_dec", crate::l10n::tr_for(loc, "−50 MHz")),
                &lbl,
                ("live:gpuclk_cap_inc", crate::l10n::tr_for(loc, "+50 MHz")),
                scale,
            );
        } else {
            y = draw_wrapped_dim(
                surf, text, x, y, w, ph,
                crate::l10n::tr_for(loc, "The core boosts as high as the card allows."),
                13.0, pal.dim, scale,
            );
        }
    }

    // PowerMizer (live, no password).
    y = draw_live_subhead(
        surf, text, pal, x, y, w, ph,
        crate::l10n::tr_for(loc, "PowerMizer Mode (Zero-Root, On the Fly)"),
        scale,
    );
    let active = gc.powermizer_active();
    let pm_pills: Vec<(String, String, bool)> = [2u8, 0, 1]
        .iter()
        .map(|m| {
            let raw = if *m == 1 {
                "Prefer Max Performance (1)"
            } else {
                gpu_clocks::powermizer_label(*m)
            };
            (format!("live:pmz_mode:{m}"), crate::l10n::tr_for(loc, raw).to_string(), active == *m)
        })
        .collect();
    y = draw_live_pill_row(surf, text, hits, at, view, x, y, w, ph, &pm_pills, scale);
    y = draw_wrapped_dim(
        surf, text, x, y, w, ph,
        crate::l10n::tr_for(
            loc,
            "Applies at once through nvidia-settings (no password). Max Performance keeps clocks high while apps run.",
        ),
        13.0, pal.dim, scale,
    );
    y = draw_live_toggle_block(
        surf, text, hits, pal, loc, x, y, w, ph,
        "live:pmz_follow",
        crate::l10n::tr_for(loc, "Follow Power Plan automatically"),
        gc.powermizer.follow_plan,
        crate::l10n::tr_for(
            loc,
            "Saved for the power plan switch: Power saver → Adaptive, Balanced → Auto, High performance → Max Performance.",
        ),
        Some(crate::l10n::tr_for(
            loc,
            "Stored in: ~/.config/nfua/settings/gpu.json → powermizer_mode, powermizer_follow_plan",
        )),
        view.show_details,
        scale,
    );

    if let (Some(c), Some(d)) = (clocks, draft) {
        let can_write = gc.helper_clocks && !view.gpu_clk_busy;
        y = draw_live_subhead(surf, text, pal, x, y, w, ph, crate::l10n::tr_for(loc, "Boot Persistence"), scale);
        y = draw_live_toggle_block(
            surf, text, hits, pal, loc, x, y, w, ph,
            "live:gpuclk_persist",
            crate::l10n::tr_for(loc, "Apply at boot (AC power only — skips automatically on laptop battery)"),
            d.persist,
            "",
            Some(crate::l10n::tr_for(
                loc,
                "Stored by the GPU helper (io.github.nfuaos.Gpu1) as a boot step.",
            )),
            view.show_details,
            scale,
        );
        y = draw_action_row(
            surf, text, hits, at, view, x, y, w, ph,
            &[
                ("live:gpuclk_apply", crate::l10n::tr_for(loc, "Apply Clocks"), d.differs(c), can_write),
                ("live:gpuclk_reset", crate::l10n::tr_for(loc, "Reset to Stock"), false, can_write),
                ("live:gpuclk_refresh", crate::l10n::tr_for(loc, "Refresh"), false, !view.gpu_clk_busy),
            ],
            scale,
        );
        if !gc.helper_clocks {
            y = draw_status_banner(
                surf, text, at, x, y, w, ph,
                crate::l10n::tr_for(
                    loc,
                    "Read-only: the GPU helper (io.github.nfuaos.Gpu1) is not installed or does not support clocks yet. Live numbers come from nvidia-smi; PowerMizer above still works.",
                ),
                at.warn,
                scale,
            );
        }
    }
    draw_gpu_result(surf, text, at, view, x, y, w, ph, scale)
}

/// Settings → System → GPU Tuning: the header badges, the GPU switcher and the selected card's cockpit.
#[allow(clippy::too_many_arguments)]
fn draw_gpu_tuning(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    sliders: &mut Vec<SliderTrack>,
    pal: &Palette,
    at: &AdvTheme,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    use crate::gpu_tuning::{self, GpuVendor};
    let loc = crate::l10n::view_locale(view.active_locale);
    let Some(gt) = view.gpu_tuning else {
        return draw_loading_card(
            surf, text, at, x, y, w, ph,
            crate::l10n::tr_for(loc, "Detecting graphics cards (sysfs, no card is woken up)…"),
            scale,
        );
    };
    let count = crate::l10n::tr_gpu_count(loc, gt.gpus.len());
    let mut badges = vec![(crate::l10n::tr_form_factor(loc, gt.form_factor).to_string(), true), (count, false)];
    if gt.gpus.iter().any(|g| g.card.suspended_rtd3) {
        badges.push((crate::l10n::tr_for(loc, "Hybrid graphics · RTD3-safe").to_string(), false));
    }
    y = draw_badge_row(surf, text, at, x, y, w, ph, &badges, scale);
    let Some((sel, e)) = gt.selected(view.gpu_sel) else {
        let rows = vec![(
            crate::l10n::tr_for(loc, "Graphics"),
            crate::l10n::tr_for(loc, "No graphics card was found under /sys/class/drm.").to_string(),
        )];
        return draw_kv_card(surf, text, at, x, y, w, ph, &rows, scale);
    };
    if gt.gpus.len() > 1 {
        let pills: Vec<(String, String, bool)> = gt
            .gpus
            .iter()
            .enumerate()
            .map(|(i, g)| (format!("live:gput_sel:{i}"), crate::l10n::tr_gpu_pill(loc, &g.card), i == sel))
            .collect();
        y = draw_live_pill_row(surf, text, hits, at, view, x, y, w, ph, &pills, scale);
    }
    let c = &e.card;
    let refresh = [("live:gput_refresh", crate::l10n::tr_for(loc, "Refresh"), false, !view.gpu_clk_busy)];

    if c.suspended_rtd3 {
        let rows = vec![
            (crate::l10n::tr_for(loc, "GPU"), crate::l10n::tr_gpu_display_name(loc, c)),
            crate::l10n::tr_gpu_device_row(loc, c),
            (crate::l10n::tr_for(loc, "Power State"), crate::l10n::tr_gpu_suspended_badge(loc).to_string()),
        ];
        y = draw_kv_card(surf, text, at, x, y, w, ph, &rows, scale);
        y = draw_wrapped_dim(
            surf, text, x, y, w, ph,
            crate::l10n::tr_for(
                loc,
                "The kernel has put this card to sleep to save battery. Settings does not wake it just to read numbers; start a game or app on it, then press Refresh.",
            ),
            13.0, pal.dim, scale,
        );
        return draw_action_row(surf, text, hits, at, view, x, y + sc(6, scale), w, ph, &refresh, scale);
    }

    match c.vendor {
        GpuVendor::Nvidia if view.gpu_clocks.is_some() || view.gpu_power.is_some() => {
            draw_gpu_clocks(surf, text, hits, sliders, pal, at, view, x, y, w, ph, scale)
        }
        GpuVendor::Amd if e.amd.is_some() => {
            let t = e.amd.as_ref().map(|t| (*t).clone()).unwrap_or_default();
            y = draw_kv_card(surf, text, at, x, y, w, ph, &crate::l10n::tr_gpu_amd_rows(loc, c, &t), scale);
            y = draw_live_subhead(surf, text, pal, x, y, w, ph, crate::l10n::tr_for(loc, "DPM Performance Mode"), scale);
            let active = gpu_tuning::amd_active_plan(&t.perf_level);
            let pills: Vec<(String, String, bool)> = gpu_tuning::AMD_PLANS
                .iter()
                .map(|(plan, lbl, _)| {
                    (
                        format!("live:gput_amd:{plan}"),
                        crate::l10n::tr_gpu_amd_plan_label(loc, plan, lbl).to_string(),
                        active == Some(*plan),
                    )
                })
                .collect();
            y = draw_live_pill_row(surf, text, hits, at, view, x, y, w, ph, &pills, scale);
            let note = crate::l10n::tr_gpu_amd_note(loc, t.cap_w.is_some(), gt.has_vendor(GpuVendor::Nvidia));
            y = draw_wrapped_dim(surf, text, x, y, w, ph, &note, 13.0, pal.dim, scale);
            y = draw_action_row(surf, text, hits, at, view, x, y + sc(6, scale), w, ph, &refresh, scale);
            draw_gpu_result(surf, text, at, view, x, y, w, ph, scale)
        }
        GpuVendor::Intel if e.intel.is_some() => {
            let t = e.intel.clone().unwrap_or_default();
            y = draw_kv_card(surf, text, at, x, y, w, ph, &crate::l10n::tr_gpu_intel_rows(loc, c, &t), scale);
            y = draw_wrapped_dim(
                surf, text, x, y, w, ph,
                crate::l10n::tr_for(
                    loc,
                    "Intel GT clocks are shown read-only. The driver scales them between the allowed range on its own; the power plan (Power & sleep) decides how eagerly the whole chip boosts.",
                ),
                13.0, pal.dim, scale,
            );
            draw_action_row(surf, text, hits, at, view, x, y + sc(6, scale), w, ph, &refresh, scale)
        }
        _ => {
            let rows = vec![
                (crate::l10n::tr_for(loc, "GPU"), crate::l10n::tr_gpu_display_name(loc, c)),
                crate::l10n::tr_gpu_device_row(loc, c),
                (crate::l10n::tr_for(loc, "Power State"), crate::l10n::tr_gpu_power_state(loc, c)),
            ];
            y = draw_kv_card(surf, text, at, x, y, w, ph, &rows, scale);
            let msg = crate::l10n::tr_for(
                loc,
                if c.vendor == GpuVendor::Nvidia {
                    "No live numbers: the GPU helper and nvidia-smi did not answer."
                } else {
                    "This card has no tuning controls here; its driver manages the clocks."
                },
            );
            y = draw_wrapped_dim(surf, text, x, y, w, ph, msg, 13.0, pal.dim, scale);
            draw_action_row(surf, text, hits, at, view, x, y + sc(6, scale), w, ph, &refresh, scale)
        }
    }
}

struct BranchCardSpec<'a> {
    title: &'a str,
    subtitle: &'a str,
    badge: (&'a str, bool),
    choice_id: &'a str,
    combo_label: &'a str,
    btn_id: &'a str,
    btn_label: &'a str,
    btn_primary: bool,
    btn_enabled: bool,
}

struct DrvCtx<'a, 'b> {
    surf: &'a mut ShmSurface,
    text: &'a mut TextEngine,
    hits: &'a mut Vec<HitRect>,
    at: &'a AdvTheme,
    view: &'a RenderView<'b>,
    ph: i32,
    scale: f32,
}

impl DrvCtx<'_, '_> {
    #[inline]
    fn s(&self, v: i32) -> i32 {
        sc(v, self.scale)
    }

    #[inline]
    fn vis(&self, y: i32, h: i32) -> bool {
        y + h > 0 && y < self.ph
    }

    fn optical_pill_btn(
        &mut self,
        id: &str,
        label: &str,
        (x, y, bh): (i32, i32, i32),
        primary: bool,
        enabled: bool,
    ) -> i32 {
        let pad_x = self.s(28);
        let tw = self.text.measure_width(label, 13.5, self.scale, FontRole::UiRegular);
        let bw = (tw + pad_x).max(self.s(96));
        if self.vis(y, bh) {
            let hov = enabled && self.view.hover_id == Some(id);
            let pressed = hov && self.at.armed_id.as_deref() == Some(id);
            let bg = if !enabled {
                blend_rgb(self.at.btn_bg, self.at.card_bg, 0.5)
            } else if primary {
                if pressed {
                    darken_rgb(self.at.accent, 0.80)
                } else if hov {
                    blend_rgb((255, 255, 255), self.at.accent, 0.12)
                } else {
                    self.at.accent
                }
            } else if pressed {
                darken_rgb(self.at.btn_hover, if self.at.light { 0.86 } else { 0.78 })
            } else if hov {
                self.at.btn_hover
            } else {
                self.at.btn_bg
            };
            let border = if !enabled {
                self.at.divider
            } else if primary || hov {
                self.at.accent
            } else {
                self.at.border
            };
            let ink = if !enabled {
                theme::ensure_visible_on_bg(self.at.dim, bg, 2.5)
            } else if primary {
                self.at.accent_ink
            } else {
                theme::ensure_visible_on_bg(self.at.text, bg, 4.5)
            };
            if self.at.modern {
                fill_round_rect(self.surf, x, y, bw, bh, self.at.r_input, bg, 255);
                stroke_round_rect(self.surf, x, y, bw, bh, self.at.r_input, 1.0, border);
            } else {
                self.surf.fill_rect(x, y, bw, bh, bg);
                self.surf.stroke_rect(x, y, bw, bh, self.s(1).max(1), border);
            }
            let by = self
                .text
                .optical_baseline_y(y, bh, 13.5, self.scale, FontRole::UiRegular);
            self.surf.draw_text(
                self.text,
                x + (bw - tw) / 2,
                by,
                x + bw - self.s(4),
                label,
                13.5,
                self.scale,
                FontRole::UiRegular,
                ink,
            );
            if enabled {
                self.hits.push(HitRect {
                    id: id.into(),
                    x,
                    y,
                    w: bw,
                    h: bh,
                    cursor: CursorKind::Pointer,
                });
            }
        }
        bw
    }

    fn track_card(
        &mut self,
        (x, y, w): (i32, i32, i32),
        title: &str,
        badge: Option<(&str, bool)>,
        desc: &str,
        btn: Option<(&str, &str, bool, bool)>,
    ) -> i32 {
        let pad = self.s(16);
        let bh = self.s(32);
        let btn_w = btn
            .map(|(_, lbl, _, _)| {
                (self.text.measure_width(lbl, 13.5, self.scale, FontRole::UiRegular) + self.s(28))
                    .max(self.s(96))
                    .min(w - pad * 2)
            })
            .unwrap_or(0);
        let side_btn = btn.is_some() && w >= self.s(460) && btn_w <= w / 2 - self.s(24);
        let text_w = if side_btn {
            (w - pad * 2 - btn_w - self.s(16)).max(self.s(160))
        } else {
            (w - pad * 2).max(self.s(160))
        };

        let (ta, _, tlh) = self.text.line_metrics(14.5, self.scale, FontRole::UiBold);
        let (da, _, dlh) = self.text.line_metrics(13.0, self.scale, FontRole::UiRegular);
        let desc_lines = wrap_lines(self.text, desc, text_w, 13.0, self.scale, FontRole::UiRegular, 3);
        let desc_h = if desc_lines.is_empty() {
            0
        } else {
            self.s(5) + (desc_lines.len() as i32) * (dlh + self.s(2)) - self.s(2)
        };
        let text_h = tlh + desc_h;
        let card_h = if side_btn {
            (text_h + self.s(24)).max(bh + self.s(24))
        } else if btn.is_some() {
            text_h + self.s(10) + bh + self.s(24)
        } else {
            text_h + self.s(24)
        };

        if self.vis(y, card_h) {
            draw_styled_card(
                self.surf,
                self.at,
                x,
                y,
                w,
                card_h,
                self.at.card_bg,
                self.at.border,
            );
            let ink = theme::ensure_visible_on_bg(self.at.text, self.at.card_bg, 4.5);
            let dim = theme::ensure_visible_on_bg(self.at.dim, self.at.card_bg, 3.5);
            let ty = y + self.s(12);

            let mut title_max = text_w;
            let badge_dims = badge.map(|(blbl, accent)| {
                let btw = self.text.measure_width(blbl, 11.5, self.scale, FontRole::UiBold);
                let bw = btw + self.s(18);
                let bhh = self.s(20);
                (blbl, accent, bw, bhh)
            });
            if let Some((_, _, bw, _)) = badge_dims {
                title_max = (text_w - bw - self.s(10)).max(self.s(80));
            }
            let title_el = self
                .text
                .elide_right(title, title_max, 14.5, self.scale, FontRole::UiBold);
            let title_w = self
                .text
                .measure_width(&title_el, 14.5, self.scale, FontRole::UiBold);
            self.surf.draw_text(
                self.text,
                x + pad,
                ty + ta,
                x + pad + title_max,
                &title_el,
                14.5,
                self.scale,
                FontRole::UiBold,
                ink,
            );

            if let Some((blbl, accent, bw, bhh)) = badge_dims {
                let bx = x + pad + title_w + self.s(8);
                let by = ty + (tlh - bhh) / 2;
                let b_bg = if accent { self.at.accent } else { self.at.card_alt };
                let b_edge = if accent { self.at.accent } else { self.at.border };
                if self.at.modern {
                    fill_round_rect(self.surf, bx, by, bw, bhh, self.s(4) as f32, b_bg, 255);
                    if !accent {
                        stroke_round_rect(self.surf, bx, by, bw, bhh, self.s(4) as f32, 1.0, b_edge);
                    }
                } else {
                    self.surf.fill_rect(bx, by, bw, bhh, b_bg);
                    if !accent {
                        self.surf.stroke_rect(bx, by, bw, bhh, 1, b_edge);
                    }
                }
                let b_ink = if accent {
                    self.at.accent_ink
                } else {
                    theme::ensure_visible_on_bg(self.at.text, b_bg, 4.5)
                };
                let btw = self.text.measure_width(blbl, 11.5, self.scale, FontRole::UiBold);
                let ob = self
                    .text
                    .optical_baseline_y(by, bhh, 11.5, self.scale, FontRole::UiBold);
                self.surf.draw_text(
                    self.text,
                    bx + (bw - btw) / 2,
                    ob,
                    bx + bw - self.s(4),
                    blbl,
                    11.5,
                    self.scale,
                    FontRole::UiBold,
                    b_ink,
                );
            }

            let mut dy = ty + tlh + self.s(5);
            for ln in &desc_lines {
                self.surf.draw_text(
                    self.text,
                    x + pad,
                    dy + da,
                    x + pad + text_w,
                    ln,
                    13.0,
                    self.scale,
                    FontRole::UiRegular,
                    dim,
                );
                dy += dlh + self.s(2);
            }

            if let Some((bid, blbl, primary, enabled)) = btn {
                let (bx, by) = if side_btn {
                    (x + w - pad - btn_w, y + (card_h - bh) / 2)
                } else {
                    (x + pad, y + card_h - self.s(12) - bh)
                };
                self.optical_pill_btn(bid, blbl, (bx, by, bh), primary, enabled);
            }
        }
        y + card_h + self.s(10)
    }

    fn measure_combo_w(
        &mut self,
        option_labels: &[(String, String)],
        cur_label: &str,
        inner_w: i32,
    ) -> i32 {
        let mut max_lbl_w = self
            .text
            .measure_width(cur_label, 13.5, self.scale, FontRole::UiRegular);
        for (_, opt_lbl) in option_labels {
            let ow = self
                .text
                .measure_width(opt_lbl, 14.0, self.scale, FontRole::UiRegular);
            if ow > max_lbl_w {
                max_lbl_w = ow;
            }
        }
        (max_lbl_w + self.s(40))
            .clamp(self.s(220), self.s(380))
            .min(inner_w)
    }

    fn track_branch_card(
        &mut self,
        (x, y, w): (i32, i32, i32),
        spec: BranchCardSpec<'_>,
        option_labels: &[(String, String)],
    ) -> i32 {
        let pad = self.s(16);
        let pad_v = self.s(14);
        let inner_w = (w - pad * 2).max(self.s(160));
        let bh = self.s(32);

        let (badge_lbl, badge_accent) = spec.badge;
        let btw = self
            .text
            .measure_width(badge_lbl, 11.5, self.scale, FontRole::UiBold);
        let badge_w = btw + self.s(18);
        let badge_h = self.s(20);

        let (ta, _, tlh) = self.text.line_metrics(14.5, self.scale, FontRole::UiBold);
        let (da, _, dlh) = self.text.line_metrics(13.0, self.scale, FontRole::UiRegular);
        let title_max = (inner_w - badge_w - self.s(12)).max(self.s(80));
        let desc_lines =
            wrap_lines(self.text, spec.subtitle, inner_w, 13.0, self.scale, FontRole::UiRegular, 2);
        let desc_h = if desc_lines.is_empty() {
            0
        } else {
            self.s(5) + (desc_lines.len() as i32) * (dlh + self.s(2)) - self.s(2)
        };

        let btn_w = (self
            .text
            .measure_width(spec.btn_label, 13.5, self.scale, FontRole::UiRegular)
            + self.s(28))
        .max(self.s(96))
        .min(inner_w);
        let gap = self.s(10);
        let want_combo_w = self.measure_combo_w(option_labels, spec.combo_label, inner_w);
        let (inline_row, combo_w) = if want_combo_w + gap + btn_w <= inner_w {
            (true, want_combo_w)
        } else if inner_w - gap - btn_w >= self.s(180) {
            (true, inner_w - gap - btn_w)
        } else {
            (false, want_combo_w.min(inner_w))
        };
        let controls_h = if inline_row { bh } else { bh * 2 + self.s(8) };
        let card_h = pad_v + tlh + desc_h + self.s(12) + controls_h + pad_v;

        if self.vis(y, card_h) {
            draw_styled_card(
                self.surf,
                self.at,
                x,
                y,
                w,
                card_h,
                self.at.card_bg,
                self.at.border,
            );
            let ink = theme::ensure_visible_on_bg(self.at.text, self.at.card_bg, 4.5);
            let dim = theme::ensure_visible_on_bg(self.at.dim, self.at.card_bg, 3.5);
            let ty = y + pad_v;

            let title_el =
                self.text
                    .elide_right(spec.title, title_max, 14.5, self.scale, FontRole::UiBold);
            self.surf.draw_text(
                self.text,
                x + pad,
                ty + ta,
                x + pad + title_max,
                &title_el,
                14.5,
                self.scale,
                FontRole::UiBold,
                ink,
            );

            let bx = x + w - pad - badge_w;
            let by = ty + (tlh - badge_h) / 2;
            let b_bg = if badge_accent {
                self.at.accent
            } else {
                self.at.card_alt
            };
            let b_edge = if badge_accent {
                self.at.accent
            } else {
                self.at.border
            };
            if self.at.modern {
                fill_round_rect(self.surf, bx, by, badge_w, badge_h, self.s(4) as f32, b_bg, 255);
                if !badge_accent {
                    stroke_round_rect(self.surf, bx, by, badge_w, badge_h, self.s(4) as f32, 1.0, b_edge);
                }
            } else {
                self.surf.fill_rect(bx, by, badge_w, badge_h, b_bg);
                if !badge_accent {
                    self.surf.stroke_rect(bx, by, badge_w, badge_h, 1, b_edge);
                }
            }
            let b_ink = if badge_accent {
                self.at.accent_ink
            } else {
                theme::ensure_visible_on_bg(self.at.text, b_bg, 4.5)
            };
            let ob = self
                .text
                .optical_baseline_y(by, badge_h, 11.5, self.scale, FontRole::UiBold);
            self.surf.draw_text(
                self.text,
                bx + (badge_w - btw) / 2,
                ob,
                bx + badge_w - self.s(4),
                badge_lbl,
                11.5,
                self.scale,
                FontRole::UiBold,
                b_ink,
            );

            let mut dy = ty + tlh + self.s(5);
            for ln in &desc_lines {
                self.surf.draw_text(
                    self.text,
                    x + pad,
                    dy + da,
                    x + pad + inner_w,
                    ln,
                    13.0,
                    self.scale,
                    FontRole::UiRegular,
                    dim,
                );
                dy += dlh + self.s(2);
            }

            let cy = ty + tlh + desc_h + self.s(12);
            draw_styled_combo(
                self.surf,
                self.text,
                self.at,
                x + pad,
                cy,
                combo_w,
                bh,
                spec.combo_label,
                self.view.hover_id == Some(spec.choice_id),
                self.scale,
            );
            self.hits.push(HitRect {
                id: spec.choice_id.into(),
                x: x + pad,
                y: cy,
                w: combo_w,
                h: bh,
                cursor: CursorKind::Pointer,
            });

            let (btn_x, btn_y) = if inline_row {
                (x + pad + combo_w + gap, cy)
            } else {
                (x + pad, cy + bh + self.s(8))
            };
            self.optical_pill_btn(
                spec.btn_id,
                spec.btn_label,
                (btn_x, btn_y, bh),
                spec.btn_primary,
                spec.btn_enabled,
            );
        }
        y + card_h + self.s(10)
    }
}

/// Settings → System → Graphics Drivers: hardware detection, 1-click driver switching & rollback.
fn draw_gpu_drivers(
    mut ctx: DrvCtx<'_, '_>,
    pal: &Palette,
    (x, mut y, w): (i32, i32, i32),
) -> i32 {
    use crate::gpu_drivers;
    use crate::gpu_tuning::GpuVendor;

    let (ph, scale, view) = (ctx.ph, ctx.scale, ctx.view);
    let loc = crate::l10n::view_locale(view.active_locale);
    let Some(gd) = view.gpu_drivers else {
        return draw_loading_card(
            ctx.surf,
            ctx.text,
            ctx.at,
            x,
            y,
            w,
            ph,
            "Detecting graphics adapters, driver branches, and boot tracks…",
            scale,
        );
    };

    let s = |v: i32| sc(v, scale);
    let busy = view.gpu_drv_busy;

    // Top summary badges
    let mut badges: Vec<(String, bool)> = Vec::new();
    let drv_badge = if gd.active_version.is_empty() {
        format!("Driver: {}", gd.active_driver)
    } else {
        format!("Driver: {} ({})", gd.active_driver, gd.active_version)
    };
    badges.push((drv_badge, true));
    let sb_badge = match gd.secure_boot {
        Some(true) => "Secure Boot: ON".to_string(),
        Some(false) => "Secure Boot: OFF".to_string(),
        None => "Secure Boot: Unknown".to_string(),
    };
    badges.push((sb_badge, false));
    if gd.boot_tracks.available && gd.boot_tracks.active_track == "rust" {
        badges.push(("Active Track: NFUA Rust 620".to_string(), true));
    } else if gd.boot_tracks.available && gd.boot_tracks.active_track == "595" {
        badges.push(("Active Track: 595 Secure Boot".to_string(), true));
    }
    y = draw_badge_row(ctx.surf, ctx.text, ctx.at, x, y, w, ph, &badges, scale);

    // Hardware & live stack KV card
    let mut rows: Vec<(&str, String)> = Vec::new();
    if gd.adapters.is_empty() {
        rows.push(("Graphics", "No PCI display adapter found under /sys/bus/pci/devices.".into()));
    } else {
        for a in &gd.adapters {
            let arch_note = a
                .nvidia_arch
                .map(|g| format!(" · {}", g.label()))
                .unwrap_or_default();
            let drv = if a.driver.is_empty() { "unbound" } else { a.driver.as_str() };
            rows.push((
                if a.boot_vga { "Primary GPU" } else { "Secondary GPU" },
                format!("{}{} [{} · {}]", a.display_name(), arch_note, a.pci_slot, drv),
            ));
        }
    }
    rows.push(("Kernel", gd.kernel_release.clone()));
    if let Some(branch) = &gd.installed_branch {
        rows.push(("Installed APT Branch", branch.clone()));
    }
    if gd.boot_tracks.available && !gd.boot_tracks.next_boot.is_empty() {
        rows.push(("Next Boot Entry", gd.boot_tracks.next_boot.clone()));
    }
    y = draw_kv_card(ctx.surf, ctx.text, ctx.at, x, y, w, ph, &rows, scale);

    // Live progress card during APT/helper operation
    if busy {
        let stage = view.gpu_drv_stage.unwrap_or(crate::pkg_install::Stage::Checking);
        let msg = gpu_drivers::stage_text(stage);
        let pct = gpu_drivers::stage_percent(stage).clamp(0.0, 100.0);
        let ch = s(64);
        if y + ch > 0 && y < ph {
            draw_styled_card(ctx.surf, ctx.at, x, y, w, ch, ctx.at.card_bg, ctx.at.accent);
            let (a, _, _) = ctx.text.line_metrics(13.5, scale, FontRole::UiBold);
            let ink = theme::ensure_visible_on_bg(ctx.at.text, ctx.at.card_bg, 4.5);
            ctx.surf.draw_text(
                ctx.text,
                x + s(16),
                y + s(12) + a,
                x + w - s(76),
                &msg,
                13.5,
                scale,
                FontRole::UiBold,
                ink,
            );
            let pct_lbl = format!("{}%", pct.round() as u32);
            let pw = ctx.text.measure_width(&pct_lbl, 13.0, scale, FontRole::UiBold);
            ctx.surf.draw_text(
                ctx.text,
                x + w - s(16) - pw,
                y + s(12) + a,
                x + w - s(12),
                &pct_lbl,
                13.0,
                scale,
                FontRole::UiBold,
                ctx.at.accent,
            );
            let bar_x = x + s(16);
            let bar_y = y + s(40);
            let bar_w = (w - s(32)).max(s(60));
            let bar_h = s(8).max(4);
            let fill_w = ((bar_w as f32) * (pct / 100.0)).round() as i32;
            if ctx.at.modern {
                fill_round_rect(ctx.surf, bar_x, bar_y, bar_w, bar_h, (bar_h / 2) as f32, pal.groove, 255);
                if fill_w > 0 {
                    fill_round_rect(ctx.surf, bar_x, bar_y, fill_w.max(bar_h), bar_h, (bar_h / 2) as f32, ctx.at.accent, 255);
                }
            } else {
                ctx.surf.fill_rect(bar_x, bar_y, bar_w, bar_h, pal.groove);
                if fill_w > 0 {
                    ctx.surf.fill_rect(bar_x, bar_y, fill_w, bar_h, ctx.at.accent);
                }
            }
        }
        y += ch + s(10);
    }

    if let Some((ok, msg)) = view.gpu_drv_result {
        let edge = if *ok { pal.ok } else { pal.err };
        y = draw_status_banner(ctx.surf, ctx.text, ctx.at, x, y, w, ph, msg, edge, scale);
    }

    // Reboot banner after switch / boot-track arm
    if view.gpu_drv_needs_reboot {
        let pad = ctx.s(16);
        let bh = ctx.s(32);
        let card_h = ctx.s(88);
        if ctx.vis(y, card_h) {
            draw_styled_card(ctx.surf, ctx.at, x, y, w, card_h, ctx.at.card_bg, ctx.at.accent);
            ctx.surf.fill_rect(x + 1, y + 1, ctx.s(4).max(3), card_h - 2, ctx.at.accent);
            let (a, _, _) = ctx.text.line_metrics(14.5, scale, FontRole::UiBold);
            let ink = theme::ensure_visible_on_bg(ctx.at.text, ctx.at.card_bg, 4.5);
            ctx.surf.draw_text(
                ctx.text,
                x + pad + ctx.s(4),
                y + ctx.s(12) + a,
                x + w - pad,
                "Restart to apply the graphics driver change",
                14.5,
                scale,
                FontRole::UiBold,
                ink,
            );
            let by = y + ctx.s(42);
            let rw = ctx.optical_pill_btn("live:gpudrv_reboot_now", "Reboot Now", (x + pad + ctx.s(4), by, bh), true, true);
            ctx.optical_pill_btn("live:gpudrv_reboot_later", "Later", (x + pad + ctx.s(4) + rw + ctx.s(8), by, bh), false, true);
        }
        y += card_h + ctx.s(12);
    }

    // Track E — 1-Click Rollback Banner (whenever one-shot armed/active or history exists)
    let has_undo_set = gd.history.as_ref().and_then(|h| h.last_set_id.as_ref()).is_some();
    let has_oneshot = gd.has_oneshot_boot_active_or_armed();
    if has_oneshot || has_undo_set {
        y = draw_live_subhead(ctx.surf, ctx.text, pal, x, y, w, ph, "1-Click Rollback", scale);
        if has_oneshot {
            let desc = if gd.boot_tracks.next_boot_track != "stock" {
                format!("One-shot boot track '{}' is armed for next boot. Clear it to boot the default stock driver.", gd.boot_tracks.next_boot_track)
            } else {
                format!("Currently running one-shot track '{}'. Next boot already defaults to Stock 620.", gd.boot_tracks.active_track)
            };
            let can_clear = gd.boot_tracks.next_boot_track != "stock";
            y = ctx.track_card(
                (x, y, w),
                "Return to Default Stock Driver",
                Some((if can_clear { "One-Shot Armed" } else { "Default Restored" }, can_clear)),
                &desc,
                Some((
                    "live:gpudrv_boot:stock",
                    if can_clear { "Return to Default Stock Driver" } else { "Default Stock Armed" },
                    can_clear,
                    !busy && can_clear,
                )),
            );
        }
        if let Some(hist) = &gd.history {
            if hist.last_set_id.is_some() {
                let desc = format!(
                    "Previous switch: {} → {}. Restores exact previous package versions via Install1.Undo.",
                    hist.previous_driver, hist.target_driver
                );
                y = ctx.track_card(
                    (x, y, w),
                    "Undo Last Driver Change",
                    Some(("Rollback Ready", false)),
                    &desc,
                    Some(("live:gpudrv_undo", "Undo Last Driver Change", false, !busy)),
                );
            }
        }
    }

    // Track A — NFUA Rust GPU Driver (nvidia_rs 620)
    if gd.boot_tracks.rust_staged || gd.boot_tracks.active_track == "rust" || gd.boot_tracks.available {
        y = draw_live_subhead(ctx.surf, ctx.text, pal, x, y, w, ph, "NFUA Rust GPU Driver (nvidia_rs)", scale);
        let badge = if gd.boot_tracks.active_track == "rust" {
            Some(("Active", true))
        } else if gd.boot_tracks.rust_verified {
            Some(("Verified OK", false))
        } else if gd.boot_tracks.rust_staged {
            Some(("Staged", false))
        } else {
            Some(("Not Staged", false))
        };
        let mut desc = if gd.boot_tracks.rust_staged {
            format!(
                "Safe one-shot boot track (nvidia_rs {}). Power-cycling always returns to stock 620. Secure Boot OFF required.",
                if gd.boot_tracks.rust_srcversion.is_empty() { "620" } else { gd.boot_tracks.rust_srcversion.as_str() }
            )
        } else {
            "No staged nvidia_rs module set found in /lib/modules/*/updates/nvrs/manifest.".to_string()
        };
        if gd.boot_tracks.secure_boot_enabled {
            desc.push_str(" Warning: Secure Boot is ON — disable Secure Boot before booting nvidia_rs.");
        }
        let armed_rust = gd.boot_tracks.next_boot_track == "rust";
        let btn_lbl = if armed_rust {
            "Armed for Next Boot"
        } else {
            "Test on Next Boot (Safe One-Shot)"
        };
        let enabled = !busy && gd.boot_tracks.available && gd.boot_tracks.rust_staged && gd.boot_tracks.rust_verified && !armed_rust;
        y = ctx.track_card(
            (x, y, w),
            "NFUA Rust GPU Driver (nvidia_rs 620)",
            badge,
            &desc,
            Some(("live:gpudrv_boot:rust", btn_lbl, !armed_rust && gd.boot_tracks.active_track != "rust", enabled)),
        );
    }

    // Track B — Modern NVIDIA Open-Kernel (RTX 20-50 & GTX 16xx)
    y = draw_live_subhead(
        ctx.surf,
        ctx.text,
        pal,
        x,
        y,
        w,
        ph,
        crate::l10n::tr_for(loc, "Modern NVIDIA Open-Kernel (RTX 20–50 & GTX 16xx)"),
        scale,
    );
    if gd.legacy_nvidia_only() {
        y = draw_status_banner(
            ctx.surf,
            ctx.text,
            ctx.at,
            x,
            y,
            w,
            ph,
            crate::l10n::tr_for(
                loc,
                "Not compatible with GTX 900/10xx — use Pre-1600 Proprietary below (open kernel modules require Turing GTX 16xx or RTX 20-series+).",
            ),
            pal.err,
            scale,
        );
    }
    if gd.boot_tracks.track_595_ready {
        let armed_595 = gd.boot_tracks.next_boot_track == "595";
        let active_595 = gd.boot_tracks.active_track == "595";
        let desc = format!(
            "Canonical-signed {} track on 7.0.0-48-generic · works with Secure Boot ON or OFF (one-shot boot).",
            if gd.boot_tracks.track_595_version.is_empty() { "595" } else { gd.boot_tracks.track_595_version.as_str() }
        );
        y = ctx.track_card(
            (x, y, w),
            "595 Secure Boot Track",
            Some((if active_595 { "Active" } else { "Secure Boot OK" }, active_595)),
            &desc,
            Some((
                "live:gpudrv_boot:595",
                if armed_595 { "Armed for Next Boot" } else { "Boot 595 Track (One-Shot)" },
                false,
                !busy && gd.boot_tracks.available && !armed_595,
            )),
        );
    }
    if let Some(br) = gpu_drivers::resolve_selected_branch(
        &gd.open_branches,
        view.gpu_drv_open_pkg,
        gd.installed_branch.as_deref(),
    ) {
        let is_inst = gd.installed_branch.as_deref() == Some(br.branch.as_str());
        let legacy_only = gd.legacy_nvidia_only();
        let status_key = gpu_drivers::branch_status_key(
            br,
            gd.installed_branch.as_deref(),
            true,
            legacy_only,
        );
        let badge = (crate::l10n::tr_for(loc, status_key), is_inst);
        let warn_override = view.gpu_drv_confirm_legacy == Some(br.package.as_str());
        let (btn_id, btn_lbl, btn_primary, btn_enabled) = if is_inst {
            (
                format!("live:gpudrv_apt:{}", br.package),
                crate::l10n::tr_for(loc, "Active"),
                false,
                false,
            )
        } else if legacy_only {
            if !br.in_apt_cache {
                (
                    format!("live:gpudrv_apt:{}", br.package),
                    crate::l10n::tr_for(loc, "Unavailable"),
                    false,
                    false,
                )
            } else if warn_override {
                (
                    format!("live:gpudrv_apt:{}", br.package),
                    crate::l10n::tr_for(loc, "Confirm Incompatible Install"),
                    true,
                    !busy,
                )
            } else {
                (
                    format!("live:gpudrv_warn:{}", br.package),
                    crate::l10n::tr_for(loc, "Incompatible (Override)"),
                    false,
                    !busy,
                )
            }
        } else if br.in_apt_cache {
            (
                format!("live:gpudrv_apt:{}", br.package),
                crate::l10n::tr_for(loc, "Switch"),
                true,
                !busy,
            )
        } else {
            (
                format!("live:gpudrv_apt:{}", br.package),
                crate::l10n::tr_for(loc, "Unavailable"),
                false,
                false,
            )
        };
        let combo_lbl = gpu_drivers::branch_combo_label(br);
        let opts = gpu_drivers::branch_dropdown_options(
            loc,
            &gd.open_branches,
            gd.installed_branch.as_deref(),
            true,
            legacy_only,
        );
        y = ctx.track_branch_card(
            (x, y, w),
            BranchCardSpec {
                title: crate::l10n::tr_for(loc, "Open-Kernel NVIDIA (RTX 20–50 & GTX 16xx)"),
                subtitle: crate::l10n::tr_for(
                    loc,
                    "Open-kernel driver branch for Turing GTX 16xx and RTX 20–50 series",
                ),
                badge,
                choice_id: "choice:live_gpudrv_open_branch",
                combo_label: &combo_lbl,
                btn_id: &btn_id,
                btn_label: btn_lbl,
                btn_primary,
                btn_enabled,
            },
            &opts,
        );
    }

    // Track C — Pre-1600 GTX & Stable Proprietary NVIDIA
    y = draw_live_subhead(
        ctx.surf,
        ctx.text,
        pal,
        x,
        y,
        w,
        ph,
        crate::l10n::tr_for(loc, "Pre-1600 GTX (900/10xx) & Stable Proprietary NVIDIA"),
        scale,
    );
    if let Some(br) = gpu_drivers::resolve_selected_branch(
        &gd.proprietary_branches,
        view.gpu_drv_prop_pkg,
        gd.installed_branch.as_deref(),
    ) {
        let is_inst = gd.installed_branch.as_deref() == Some(br.branch.as_str());
        let status_key = gpu_drivers::branch_status_key(
            br,
            gd.installed_branch.as_deref(),
            false,
            gd.legacy_nvidia_only(),
        );
        let badge = (crate::l10n::tr_for(loc, status_key), is_inst);
        let (btn_lbl, btn_primary, btn_enabled) = if is_inst {
            (crate::l10n::tr_for(loc, "Active"), false, false)
        } else if br.in_apt_cache {
            (
                crate::l10n::tr_for(loc, "Switch"),
                gd.legacy_nvidia_only(),
                !busy,
            )
        } else {
            (crate::l10n::tr_for(loc, "Unavailable"), false, false)
        };
        let btn_id = format!("live:gpudrv_apt:{}", br.package);
        let combo_lbl = gpu_drivers::branch_combo_label(br);
        let opts = gpu_drivers::branch_dropdown_options(
            loc,
            &gd.proprietary_branches,
            gd.installed_branch.as_deref(),
            false,
            gd.legacy_nvidia_only(),
        );
        y = ctx.track_branch_card(
            (x, y, w),
            BranchCardSpec {
                title: crate::l10n::tr_for(loc, "Proprietary NVIDIA (Pre-1600 GTX & Legacy)"),
                subtitle: crate::l10n::tr_for(
                    loc,
                    "Closed-kernel driver branch for GTX 900/10xx or stable fallback",
                ),
                badge,
                choice_id: "choice:live_gpudrv_prop_branch",
                combo_label: &combo_lbl,
                btn_id: &btn_id,
                btn_label: btn_lbl,
                btn_primary,
                btn_enabled,
            },
            &opts,
        );
    }

    // Track D — Mesa / Open-Source (AMD, Intel, Nouveau)
    y = draw_live_subhead(
        ctx.surf,
        ctx.text,
        pal,
        x,
        y,
        w,
        ph,
        "Mesa / Open-Source (AMD, Intel, Nouveau)",
        scale,
    );
    let has_nv_pkgs = !gd.removable_nvidia_packages().is_empty();
    let mesa_active = !has_nv_pkgs
        && (gd.adapters.iter().any(|a| matches!(a.vendor, GpuVendor::Amd | GpuVendor::Intel))
            || gd.active_driver == "nouveau");
    let mesa_badge = if mesa_active {
        Some(("Active", true))
    } else if !has_nv_pkgs {
        Some(("Clean", false))
    } else {
        Some(("Clean GPU Swap", false))
    };
    let mesa_desc = if has_nv_pkgs {
        format!(
            "Removes {} installed NVIDIA package(s) cleanly and falls back to Mesa / amdgpu / i915 / xe / nouveau. Never touches Mesa or Xorg core.",
            gd.removable_nvidia_packages().len()
        )
    } else {
        "Open-source Mesa stack is active with no NVIDIA driver packages installed.".to_string()
    };
    y = ctx.track_card(
        (x, y, w),
        "Switch to Mesa & Clean NVIDIA",
        mesa_badge,
        &mesa_desc,
        Some((
            "live:gpudrv_mesa",
            if has_nv_pkgs { "Switch to Mesa & Clean NVIDIA" } else { "Mesa Active" },
            false,
            !busy && has_nv_pkgs,
        )),
    );

    draw_action_row(
        ctx.surf,
        ctx.text,
        ctx.hits,
        ctx.at,
        ctx.view,
        x,
        y + ctx.s(4),
        w,
        ph,
        &[("live:gpudrv_refresh", "Refresh", false, !busy)],
        scale,
    )
}

/// Settings → System → Performance → CPU Clocks & Downclock Control.
#[allow(clippy::too_many_arguments)]
fn draw_cpu_clocks(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    sliders: &mut Vec<SliderTrack>,
    pal: &Palette,
    at: &AdvTheme,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    use crate::cpu_clocks::{CpuDraft, CpuMode};
    let loc = crate::l10n::view_locale(view.active_locale);
    let Some(cc) = view.cpu_clocks else {
        return draw_loading_card(
            surf, text, at, x, y, w, ph,
            crate::l10n::tr_for(loc, "Reading CPU clocks (helper / sysfs)…"),
            scale,
        );
    };
    y = draw_kv_card(surf, text, at, x, y, w, ph, &crate::l10n::tr_cpu_telemetry_rows(loc, cc), scale);
    let c = &cc.info;
    if !c.available {
        return draw_action_row(
            surf, text, hits, at, view, x, y, w, ph,
            &[("live:cpuclk_refresh", crate::l10n::tr_for(loc, "Refresh"), false, !view.cpu_busy)],
            scale,
        );
    }
    let d = view.cpu_draft.cloned().unwrap_or_else(|| CpuDraft::from_info(c));
    let (floor, cap, gov, epp, turbo) = d.resolve(c);

    y = draw_live_subhead(surf, text, pal, x, y, w, ph, crate::l10n::tr_for(loc, "CPU Downclock Presets"), scale);
    let pills: Vec<(String, String, bool)> = CpuMode::ALL
        .iter()
        .map(|m| {
            (
                format!("live:cpuclk_mode:{}", m.as_str()),
                crate::l10n::tr_cpu_mode_btn(loc, *m).to_string(),
                d.mode == *m,
            )
        })
        .collect();
    y = draw_live_pill_row(surf, text, hits, at, view, x, y, w, ph, &pills, scale);
    let note = crate::l10n::tr_cpu_note(loc, d.mode, floor, cap);
    y = draw_wrapped_dim(surf, text, x, y, w, ph, &note, 13.0, pal.dim, scale);

    let (lo, hi) = (i64::from(c.hw_min_mhz), i64::from(c.hw_max_mhz));
    let floor_lbl = crate::l10n::format_mhz(loc, floor);
    y = draw_live_slider_row(
        surf, text, hits, sliders, pal, x, y, w, ph,
        "live_cpuclk_floor",
        crate::l10n::tr_for(loc, "Minimum clock floor"),
        i64::from(floor), lo, hi, 1, &floor_lbl, "", scale,
    );
    y = draw_nudge_row(
        surf, text, hits, at, view, x, y, ph,
        ("live:cpuclk_floor_dec", crate::l10n::tr_for(loc, "−100 MHz")),
        &floor_lbl,
        ("live:cpuclk_floor_inc", crate::l10n::tr_for(loc, "+100 MHz")),
        scale,
    );
    let cap_lbl = crate::l10n::format_mhz(loc, cap);
    y = draw_live_slider_row(
        surf, text, hits, sliders, pal, x, y, w, ph,
        "live_cpuclk_cap",
        crate::l10n::tr_for(loc, "Maximum clock cap"),
        i64::from(cap), lo, hi, 1, &cap_lbl, "", scale,
    );
    y = draw_nudge_row(
        surf, text, hits, at, view, x, y, ph,
        ("live:cpuclk_cap_dec", crate::l10n::tr_for(loc, "−100 MHz")),
        &cap_lbl,
        ("live:cpuclk_cap_inc", crate::l10n::tr_for(loc, "+100 MHz")),
        scale,
    );
    if c.turbo_supported {
        y = draw_live_toggle_block(
            surf, text, hits, pal, loc, x, y, w, ph,
            "live:cpuclk_turbo",
            crate::l10n::tr_for(loc, "Turbo Boost"),
            turbo,
            crate::l10n::tr_for(loc, "Lets the cores run above their base clock when there is thermal headroom."),
            None,
            view.show_details,
            scale,
        );
    }
    if d.mode == CpuMode::Custom {
        if !c.available_governors.is_empty() {
            y = draw_live_subhead(surf, text, pal, x, y, w, ph, crate::l10n::tr_for(loc, "Governor"), scale);
            let pills: Vec<(String, String, bool)> =
                c.available_governors.iter().map(|g| (format!("live:cpuclk_gov:{g}"), g.clone(), *g == gov)).collect();
            y = draw_live_pill_row(surf, text, hits, at, view, x, y, w, ph, &pills, scale);
        }
        if !c.available_epp.is_empty() {
            y = draw_live_subhead(
                surf, text, pal, x, y, w, ph,
                crate::l10n::tr_for(loc, "Energy Performance Preference (EPP)"),
                scale,
            );
            let pills: Vec<(String, String, bool)> =
                c.available_epp.iter().map(|e| (format!("live:cpuclk_epp:{e}"), e.clone(), *e == epp)).collect();
            y = draw_live_pill_row(surf, text, hits, at, view, x, y, w, ph, &pills, scale);
        }
    } else {
        let sum_note = crate::l10n::format_cpu_summary_note(loc, &gov, &epp);
        y = draw_wrapped_dim(surf, text, x, y, w, ph, &sum_note, 13.0, pal.dim, scale);
    }
    y = draw_live_toggle_block(
        surf, text, hits, pal, loc, x, y, w, ph,
        "live:cpuclk_persist",
        crate::l10n::tr_for(loc, "Apply at boot (AC power only — skips automatically on laptop battery)"),
        d.persist,
        "",
        Some(crate::l10n::tr_for(
            loc,
            "Stored by the helper (io.github.nfuaos.Gpu1.SetCpuClockPolicy) as a boot step.",
        )),
        view.show_details,
        scale,
    );
    let can_write = cc.can_write() && !view.cpu_busy;
    y = draw_action_row(
        surf, text, hits, at, view, x, y, w, ph,
        &[
            ("live:cpuclk_apply", crate::l10n::tr_for(loc, "Apply CPU Clocks"), d.differs(c), can_write),
            ("live:cpuclk_reset", crate::l10n::tr_for(loc, "Reset to Stock"), false, can_write),
            ("live:cpuclk_refresh", crate::l10n::tr_for(loc, "Refresh"), false, !view.cpu_busy),
        ],
        scale,
    );
    if !cc.can_write() {
        y = draw_status_banner(
            surf, text, at, x, y, w, ph,
            crate::l10n::tr_for(
                loc,
                "Read-only: the helper (io.github.nfuaos.Gpu1) does not offer CPU clock control yet. Live numbers come straight from sysfs.",
            ),
            at.warn,
            scale,
        );
    }
    if view.cpu_busy {
        y = draw_status_banner(
            surf, text, at, x, y, w, ph,
            crate::l10n::tr_for(
                loc,
                "Applying CPU clocks… confirm the password prompt (Polkit) if one appears.",
            ),
            at.accent,
            scale,
        );
    } else if let Some((ok, msg)) = view.cpu_result {
        let translated = crate::l10n::translate_backend_message(loc, msg);
        y = draw_status_banner(surf, text, at, x, y, w, ph, &translated, if *ok { at.ok } else { at.err }, scale);
    }
    y
}

/// Dispatch rendering for all live system-backed custom widgets.
#[allow(clippy::too_many_arguments)]
pub fn render_live_custom(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    sliders: &mut Vec<SliderTrack>,
    lang_sb: &mut Option<VScrollbar>,
    text_boxes: &mut Vec<crate::render::TextBoxGeom>,
    pal: &Palette,
    view: &RenderView<'_>,
    kind: CustomKind,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    let loc = crate::l10n::view_locale(view.active_locale);
    let at = AdvTheme::from_view(pal, view, scale);

    match kind {
        CustomKind::MouseControls => {
            let Some(m) = view.mouse_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Loading mouse and scroll settings…"),
                    scale,
                );
            };
            let primary_lbl = crate::l10n::tr_for(loc, if m.left_handed { "Right" } else { "Left" });
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_mouse_primary",
                crate::l10n::tr_for(loc, "Select your primary button"),
                primary_lbl,
                crate::l10n::tr_for(loc, "Switches the primary and secondary mouse buttons right away."),
                scale,
            );

            let spd_lbl = crate::l10n::format_mouse_speed_val(loc, m.notch, m.speed, m.adaptive_profile);
            y = draw_live_slider_row(
                surf, text, hits, sliders, pal, x, y, w, ph,
                "live_mouse_speed",
                crate::l10n::tr_for(loc, "Cursor speed"),
                m.notch,
                1,
                sys_backends::MOUSE_NOTCHES,
                1,
                &spd_lbl,
                crate::l10n::tr_for(loc, "Adjusts how fast the mouse pointer moves across the screen."),
                scale,
            );

            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:mouse_middle_paste",
                crate::l10n::tr_for(loc, "Middle-click paste"),
                m.middle_paste,
                crate::l10n::tr_for(loc, "Off: middle-click does not paste highlighted text into terminals or apps."),
                Some(crate::l10n::tr_for(
                    loc,
                    "Stored in: session XSETTINGS Gtk/EnablePrimaryPaste + ~/.config/gtk-3.0 and gtk-4.0 settings.ini",
                )),
                view.show_details,
                scale,
            );

            // Scroll wheel section (nfua-scroll)
            let (ha, _, hlh) = text.line_metrics(18.0, scale, FontRole::UiRegular);
            y += s(8);
            if vis(y, hlh) {
                surf.draw_text(
                    text,
                    x,
                    y + ha,
                    x + w,
                    crate::l10n::tr_for(loc, "Scroll wheel (nfua-scroll)"),
                    18.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            y += hlh + s(4);
            if !m.scroll_status.is_empty() {
                let st_txt = crate::l10n::tr_scroll_status(loc, &m.scroll_status);
                y = draw_wrapped_dim(surf, text, x, y, w, ph, &st_txt, 13.0, pal.dim, scale);
            }

            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:scroll_enabled",
                crate::l10n::tr_for(loc, "Enable custom wheel scroll scaling"),
                m.scroll_enabled,
                crate::l10n::tr_for(loc, "When on, nfua-scroll scales each mouse wheel notch by the line count below."),
                Some(crate::l10n::tr_for(loc, "Applied via: nfua-scroll --enable | --disable")),
                view.show_details,
                scale,
            );

            let lines_lbl = crate::l10n::format_scroll_lines(loc, m.scroll_lines);
            y = draw_live_slider_row(
                surf, text, hits, sliders, pal, x, y, w, ph,
                "live_scroll_lines",
                crate::l10n::tr_for(loc, "Choose how many lines to scroll each time"),
                m.scroll_lines,
                1,
                10,
                1,
                &lines_lbl,
                crate::l10n::tr_for(loc, "Applied immediately via nfua-scroll --set lines=N."),
                scale,
            );

            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:scroll_mod_once",
                crate::l10n::tr_for(loc, "One step per notch while holding Ctrl / Alt / Shift"),
                m.scroll_modifier_once,
                crate::l10n::tr_for(loc, "Keeps Ctrl+wheel zoom and Shift+wheel stepping precise (1 notch = 1 step)."),
                Some(crate::l10n::tr_for(loc, "Applied via: nfua-scroll --set modifier_once=true|false")),
                view.show_details,
                scale,
            );

            if !m.mouse_names.is_empty() {
                let rows = vec![(crate::l10n::tr_for(loc, "Detected pointer(s)"), m.mouse_names.join(", "))];
                y = draw_kv_card(surf, text, &at, x, y + s(4), w, ph, &rows, scale);
            }
            y
        }

        CustomKind::UpdateAutoOptions => {
            let Some(ua) = view.update_auto else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Checking automatic update settings…"),
                    scale,
                );
            };
            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:upd_auto_toggle",
                crate::l10n::tr_for(loc, "Enable automatic updates"),
                ua.enabled,
                crate::l10n::tr_for(
                    loc,
                    "Waits automatically during Game Mode, battery power, or metered connections.",
                ),
                Some(crate::l10n::tr_for(loc, "Backed by: nfua-install --updates auto on|off")),
                view.show_details,
                scale,
            );

            let sched_lbl = crate::l10n::tr_for(
                loc,
                if ua.schedule == "weekly" { "Once a week" } else { "Every day" },
            );
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_upd_schedule",
                crate::l10n::tr_for(loc, "How often"),
                sched_lbl,
                "",
                scale,
            );

            if ua.schedule == "weekly" {
                let days = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
                let day_en = days.get(ua.day.clamp(0, 6) as usize).copied().unwrap_or("Monday");
                y = draw_live_combo_row(
                    surf, text, hits, pal, &at, view, x, y, w, ph,
                    "live_upd_day",
                    crate::l10n::tr_for(loc, "Day (weekly)"),
                    crate::l10n::tr_for(loc, day_en),
                    "",
                    scale,
                );
            }

            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_upd_time",
                crate::l10n::tr_for(loc, "Time"),
                &ua.time,
                crate::l10n::tr_for(
                    loc,
                    "Local time for daily or weekly scheduled checks.",
                ),
                scale,
            );

            let what_lbl = crate::l10n::tr_for(
                loc,
                if ua.what == "all" { "All updates" } else { "Security updates only" },
            );
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_upd_what",
                crate::l10n::tr_for(loc, "What to include"),
                what_lbl,
                "",
                scale,
            );

            let mode_lbl = crate::l10n::tr_for(
                loc,
                if ua.mode == "install" { "Check and install" } else { "Check and tell me" },
            );
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_upd_mode",
                crate::l10n::tr_for(loc, "Then"),
                mode_lbl,
                "",
                scale,
            );

            // Advanced APT::Periodic & release upgrade status card
            let periodic = view
                .updates
                .map(|u| u.apt_periodic_summary.clone())
                .unwrap_or_else(|| crate::l10n::tr_for(loc, "Reading…").into());
            let prompt = view
                .updates
                .map(|u| u.release_upgrade_prompt.clone())
                .unwrap_or_else(|| "never".into());
            let prompt_tr = if prompt == "never" {
                crate::l10n::tr_for(loc, "never").to_string()
            } else {
                prompt
            };
            let rows = vec![
                (crate::l10n::tr_for(loc, "APT::Periodic switches"), periodic),
                (
                    crate::l10n::tr_for(loc, "Release upgrade prompt"),
                    format!("{prompt_tr} ({})", crate::l10n::tr_for(loc, "manual only")),
                ),
                (
                    crate::l10n::tr_for(loc, "Auto-update timer"),
                    crate::l10n::tr_for(
                        loc,
                        if ua.installed { "Installed" } else { "Not installed (manual)" },
                    )
                    .into(),
                ),
            ];
            draw_kv_card(surf, text, &at, x, y + s(4), w, ph, &rows, scale)
        }

        CustomKind::DisplayBrightness => {
            let Some(br) = view.brightness else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading display brightness…"),
                    scale,
                );
            };
            let br_desc = crate::l10n::tr_brightness_label(loc, &br.label);
            if let Some(lvl) = br.level {
                let lbl = format!("{lvl}%");
                draw_live_slider_row(
                    surf, text, hits, sliders, pal, x, y, w, ph,
                    "live_disp_brightness",
                    crate::l10n::tr_for(loc, "Change brightness"),
                    lvl,
                    br.min_pct,
                    100,
                    5,
                    &lbl,
                    &br_desc,
                    scale,
                )
            } else {
                let rows = vec![(crate::l10n::tr_for(loc, "Monitor brightness"), br_desc.into_owned())];
                y = draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);
                // Not reported at all: no slider (it would drive nothing from a made-up 80%).
                if !br.has_target() {
                    return y;
                }
                // A DDC/CI bus or panel is known but its level could not be read: a slider that
                // sends to it, starting at 80%.
                draw_live_slider_row(
                    surf, text, hits, sliders, pal, x, y, w, ph,
                    "live_disp_brightness",
                    crate::l10n::tr_for(loc, "Set monitor brightness (DDC/CI)"),
                    80,
                    0,
                    100,
                    5,
                    crate::l10n::tr_for(loc, "DDC/CI"),
                    crate::l10n::tr_for(
                        loc,
                        "Sends brightness via brightness-toggle / nfua-osd when DDC/CI is available.",
                    ),
                    scale,
                )
            }
        }

        CustomKind::DisplayVrrAndGpu => {
            let Some(info) = view.adv_display else {
                return y;
            };
            if info.vrr_supported {
                let vrr_det = crate::l10n::tr_for(
                    loc,
                    if info.xorg_vrr_blocked {
                        "Stored in: X server state (blocked at startup by xorg.conf.d) · Applied by: gsync on | off"
                    } else {
                        "Stored in: X server / display driver VRR state · Applied at once"
                    },
                );
                y = draw_live_toggle_block(
                    surf, text, hits, pal, loc, x, y, w, ph,
                    "advdisp:toggle_vrr",
                    crate::l10n::tr_for(loc, "Variable refresh rate (Adaptive-Sync / VRR)"),
                    info.vrr_on,
                    crate::l10n::tr_for(
                        loc,
                        "Match your monitor OSD setting. Tip: on uncomposited Linux with stable high FPS, keeping VRR Off (here and in your monitor OSD) usually feels just as smooth with the lowest possible input lag.",
                    ),
                    Some(vrr_det),
                    view.show_details,
                    scale,
                );
            }

            y
        }

        CustomKind::DisplayMultiMonitorSync => {
            draw_display_multimon_sync(surf, text, hits, pal, &at, view, x, y, w, ph, scale)
        }

        CustomKind::GpuTuning => draw_gpu_tuning(surf, text, hits, sliders, pal, &at, view, x, y, w, ph, scale),
        CustomKind::GpuDrivers => draw_gpu_drivers(
            DrvCtx { surf, text, hits, at: &at, view, ph, scale },
            pal,
            (x, y, w),
        ),
        CustomKind::PerfCpuClocks => draw_cpu_clocks(surf, text, hits, sliders, pal, &at, view, x, y, w, ph, scale),

        CustomKind::SoundControls => {
            let Some(snd) = view.sound_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading PipeWire / PulseAudio devices (pactl)…"),
                    scale,
                );
            };
            if !snd.error.is_empty() {
                let rows = vec![(
                    crate::l10n::tr_for(loc, "Audio server"),
                    crate::l10n::translate_backend_message(loc, &snd.error).into_owned(),
                )];
                return draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);
            }

            // Output section
            let out_cur = snd.current_output();
            let out_title = out_cur
                .map(|d| d.title.as_str())
                .unwrap_or_else(|| crate::l10n::tr_for(loc, "No output devices found"));
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_sound_out_dev",
                crate::l10n::tr_for(loc, "Choose your output device"),
                out_title,
                if !snd.server.is_empty() { &snd.server } else { "" },
                scale,
            );
            if let Some(od) = out_cur {
                let vlbl = if od.mute {
                    format!("{}% ({})", od.volume, crate::l10n::tr_for(loc, "Muted"))
                } else {
                    format!("{}%", od.volume)
                };
                y = draw_live_slider_row(
                    surf, text, hits, sliders, pal, x, y, w, ph,
                    "live_sound_out_vol",
                    crate::l10n::tr_for(loc, "Master volume"),
                    od.volume,
                    0,
                    100,
                    2,
                    &vlbl,
                    "",
                    scale,
                );
                y = draw_live_toggle_block(
                    surf, text, hits, pal, loc, x, y, w, ph,
                    "live:sound_out_mute",
                    crate::l10n::tr_for(loc, "Mute output"),
                    od.mute,
                    crate::l10n::tr_for(loc, "Mutes the active default playback sink via pactl set-sink-mute."),
                    None,
                    false,
                    scale,
                );
            }

            // Input section
            let (ha, _, hlh) = text.line_metrics(18.0, scale, FontRole::UiRegular);
            y += s(8);
            if vis(y, hlh) {
                surf.draw_text(
                    text,
                    x,
                    y + ha,
                    x + w,
                    crate::l10n::tr_for(loc, "Input"),
                    18.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            y += hlh + s(4);
            let in_cur = snd.current_input();
            let in_title = in_cur
                .map(|d| d.title.as_str())
                .unwrap_or_else(|| crate::l10n::tr_for(loc, "No input devices found"));
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_sound_in_dev",
                crate::l10n::tr_for(loc, "Choose your input device"),
                in_title,
                "",
                scale,
            );
            if let Some(id) = in_cur {
                let vlbl = if id.mute {
                    format!("{}% ({})", id.volume, crate::l10n::tr_for(loc, "Muted"))
                } else {
                    format!("{}%", id.volume)
                };
                y = draw_live_slider_row(
                    surf, text, hits, sliders, pal, x, y, w, ph,
                    "live_sound_in_vol",
                    crate::l10n::tr_for(loc, "Input volume"),
                    id.volume,
                    0,
                    100,
                    2,
                    &vlbl,
                    "",
                    scale,
                );
                y = draw_live_toggle_block(
                    surf, text, hits, pal, loc, x, y, w, ph,
                    "live:sound_in_mute",
                    crate::l10n::tr_for(loc, "Mute microphone"),
                    id.mute,
                    crate::l10n::tr_for(loc, "Mutes the active default recording source via pactl set-source-mute."),
                    None,
                    false,
                    scale,
                );
            }
            y
        }

        CustomKind::VisualEffectsLive => {
            let Some(vfx) = view.vfx_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Loading visual effects settings…"),
                    scale,
                );
            };
            if vfx.own_wm {
                let rows = vec![(
                    crate::l10n::tr_for(loc, "Window contents"),
                    crate::l10n::tr_for(loc, "Always shown while moving and resizing (NFUA window manager)").into(),
                )];
                return draw_kv_card(surf, text, &at, x, y + s(4), w, ph, &rows, scale);
            }
            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:vfx_drag",
                crate::l10n::tr_for(loc, "Show window contents while dragging"),
                vfx.show_drag,
                crate::l10n::tr_for(loc, "Keep windows visible instead of showing an outline while moving them."),
                Some(crate::l10n::tr_for(loc, "Stored in: xfconf xfwm4 /general/box_move")),
                view.show_details,
                scale,
            );
            draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:vfx_resize",
                crate::l10n::tr_for(loc, "Show window contents while resizing"),
                vfx.show_resize,
                crate::l10n::tr_for(loc, "Keep windows visible instead of showing an outline while resizing them."),
                Some(crate::l10n::tr_for(loc, "Stored in: xfconf xfwm4 /general/box_resize")),
                view.show_details,
                scale,
            )
        }

        CustomKind::A11yVisionLive => {
            draw_a11y_vision_page(surf, text, hits, sliders, pal, &at, view, x, y, w, ph, scale)
        }

        CustomKind::A11yKeyboardLive => {
            let Some(ak) = view.a11y_kb_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Loading keyboard accessibility settings…"),
                    scale,
                );
            };
            let nfua = !ak.until_sign_out && !sys_backends::xfconf_in_use();
            let stored = |xfconf_key: &'static str| {
                Some(crate::l10n::tr_for(
                    loc,
                    if ak.until_sign_out {
                        "Set in the X server (XKB) until you sign out"
                    } else if nfua {
                        "Stored in: ~/.config/nfua/session/config.json (a11y_…)"
                    } else {
                        xfconf_key
                    },
                ))
            };
            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:a11y_sticky",
                crate::l10n::tr_for(loc, "Sticky Keys (press modifier keys one at a time)"),
                ak.sticky_keys,
                crate::l10n::tr_for(loc, "Press Shift, Ctrl, or Alt one key at a time instead of holding them together."),
                stored("Stored in: xfconf accessibility /StickyKeys"),
                view.show_details,
                scale,
            );
            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:a11y_slow",
                crate::l10n::tr_for(loc, "Slow Keys"),
                ak.slow_keys,
                crate::l10n::tr_for(loc, "Requires holding a key briefly before it registers to prevent accidental presses."),
                stored("Stored in: xfconf accessibility /SlowKeys"),
                view.show_details,
                scale,
            );
            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:a11y_bounce",
                crate::l10n::tr_for(loc, "Bounce Keys"),
                ak.bounce_keys,
                crate::l10n::tr_for(loc, "Ignores fast accidental duplicate key presses."),
                stored("Stored in: xfconf accessibility /BounceKeys"),
                view.show_details,
                scale,
            );
            draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:a11y_mouse",
                crate::l10n::tr_for(loc, "Mouse Keys (move pointer with keypad)"),
                ak.mouse_keys,
                crate::l10n::tr_for(loc, "Lets the numeric keypad move the mouse cursor."),
                stored("Stored in: xfconf accessibility /MouseKeys"),
                view.show_details,
                scale,
            )
        }

        CustomKind::AutoPlayToggle => {
            let tb_path = crate::sysdata::taskbar_cfg_path();
            let cur = backends::read_dotted(&tb_path, "drives.autoplay")
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "ask".into());
            let is_on = cur != "nothing";
            draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:autoplay_toggle",
                crate::l10n::tr_for(loc, "Use AutoPlay for all media and devices"),
                is_on,
                crate::l10n::tr_for(loc, "Off sets drives.autoplay to \"nothing\"; On restores \"ask\"."),
                Some(crate::l10n::tr_for(
                    loc,
                    "Stored in: ~/.config/nfua/taskbar/config.json → drives.autoplay",
                )),
                view.show_details,
                scale,
            )
        }

        CustomKind::BatteryLive => {
            let Some(bat) = view.battery_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading /sys/class/power_supply…"),
                    scale,
                );
            };
            if !bat.present {
                let rows = vec![(
                    crate::l10n::tr_for(loc, "Battery"),
                    crate::l10n::tr_for(loc, "No system battery detected on this computer.").into(),
                )];
                return draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);
            }
            let rows = crate::l10n::tr_battery_rows(loc, bat);
            y = draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);

            if let Some(saver) = bat.saver_on {
                y = draw_live_toggle_block(
                    surf, text, hits, pal, loc, x, y, w, ph,
                    "live:bat_saver",
                    crate::l10n::tr_for(loc, "Battery saver"),
                    saver,
                    crate::l10n::tr_for(
                        loc,
                        "Lowers power consumption via power-profiles-daemon (powerprofilesctl set power-saver / balanced).",
                    ),
                    Some(crate::l10n::tr_for(loc, "Applied via: powerprofilesctl set power-saver")),
                    view.show_details,
                    scale,
                );
            }
            if !bat.charge_limit_choices.is_empty() {
                let cur_s = bat
                    .charge_limit_current
                    .map(|p| {
                        if p == 100 {
                            crate::l10n::tr_for(loc, "100% (no limit)").to_string()
                        } else if p == 80 {
                            crate::l10n::tr_for(loc, "80% (recommended)").to_string()
                        } else {
                            format!("{p}%")
                        }
                    })
                    .unwrap_or_else(|| crate::l10n::tr_for(loc, "Unknown").into());
                y = draw_live_combo_row(
                    surf, text, hits, pal, &at, view, x, y, w, ph,
                    "live_bat_charge_limit",
                    crate::l10n::tr_for(loc, "Stop charging at (charge limit)"),
                    &cur_s,
                    crate::l10n::tr_for(
                        loc,
                        "Preserves long-term battery capacity via io.github.nfuaos.ChargeLimit1.",
                    ),
                    scale,
                );
            }
            y
        }

        CustomKind::LaptopLive => {
            let Some(lt) = view.laptop_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Detecting laptop drivers (/sys/devices/platform, /sys/class/powercap)…"),
                    scale,
                );
            };
            let model = [lt.vendor.as_str(), lt.product.as_str()]
                .iter()
                .filter(|t| !t.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" · ");
            let caps = lt.capabilities();
            let mut rows = vec![
                (
                    crate::l10n::tr_for(loc, "Model"),
                    if model.is_empty() {
                        crate::l10n::tr_for(loc, "Not reported").to_string()
                    } else {
                        model
                    },
                ),
                (
                    crate::l10n::tr_for(loc, "Detected controls"),
                    if caps.is_empty() {
                        crate::l10n::tr_for(loc, "None").to_string()
                    } else {
                        crate::l10n::tr_laptop_caps(loc, &caps)
                    },
                ),
            ];
            if !lt.is_laptop || !lt.has_controls() {
                rows.push((
                    crate::l10n::tr_for(loc, "Laptop"),
                    crate::l10n::tr_for(loc, "This computer does not report laptop battery or vendor controls.").into(),
                ));
            }
            y = draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);

            if lt.fan.supported {
                y = draw_live_subhead(
                    surf, text, pal, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Cooling & fan profile"),
                    scale,
                );
                let drv_lbl = crate::l10n::tr_laptop_fan_label(loc, &lt.fan.label);
                let drv_line = crate::l10n::format_driver_line(loc, &drv_lbl);
                y = draw_wrapped_dim(surf, text, x, y, w, ph, &drv_line, 13.0, pal.dim, scale);
                let items: Vec<(String, String, bool)> = lt
                    .fan
                    .choices
                    .iter()
                    .map(|c| {
                        (
                            format!("live:laptop_fan:{}", c.id),
                            crate::l10n::tr_laptop_fan_choice(loc, &c.label).into_owned(),
                            c.id == lt.fan.current,
                        )
                    })
                    .collect();
                y = draw_live_pill_row(surf, text, hits, &at, view, x, y, w, ph, &items, scale);
            }

            let cpu = &lt.cpu_power;
            if cpu.supported {
                y = draw_live_subhead(
                    surf, text, pal, x, y, w, ph,
                    crate::l10n::tr_for(loc, "CPU power limit (max performance)"),
                    scale,
                );
                let max = cpu.max_watts.unwrap_or(28);
                let status = crate::l10n::tr_laptop_cpu_status(
                    loc,
                    cpu.unlocked,
                    max,
                    cpu.pl1_watts,
                    cpu.thermald_installed,
                    cpu.thermald_active,
                );
                y = draw_live_toggle_block(
                    surf, text, hits, pal, loc, x, y, w, ph,
                    "live:laptop_cpu",
                    crate::l10n::tr_for(loc, "Unlock manufacturer CPU power throttle (PL1)"),
                    cpu.unlocked,
                    &status,
                    Some(crate::l10n::tr_for(
                        loc,
                        if cpu.mmio_present {
                            "Applied via: /sys/class/powercap/intel-rapl-mmio:0 (+ intel-rapl:0, never lowered) and a boot unit"
                        } else {
                            "Applied via: /sys/class/powercap/intel-rapl:0 and a boot unit"
                        },
                    )),
                    view.show_details,
                    scale,
                );
                y = draw_wrapped_dim(
                    surf, text, x, y - s(4), w, ph,
                    crate::l10n::tr_for(
                        loc,
                        "Pauses the conservative thermal daemon and raises the CPU wattage cap to the processor's rated TDP for higher sustained gaming performance. Fans run louder and the chassis gets warmer; hardware thermal protection (~100°C) stays active.",
                    ),
                    12.5, pal.dim, scale,
                ) + s(4);
            }

            let cl = &lt.charge_limit;
            if cl.supported {
                y = draw_live_subhead(
                    surf, text, pal, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Battery charge limit"),
                    scale,
                );
                let now = crate::l10n::format_laptop_charge_now(loc, cl.percent);
                y = draw_wrapped_dim(surf, text, x, y, w, ph, &now, 13.0, pal.dim, scale);
                let items: Vec<(String, String, bool)> = cl
                    .choices
                    .iter()
                    .map(|&p| {
                        let lbl = match (p, cl.kind.as_str()) {
                            (100, _) => crate::l10n::tr_for(loc, "100% (full)").to_string(),
                            (60, "ideapad-acpi") => crate::l10n::tr_for(loc, "~60% (conservation)").to_string(),
                            (80, _) => crate::l10n::tr_for(loc, "80% (recommended)").to_string(),
                            _ => format!("{p}%"),
                        };
                        (format!("live:laptop_charge:{p}"), lbl, cl.percent == Some(p))
                    })
                    .collect();
                y = draw_live_pill_row(surf, text, hits, &at, view, x, y, w, ph, &items, scale);
                y = draw_wrapped_dim(
                    surf, text, x, y - s(4), w, ph,
                    crate::l10n::tr_for(
                        loc,
                        "Keeping the battery below full most of the time slows its wear. Kept for every start.",
                    ),
                    12.5, pal.dim, scale,
                ) + s(4);
            }

            let psr = &lt.intel_psr;
            if psr.supported {
                y = draw_live_subhead(
                    surf, text, pal, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Display & graphics fixes"),
                    scale,
                );
                y = draw_live_toggle_block(
                    surf, text, hits, pal, loc, x, y, w, ph,
                    "live:laptop_psr",
                    crate::l10n::tr_for(loc, "Fix Intel laptop screen & window freezing (disable Panel Self-Refresh)"),
                    psr.disabled,
                    crate::l10n::tr_for(
                        loc,
                        "Fixes visual freezes on Intel eDP laptop displays where windows stop updating until you move the mouse (writes i915.enable_psr=0).",
                    ),
                    Some(crate::l10n::tr_for(
                        loc,
                        "Stored in: /etc/modprobe.d/99-nfua-intel-no-psr.conf (initramfs updated)",
                    )),
                    view.show_details,
                    scale,
                );
                if psr.needs_reboot {
                    let (a, _, lh) = text.line_metrics(13.5, scale, FontRole::UiBold);
                    if vis(y, lh) {
                        surf.draw_text(
                            text,
                            x,
                            y + a,
                            x + w,
                            crate::l10n::tr_for(loc, "Restart required to apply"),
                            13.5,
                            scale,
                            FontRole::UiBold,
                            pal.warn,
                        );
                    }
                    y += lh + s(8);
                }
            }

            if !lt.extras.is_empty() {
                y = draw_live_subhead(
                    surf, text, pal, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Hardware extras"),
                    scale,
                );
                for e in &lt.extras {
                    let (lbl, desc) = crate::l10n::tr_laptop_extra_text(loc, &e.label, &e.description);
                    y = draw_live_toggle_block(
                        surf, text, hits, pal, loc, x, y, w, ph,
                        &format!("live:laptop_extra:{}", e.key),
                        lbl,
                        e.enabled,
                        desc,
                        None,
                        view.show_details,
                        scale,
                    );
                }
            }
            y
        }

        CustomKind::PerfMitigations => {
            let Some(mit) = view.mitigations else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading CPU mitigations (nfua-sysprop / /proc/cmdline)…"),
                    scale,
                );
            };
            let nxt_txt = crate::l10n::format_mitigation_next(loc, mit);
            let mut rows = vec![
                (
                    crate::l10n::tr_for(loc, "Current boot"),
                    crate::l10n::tr_mitigation_label(loc, &mit.current_label).into_owned(),
                ),
                (crate::l10n::tr_for(loc, "Next boot"), nxt_txt),
                (
                    crate::l10n::tr_for(loc, "CPU vulnerabilities"),
                    crate::l10n::format_mitigation_vulns(loc, mit),
                ),
            ];
            if !mit.external_off.is_empty() {
                rows.push((
                    crate::l10n::tr_for(loc, "External GRUB override"),
                    mit.external_off.join(", "),
                ));
            }
            y = draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);

            let want_on = view.mit_draft.unwrap_or(mit.next_boot);
            let rh = s(28);
            let (ra, _, rlh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
            for (hid, lbl, sel) in [
                (
                    "live:mit_pick_on",
                    crate::l10n::tr_for(loc, "On — Safe Default (recommended)"),
                    want_on,
                ),
                (
                    "live:mit_pick_off",
                    crate::l10n::tr_for(loc, "Off — Max Performance (mitigations=off)"),
                    !want_on,
                ),
            ] {
                if vis(y, rh) {
                    draw_radio_circle(surf, x, y + (rh - s(18)) / 2, scale, sel, pal.accent, pal.groove);
                    let el = text.elide_right(lbl, (w - s(30)).max(s(60)), 14.0, scale, FontRole::UiRegular);
                    let tw = text.measure_width(&el, 14.0, scale, FontRole::UiRegular);
                    surf.draw_text(text, x + s(26), y + (rh - rlh) / 2 + ra, x + w, &el, 14.0, scale, FontRole::UiRegular, pal.text);
                    hits.push(HitRect {
                        id: hid.into(),
                        x,
                        y,
                        w: (s(32) + tw).max(s(360)).min(w),
                        h: rh,
                        cursor: CursorKind::Pointer,
                    });
                }
                y += rh + s(2);
            }
            y = draw_wrapped_dim(
                surf,
                text,
                x,
                y + s(4),
                w,
                ph,
                crate::l10n::tr_for(
                    loc,
                    "Trade-off: Mitigations guard against speculative-execution leaks (Spectre/Meltdown/MDS). Changing writes GRUB config via nfua-sysprop and applies after reboot.",
                ),
                12.5,
                pal.dim,
                scale,
            );
            let bh = s(32);
            let apply_lbl = crate::l10n::tr_for(loc, "Apply change");
            let apply_w = (text.measure_width(apply_lbl, 13.5, scale, FontRole::UiRegular) + s(28))
                .max(s(140))
                .min(w);
            if vis(y + s(6), bh) {
                let changed = want_on != mit.next_boot;
                draw_styled_btn(
                    surf,
                    text,
                    hits,
                    &at,
                    "live:mit_apply",
                    apply_lbl,
                    x,
                    y + s(6),
                    apply_w,
                    bh,
                    changed,
                    mit.has_sysprop,
                    view.hover_id,
                    scale,
                );
            }
            y + bh + s(14)
        }

        CustomKind::PerfMemoryZram => {
            let Some(mz) = view.mem_zram else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading /proc/meminfo & /sys/block/zram*…"),
                    scale,
                );
            };
            let rows = vec![
                (
                    crate::l10n::tr_for(loc, "Physical RAM"),
                    crate::l10n::format_ram_usage(loc, mz.ram_used_gb, mz.ram_total_gb, mz.ram_avail_gb),
                ),
                (
                    crate::l10n::tr_for(loc, "Swap"),
                    crate::l10n::format_swap_usage(loc, mz.swap_used_gb, mz.swap_total_gb),
                ),
                (
                    crate::l10n::tr_for(loc, "ZRAM devices"),
                    crate::l10n::format_zram_devices(loc, &mz.zram_devices),
                ),
                (
                    crate::l10n::tr_for(loc, "Kernel VM tuning"),
                    format!("vm.swappiness = {} · vm.page-cluster = {}", mz.swappiness, mz.page_cluster),
                ),
            ];
            draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale)
        }

        CustomKind::SigninAutologin => {
            let Some(acc) = view.accounts_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading automatic sign-in state (nfua-accounts)…"),
                    scale,
                );
            };
            let on = acc.autologin_on_for_me();
            let who = acc.me.as_ref().map(|m| m.username.as_str());
            let desc = crate::l10n::format_autologin_desc(loc, on, who, &acc.autologin_from);
            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:signin_autologin",
                crate::l10n::tr_for(loc, "Sign in automatically on startup"),
                on,
                &desc,
                Some(crate::l10n::tr_for(loc, "Applied via: nfua-accounts --autologin on|off <user> --yes")),
                view.show_details,
                scale,
            );
            if !acc.autologin_blockers.is_empty() {
                let blocker_txt = crate::l10n::format_autologin_blockers(loc, &acc.autologin_blockers);
                y = draw_wrapped_dim(surf, text, x, y, w, ph, &blocker_txt, 12.5, pal.warn, scale);
            }
            y
        }

        CustomKind::AccountsYourInfo => {
            let Some(acc) = view.accounts_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading account details (nfua-accounts)…"),
                    scale,
                );
            };
            let rows = if let Some(ref me) = acc.me {
                vec![
                    (crate::l10n::tr_for(loc, "Name"), me.real_name.clone()),
                    (crate::l10n::tr_for(loc, "Username"), me.username.clone()),
                    (
                        crate::l10n::tr_for(loc, "Account type"),
                        crate::l10n::format_local_account_type(loc, &me.role),
                    ),
                    (
                        crate::l10n::tr_for(loc, "Account picture"),
                        crate::l10n::tr_for(
                            loc,
                            if me.has_picture { "Custom picture set" } else { "Default avatar" },
                        )
                        .into(),
                    ),
                ]
            } else {
                vec![(
                    crate::l10n::tr_for(loc, "Account"),
                    crate::l10n::tr_for(loc, "Current user details unavailable").into(),
                )]
            };
            draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale)
        }

        CustomKind::AccountsOtherUsers => {
            let Some(acc) = view.accounts_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading local accounts (nfua-accounts)…"),
                    scale,
                );
            };
            if acc.others.is_empty() {
                let rows = vec![(
                    crate::l10n::tr_for(loc, "Other users"),
                    crate::l10n::tr_for(loc, "No other local user accounts on this PC.").into(),
                )];
                draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale)
            } else {
                let rows: Vec<(&str, String)> = acc
                    .others
                    .iter()
                    .map(|u| {
                        (
                            u.username.as_str(),
                            format!("{} · {}", u.real_name, crate::l10n::tr_account_role(loc, &u.role)),
                        )
                    })
                    .collect();
                draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale)
            }
        }

        CustomKind::DateTimeLive => {
            let Some(dt) = view.timelang_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading system clock & timezone (timedatectl)…"),
                    scale,
                );
            };
            let rows = vec![
                (crate::l10n::tr_for(loc, "Current date & time"), dt.current_time.clone()),
                (
                    crate::l10n::tr_for(loc, "Clock synchronisation"),
                    crate::l10n::tr_for(
                        loc,
                        if dt.ntp_synced {
                            "Synchronised (NTP active)"
                        } else if dt.ntp {
                            "NTP enabled (syncing)"
                        } else {
                            "Manual (NTP off)"
                        },
                    )
                    .into(),
                ),
            ];
            y = draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);

            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:dt_ntp",
                crate::l10n::tr_for(loc, "Set time automatically (NTP)"),
                dt.ntp,
                crate::l10n::tr_for(loc, "Keeps the system clock synced with network time servers via timedatectl set-ntp."),
                Some(crate::l10n::tr_for(loc, "Applied via: timedatectl set-ntp true|false")),
                view.show_details,
                scale,
            );

            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_dt_tz",
                crate::l10n::tr_for(loc, "Time zone"),
                &dt.timezone.replace('_', " "),
                crate::l10n::tr_for(
                    loc,
                    "Applied to the whole system via timedatectl set-timezone (asks for your password).",
                ),
                scale,
            );

            let clock_lbl = crate::l10n::tr_for(
                loc,
                match dt.clock_mode.as_str() {
                    "24" => "24-hour",
                    "12" => "12-hour (AM / PM)",
                    _ => "Follow regional format",
                },
            );
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_dt_clock",
                crate::l10n::tr_for(loc, "Shell clock format (12 / 24-hour)"),
                clock_lbl,
                crate::l10n::tr_for(loc, "Stored in ~/.config/nfua/shell/region.json → clock."),
                scale,
            );

            let wk_lbl = crate::l10n::tr_for(
                loc,
                match dt.week_start.as_str() {
                    "monday" => "Monday",
                    "tuesday" => "Tuesday",
                    "wednesday" => "Wednesday",
                    "thursday" => "Thursday",
                    "friday" => "Friday",
                    "saturday" => "Saturday",
                    "sunday" => "Sunday",
                    _ => "Follow regional format",
                },
            );
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_dt_week",
                crate::l10n::tr_for(loc, "First day of the week (shell-wide)"),
                wk_lbl,
                crate::l10n::tr_for(loc, "Stored in ~/.config/nfua/shell/region.json → week_start."),
                scale,
            );

            draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:dt_local_rtc",
                crate::l10n::tr_for(loc, "Keep hardware clock in local time (dual-boot)"),
                dt.local_rtc,
                crate::l10n::tr_for(
                    loc,
                    "Useful when dual-booting with another OS that expects local time in the BIOS/RTC clock.",
                ),
                Some(crate::l10n::tr_for(loc, "Applied via: timedatectl set-local-rtc 1|0")),
                view.show_details,
                scale,
            )
        }

        CustomKind::RegionLive => {
            let Some(dt) = view.timelang_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading locale & regional formats…"),
                    scale,
                );
            };
            let country_lbl = match dt.region_country.as_str() {
                "UA" => crate::l10n::tr_for(loc, "Ukraine"),
                "US" => crate::l10n::tr_for(loc, "United States"),
                "GB" => crate::l10n::tr_for(loc, "United Kingdom"),
                "DE" => crate::l10n::tr_for(loc, "Germany"),
                "PL" => crate::l10n::tr_for(loc, "Poland"),
                "CA" => crate::l10n::tr_for(loc, "Canada"),
                "FR" => crate::l10n::tr_for(loc, "France"),
                "JP" => crate::l10n::tr_for(loc, "Japan"),
                "system" => crate::l10n::tr_for(loc, "Match system locale"),
                other => other,
            };
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_reg_country",
                crate::l10n::tr_for(loc, "Country or region"),
                country_lbl,
                crate::l10n::tr_for(loc, "Stored in ~/.config/nfua/shell/region.json → country."),
                scale,
            );

            let locale_lbl = if dt.region_dates == "system" {
                crate::l10n::format_follow_system_lang(loc, &dt.system_lang)
            } else {
                dt.region_dates.clone()
            };
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_reg_locale",
                crate::l10n::tr_for(loc, "Regional format locale"),
                &locale_lbl,
                crate::l10n::tr_for(loc, "Populated dynamically from installed system locales (locale -a)."),
                scale,
            );

            let date_fmt_lbl = crate::l10n::tr_date_pattern(loc, &dt.region_date_fmt);
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_reg_date_fmt",
                crate::l10n::tr_for(loc, "Date format"),
                &date_fmt_lbl,
                "",
                scale,
            );

            let clock_lbl = crate::l10n::tr_for(
                loc,
                match dt.clock_mode.as_str() {
                    "24" => "24-hour",
                    "12" => "12-hour (AM / PM)",
                    _ => "Follow regional format",
                },
            );
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_dt_clock",
                crate::l10n::tr_for(loc, "Time format"),
                clock_lbl,
                "",
                scale,
            );

            let wk_lbl = crate::l10n::tr_for(
                loc,
                match dt.week_start.as_str() {
                    "monday" => "Monday",
                    "sunday" => "Sunday",
                    "saturday" => "Saturday",
                    _ => "Follow regional format",
                },
            );
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_dt_week",
                crate::l10n::tr_for(loc, "First day of week"),
                wk_lbl,
                "",
                scale,
            );

            let units_lbl = crate::l10n::tr_for(
                loc,
                if dt.region_units == "imperial" {
                    "Imperial (mi, °F, lb)"
                } else {
                    "Metric (km, °C, kg)"
                },
            );
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_reg_units",
                crate::l10n::tr_for(loc, "Measurement units"),
                units_lbl,
                "",
                scale,
            );

            // Live formatted preview card
            let (preview_date, preview_time) = region_preview_now(&dt.region_date_fmt, &dt.clock_mode);
            let preview_num = if dt.region_dates.starts_with("uk_") || dt.region_dates.starts_with("de_") || dt.region_dates.starts_with("pl_") {
                "1 234 567,89"
            } else {
                "1,234,567.89"
            };
            let preview_units = crate::l10n::tr_preview_units(loc, dt.region_units == "imperial");
            let preview_wk = match dt.week_start.as_str() {
                "monday" => "Monday",
                "sunday" => "Sunday",
                "saturday" => "Saturday",
                _ => {
                    if dt.region_country == "US" {
                        "Sunday"
                    } else {
                        "Monday"
                    }
                }
            };
            let rows = vec![
                (
                    crate::l10n::tr_for(loc, "Live date preview"),
                    crate::l10n::tr_week_preview(loc, &preview_date, preview_wk),
                ),
                (
                    crate::l10n::tr_for(loc, "Live time preview"),
                    crate::l10n::format_region_time_now(loc, &preview_time),
                ),
                (crate::l10n::tr_for(loc, "Numbers preview"), preview_num.into()),
                (crate::l10n::tr_for(loc, "Units preview"), preview_units.into()),
            ];
            draw_kv_card(surf, text, &at, x, y + s(4), w, ph, &rows, scale)
        }

        CustomKind::LanguageLive => {
            draw_language_picker(surf, text, hits, lang_sb, text_boxes, pal, &at, view, x, y, w, ph, scale)
        }

        CustomKind::TypingLive => {
            let Some(dt) = view.timelang_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading keyboard layouts (setxkbmap -query)…"),
                    scale,
                );
            };
            let rows = vec![
                (
                    crate::l10n::tr_for(loc, "Keyboard layouts"),
                    crate::l10n::tr_xkb_layouts_desc(loc, &dt.xkb_layout, &dt.xkb_variant),
                ),
                (
                    crate::l10n::tr_for(loc, "Switch layouts with"),
                    crate::l10n::tr_xkb_switch_desc(loc, &dt.xkb_layout, &dt.xkb_switch),
                ),
                (
                    crate::l10n::tr_for(loc, "Caps Lock key"),
                    crate::l10n::tr_xkb_caps_desc(loc, &dt.xkb_options),
                ),
            ];
            y = draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);
            let stored = crate::l10n::tr_numlock_source(loc, dt.numlock_source);
            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:typ_numlock",
                crate::l10n::tr_for(loc, "NumLock at sign-in"),
                dt.numlock_login,
                crate::l10n::tr_for(loc, "Turns the number pad's NumLock on when you sign in."),
                Some(&stored),
                view.show_details,
                scale,
            );
            y
        }

        CustomKind::CursorLive => {
            let Some(cp) = view.cursor_pick else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading pointer themes…"),
                    scale,
                );
            };
            let raw_theme = cp.theme_label();
            let shown_theme = if raw_theme == "Default" {
                crate::l10n::tr_for(loc, "Default")
            } else {
                raw_theme.as_str()
            };
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_cursor_theme",
                crate::l10n::tr_for(loc, "Cursor theme"),
                shown_theme,
                "",
                scale,
            );
            y = draw_live_combo_row(
                surf, text, hits, pal, &at, view, x, y, w, ph,
                "live_cursor_size",
                crate::l10n::tr_for(loc, "Cursor size"),
                &crate::l10n::tr_cursor_size_label(loc, cp.size),
                crate::l10n::tr_for(loc, "Applied right away; apps started earlier pick it up when they restart."),
                scale,
            );
            y
        }

        CustomKind::KeyboardLayoutsLive => {
            let Some(dt) = view.timelang_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading active XKB layouts (setxkbmap -query)…"),
                    scale,
                );
            };
            draw_xkb_controls(surf, text, hits, pal, &at, view, dt, x, y, w, ph, true, scale)
        }

        CustomKind::DefaultAppsLock => draw_live_toggle_block(
            surf, text, hits, pal, loc, x, y, w, ph,
            "live:defapps_lock",
            crate::l10n::tr_for(loc, "Lock Default Apps"),
            crate::default_lock::is_locked(),
            crate::l10n::tr_for(
                loc,
                "Installers and updates cannot change your default apps: your choices are put back. Changes you make on this page are kept.",
            ),
            Some(crate::l10n::tr_for(
                loc,
                "Stored in: ~/.config/nfua/settings/default-apps-lock.json",
            )),
            view.show_details,
            scale,
        ),

        CustomKind::DefaultAppsLive => {
            let Some(rows) = view.default_apps else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading default applications (gio mime)…"),
                    scale,
                );
            };
            for row in rows {
                let key = format!("live_defapp:{}", row.id);
                let desc = crate::l10n::format_default_app_mimes(loc, row.mimes);
                let lbl = crate::l10n::tr_default_app_label(loc, row.label);
                let cur_name = if row.current_name == "(none)" || row.current_name == "None" {
                    crate::l10n::tr_dyn_for(loc, &row.current_name)
                } else {
                    std::borrow::Cow::Borrowed(row.current_name.as_str())
                };
                y = draw_live_combo_row(
                    surf,
                    text,
                    hits,
                    pal,
                    &at,
                    view,
                    x,
                    y,
                    w,
                    ph,
                    &key,
                    &lbl,
                    &cur_name,
                    &desc,
                    scale,
                );
            }
            y
        }

        CustomKind::NetworkStatusLive => {
            let Some(ns) = view.network_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading network adapters (nmcli / ip / sysfs)…"),
                    scale,
                );
            };
            let tone_col = if ns.connected { at.ok } else { at.warn };
            let banner_bg = blend_rgb(tone_col, at.card_bg, if at.light { 0.12 } else { 0.16 });
            let banner_ink = theme::ensure_visible_on_bg(tone_col, banner_bg, 4.5);
            let bh = s(42);
            if vis(y, bh) {
                draw_styled_card(surf, &at, x, y, w, bh, banner_bg, blend_rgb(tone_col, at.border, 0.55));
                let (ba, _, blh) = text.line_metrics(14.0, scale, FontRole::UiBold);
                let summary_tr = crate::l10n::tr_net_summary(loc, &ns.summary);
                let el = text.elide_right(&summary_tr, (w - s(28)).max(s(80)), 14.0, scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    x + s(14),
                    y + (bh - blh) / 2 + ba,
                    x + w - s(14),
                    &el,
                    14.0,
                    scale,
                    FontRole::UiBold,
                    banner_ink,
                );
            }
            y += bh + s(10);

            if ns.adapters.is_empty() {
                let rows = vec![(
                    crate::l10n::tr_for(loc, "Adapters"),
                    crate::l10n::tr_for(loc, "No physical Ethernet or Wi-Fi adapters detected.").into(),
                )];
                return draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);
            }
            for a in &ns.adapters {
                let state_tr = crate::l10n::tr_net_adapter_state(loc, &a.state);
                let mut rows = vec![
                    (crate::l10n::tr_for(loc, "Interface"), format!("{} ({})", a.name, a.kind)),
                    (
                        crate::l10n::tr_for(loc, "Status"),
                        if a.speed.is_empty() {
                            state_tr.into_owned()
                        } else {
                            format!("{state_tr} · {}", crate::l10n::tr_net_speed(loc, &a.speed))
                        },
                    ),
                ];
                if !a.ipv4.is_empty() {
                    rows.push((crate::l10n::tr_for(loc, "IPv4 address"), a.ipv4.clone()));
                }
                if !a.gateway.is_empty() {
                    rows.push((crate::l10n::tr_for(loc, "Default gateway"), a.gateway.clone()));
                }
                if !a.dns.is_empty() {
                    rows.push((crate::l10n::tr_for(loc, "DNS servers"), a.dns.clone()));
                }
                if !a.mac.is_empty() {
                    rows.push((crate::l10n::tr_for(loc, "MAC address"), a.mac.clone()));
                }
                y = draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);
            }
            y
        }

        CustomKind::NetworkEthernetLive
        | CustomKind::NetworkWifiLive
        | CustomKind::NetworkAirplaneLive
        | CustomKind::NetworkHotspotLive
        | CustomKind::NetworkVpnLive
        | CustomKind::NetworkProxyLive => {
            let mut ctx = crate::network_pages::NetRenderCtx {
                surf,
                text,
                hits,
                text_boxes,
                pal,
                at: &at,
                view,
                scale,
            };
            match kind {
                CustomKind::NetworkEthernetLive => {
                    crate::network_pages::render_ethernet_page(&mut ctx, x, y, w, ph)
                }
                CustomKind::NetworkWifiLive => {
                    crate::network_pages::render_wifi_page(&mut ctx, x, y, w, ph)
                }
                CustomKind::NetworkAirplaneLive => {
                    crate::network_pages::render_airplane_page(&mut ctx, x, y, w, ph)
                }
                CustomKind::NetworkHotspotLive => {
                    crate::network_pages::render_hotspot_page(&mut ctx, x, y, w, ph)
                }
                CustomKind::NetworkVpnLive => {
                    crate::network_pages::render_vpn_page(&mut ctx, x, y, w, ph)
                }
                CustomKind::NetworkProxyLive => {
                    crate::network_pages::render_proxy_page(&mut ctx, x, y, w, ph)
                }
                _ => y,
            }
        }

        CustomKind::SteamShaderPrecache => {
            let Some(ss) = view.steam_shader else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Checking Steam config.vdf…"),
                    scale,
                );
            };
            let rows = if !ss.installed {
                vec![(
                    crate::l10n::tr_for(loc, "Steam Shader Pre-Caching"),
                    crate::l10n::tr_for(loc, "Steam is not installed (config.vdf not found)").into(),
                )]
            } else {
                vec![
                    (
                        crate::l10n::tr_for(loc, "Shader Pre-Caching"),
                        crate::l10n::tr_for(loc, if ss.enabled { "Enabled" } else { "Disabled" }).into(),
                    ),
                    (
                        crate::l10n::tr_for(loc, "Steam status"),
                        crate::l10n::tr_for(
                            loc,
                            if ss.running {
                                "Running (close Steam before editing config.vdf)"
                            } else {
                                "Not running"
                            },
                        )
                        .into(),
                    ),
                    (crate::l10n::tr_for(loc, "Config file"), ss.path.clone()),
                ]
            };
            draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale)
        }

        CustomKind::GameModeStatus => {
            let Some(gs) = view.gaming_status else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Querying nfua-gamemode --status…"),
                    scale,
                );
            };
            let rows = vec![(
                crate::l10n::tr_for(loc, "Live status"),
                crate::l10n::tr_gamemode_summary(loc, &gs.gamemode_summary),
            )];
            draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale)
        }

        CustomKind::SmoothGaming => {
            let Some(fp) = view.framepace else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Reading the monitor's refresh rate…"),
                    scale,
                );
            };
            let pad = s(16);
            let title = crate::l10n::tr_for(loc, "Smooth Gaming (Refresh - 3 FPS + VSync)");
            let desc = crate::l10n::tr_for(
                loc,
                "Caps games just below the monitor's refresh rate: no tearing, low latency, even frame pacing. Uses ~/.config/framepace/config, which running games pick up within 250 ms, no restart needed.",
            );
            let sw_w = s(44);
            let body_w = w - pad * 3 - sw_w;
            let (ta, _, tlh) = text.line_metrics(16.0, scale, FontRole::UiBold);
            let (da, _, dlh) = text.line_metrics(13.0, scale, FontRole::UiRegular);
            let (la, _, llh) = text.line_metrics(13.0, scale, FontRole::UiBold);
            let lines = wrap_lines(text, desc, body_w, 13.0, scale, FontRole::UiRegular, 6);
            let fp_status = crate::l10n::tr_framepace_status(loc, fp);
            let status = wrap_lines(text, &fp_status, w - pad * 2, 13.0, scale, FontRole::UiBold, 3);
            let step = dlh + s(2);
            let card_h = pad * 2 + tlh + s(4) + lines.len() as i32 * step + s(8) + status.len() as i32 * (llh + s(2));
            if vis(y, card_h) {
                draw_styled_card(surf, &at, x, y, w, card_h, at.card_bg, if fp.on() { pal.accent } else { at.border });
                let tcol = theme::ensure_visible_on_bg(at.text, at.card_bg, 4.5);
                let dcol = theme::ensure_visible_on_bg(at.dim, at.card_bg, 3.5);
                let scol = if fp.on() { theme::ensure_visible_on_bg(pal.accent, at.card_bg, 4.5) } else { dcol };
                let (tx, mut ty) = (x + pad, y + pad);
                let el = text.elide_right(title, body_w, 16.0, scale, FontRole::UiBold);
                surf.draw_text(text, tx, ty + ta, tx + body_w, &el, 16.0, scale, FontRole::UiBold, tcol);
                draw_toggle_switch(
                    surf, x + w - pad - sw_w, y + pad, scale, fp.on(), fp.hz.is_some(), pal.accent, pal.text, pal.light,
                );
                ty += tlh + s(4);
                for ln in &lines {
                    surf.draw_text(text, tx, ty + da, tx + body_w, ln, 13.0, scale, FontRole::UiRegular, dcol);
                    ty += step;
                }
                ty += s(8);
                for ln in &status {
                    surf.draw_text(text, tx, ty + la, x + w - pad, ln, 13.0, scale, FontRole::UiBold, scol);
                    ty += llh + s(2);
                }
                if fp.hz.is_some() {
                    hits.push(HitRect {
                        id: "live:smooth_gaming".into(),
                        x,
                        y,
                        w,
                        h: card_h,
                        cursor: CursorKind::Pointer,
                    });
                }
            }
            y + card_h + s(12)
        }

        CustomKind::PresetsStatus => {
            let Some(gs) = view.gaming_status else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Querying nfua-presets --status…"),
                    scale,
                );
            };
            let rows = vec![(
                crate::l10n::tr_for(loc, "Preset Wheel"),
                crate::l10n::tr_presets_summary(loc, &gs.presets_summary),
            )];
            draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale)
        }

        CustomKind::TouchpadLive => {
            let Some(tp) = view.touchpad_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Loading touchpad settings…"),
                    scale,
                );
            };
            if !tp.present {
                let rows = vec![(
                    crate::l10n::tr_for(loc, "Touchpad"),
                    crate::l10n::tr_for(loc, "No touchpad device detected.").into(),
                )];
                return draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);
            }
            let rows = vec![(crate::l10n::tr_for(loc, "Device"), tp.device_name.clone())];
            y = draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);
            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:tp_enabled",
                crate::l10n::tr_for(loc, "Touchpad enabled"),
                tp.enabled,
                crate::l10n::tr_for(loc, "Enable or disable the built-in touchpad."),
                None,
                false,
                scale,
            );
            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:tp_tap",
                crate::l10n::tr_for(loc, "Tap with a single finger to single-click"),
                tp.tap_to_click,
                crate::l10n::tr_for(loc, "Tap the touchpad lightly instead of pressing down to click."),
                None,
                false,
                scale,
            );
            y = draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:tp_natural",
                crate::l10n::tr_for(loc, "Natural scrolling"),
                tp.natural_scroll,
                crate::l10n::tr_for(loc, "Scroll content in the same direction as your fingers move."),
                None,
                false,
                scale,
            );
            draw_live_toggle_block(
                surf, text, hits, pal, loc, x, y, w, ph,
                "live:tp_dwt",
                crate::l10n::tr_for(loc, "Turn touchpad off while typing (palm rejection)"),
                tp.disable_while_typing,
                crate::l10n::tr_for(loc, "Ignore accidental touchpad brushes while typing."),
                None,
                false,
                scale,
            )
        }

        CustomKind::BluetoothLive => {
            let Some(bt) = view.bluetooth_state else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Scanning /sys/class/bluetooth & rfkill…"),
                    scale,
                );
            };
            if bt.adapters.is_empty() {
                let rows = vec![(
                    crate::l10n::tr_for(loc, "Bluetooth"),
                    crate::l10n::tr_for(loc, "No Bluetooth adapter found in /sys/class/bluetooth.").into(),
                )];
                return draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale);
            }
            let rows: Vec<(&str, String)> = bt
                .adapters
                .iter()
                .map(|a| {
                    let st = crate::l10n::tr_for(
                        loc,
                        match a.blocked.as_deref() {
                            Some("hard") => "Turned off by hardware switch (hard rfkill)",
                            Some("soft") => "Turned off (soft rfkill / airplane mode)",
                            _ => "Ready",
                        },
                    );
                    (a.hci.as_str(), st.to_string())
                })
                .collect();
            draw_kv_card(surf, text, &at, x, y, w, ph, &rows, scale)
        }

        CustomKind::UsbTopologyLive => crate::usb_topology::render_page(surf, text, hits, &at, view, x, y, w, ph, scale),

        CustomKind::NotifSenders => {
            let Some(ns) = view.notif_senders else {
                return draw_loading_card(
                    surf, text, &at, x, y, w, ph,
                    crate::l10n::tr_for(loc, "Loading notification senders…"),
                    scale,
                );
            };
            if ns.senders.is_empty() {
                let card_h = s(56);
                if vis(y, card_h) {
                    surf.fill_rect(x, y, w, card_h, pal.card);
                    surf.stroke_rect(x, y, w, card_h, 1, pal.popup_border);
                    let (a, _, lh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
                    let empty_el = text.elide_right(
                        crate::l10n::tr_for(loc, "Apps appear here once they send a notification."),
                        (w - s(28)).max(s(60)),
                        13.5,
                        scale,
                        FontRole::UiRegular,
                    );
                    surf.draw_text(
                        text,
                        x + s(14),
                        y + (card_h - lh) / 2 + a,
                        x + w - s(14),
                        &empty_el,
                        13.5,
                        scale,
                        FontRole::UiRegular,
                        pal.dim,
                    );
                }
                return y + card_h + s(12);
            }

            let row_h = s(44);
            let foot_h = s(30);
            let card_h = (ns.senders.len() as i32) * row_h + foot_h;
            if vis(y, card_h) {
                surf.fill_rect(x, y, w, card_h, pal.card);
                surf.stroke_rect(x, y, w, card_h, 1, pal.popup_border);
                let (la, _, llh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
                let (fa, _, flh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
                let on_lbl = crate::l10n::tr_for(loc, "On");
                let quiet_lbl = crate::l10n::tr_for(loc, "Quiet");
                let off_lbl = crate::l10n::tr_for(loc, "Off");
                let bw_on = (text.measure_width(on_lbl, 14.0, scale, FontRole::UiRegular) + s(18)).max(s(48));
                let bw_quiet = (text.measure_width(quiet_lbl, 14.0, scale, FontRole::UiRegular) + s(18)).max(s(62));
                let bw_off = (text.measure_width(off_lbl, 14.0, scale, FontRole::UiRegular) + s(18)).max(s(48));
                let seg_gap = s(4);
                let seg_total_w = bw_on + bw_quiet + bw_off + 2 * seg_gap;
                let btn_h = s(28);
                let seg_x0 = x + w - s(12) - seg_total_w;
                let name_max_w = (seg_x0 - (x + s(14)) - s(12)).max(s(80));

                for (idx, sender) in ns.senders.iter().enumerate() {
                    let ry = y + (idx as i32) * row_h;
                    if idx > 0 {
                        surf.fill_rect(x + s(12), ry, w - s(24), 1, pal.popup_border);
                    }
                    if !vis(ry, row_h) {
                        continue;
                    }
                    let el = text.elide_right(sender, name_max_w, 14.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        x + s(14),
                        ry + (row_h - llh) / 2 + la,
                        x + s(14) + name_max_w,
                        &el,
                        14.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );

                    let cur_mode = sys_backends::notif_sender_mode(sender, &ns.quiet_apps, &ns.muted_apps);
                    let by = ry + (row_h - btn_h) / 2;
                    let segs = [
                        ("on", on_lbl, bw_on, cur_mode == sys_backends::NotifSenderMode::On),
                        ("quiet", quiet_lbl, bw_quiet, cur_mode == sys_backends::NotifSenderMode::Quiet),
                        ("off", off_lbl, bw_off, cur_mode == sys_backends::NotifSenderMode::Off),
                    ];
                    let mut sx = seg_x0;
                    for (tag, lbl, bw, active) in segs {
                        let hid = format!("live:notif_sender:{idx}:{tag}");
                        draw_flat_btn(
                            surf,
                            text,
                            hits,
                            pal,
                            &hid,
                            lbl,
                            sx,
                            by,
                            bw,
                            btn_h,
                            active,
                            view.hover_id,
                            view.armed_id,
                            scale,
                        );
                        sx += bw + seg_gap;
                    }
                }

                // Subtle legend footer
                let fy = y + (ns.senders.len() as i32) * row_h;
                surf.fill_rect(x + s(12), fy, w - s(24), 1, pal.popup_border);
                if vis(fy, foot_h) {
                    let hint = crate::l10n::tr_for(
                        loc,
                        "Quiet: no pop-ups, stays in Notification Center · Off: muted completely",
                    );
                    let el = text.elide_right(hint, w - s(28), 12.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        x + s(14),
                        fy + (foot_h - flh) / 2 + fa,
                        x + w - s(14),
                        &el,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.dim,
                    );
                }
            }
            y + card_h + s(12)
        }

        _ => y,
    }
}

/// Draw a compact pill badge right-aligned at `right_x` and return its width + gap.
#[allow(clippy::too_many_arguments)]
fn draw_pill_badge_rtl(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    at: &AdvTheme,
    right_x: i32,
    cy: i32,
    label: &str,
    tone: (u8, u8, u8),
    mono: bool,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let role = if mono { FontRole::Mono } else { FontRole::UiBold };
    let px = if mono { 11.5 } else { 11.0 };
    let tw = text.measure_width(label, px, scale, role);
    let pad_x = s(8);
    let pw = tw + 2 * pad_x;
    let ph = s(20);
    let bx = right_x - pw;
    let by = cy - ph / 2;
    let bg = blend_rgb(tone, at.card_bg, if at.light { 0.16 } else { 0.22 });
    let ink = theme::ensure_visible_on_bg(tone, bg, 4.5);
    let r = if at.modern { s(6) as f32 } else { 0.0 };
    if r > 0.0 {
        fill_round_rect(surf, bx, by, pw, ph, r, bg, 255);
    } else {
        surf.fill_rect(bx, by, pw, ph, bg);
    }
    let (a, _, lh) = text.line_metrics(px, scale, role);
    surf.draw_text(text, bx + pad_x, by + (ph - lh) / 2 + a, bx + pw - pad_x + s(2), label, px, scale, role, ink);
    pw + s(6)
}

#[allow(clippy::too_many_arguments)]
fn draw_display_multimon_sync(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    at: &AdvTheme,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    use crate::display_layout;
    use crate::mixed_hz;

    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    let loc = crate::l10n::view_locale(view.active_locale);

    let outputs = view
        .adv_display
        .map(|info| mixed_hz::from_display_outputs(&info.outputs))
        .unwrap_or_default();
    let hz_plan = mixed_hz::plan_mixed_hz(&outputs);
    let pin_on = view.mixed_hz_pin_enabled;

    let (tone_raw, badge_msg) = if hz_plan.is_mixed_hz {
        if pin_on {
            if let Some(ref f) = hz_plan.fastest_output {
                let fhz = mixed_hz::format_hz_label(f.refresh_hz);
                let fhz_tr = crate::l10n::tr_rate_str(loc, &fhz);
                (
                    at.ok,
                    crate::l10n::tr_mixed_hz_badge(loc, &hz_plan.rates_summary, &f.name, &fhz_tr),
                )
            } else {
                (
                    at.ok,
                    hz_plan.badge_text.clone().unwrap_or_else(|| {
                        format!("{}: {}", crate::l10n::tr_for(loc, "Mixed refresh rates detected"), hz_plan.rates_summary)
                    }),
                )
            }
        } else {
            let fast_desc = hz_plan
                .fastest_output
                .as_ref()
                .map(|f| {
                    let fhz = mixed_hz::format_hz_label(f.refresh_hz);
                    let fhz_tr = crate::l10n::tr_rate_str(loc, &fhz);
                    format!("{} @ {fhz_tr}", f.name)
                })
                .unwrap_or_default();
            (
                at.warn,
                crate::l10n::tr_mixed_hz_disabled_badge(loc, &hz_plan.rates_summary, &fast_desc),
            )
        }
    } else if hz_plan.active_outputs.len() >= 2 {
        (
            at.ok,
            crate::l10n::tr_mixed_hz_synced_badge(loc, &hz_plan.rates_summary),
        )
    } else if let Some(ref one) = hz_plan.fastest_output {
        (
            at.dim,
            crate::l10n::tr_mixed_hz_single_summary(loc, &mixed_hz::single_monitor_summary(one)).into_owned(),
        )
    } else {
        (
            at.dim,
            crate::l10n::tr_for(loc, "Reading connected RandR outputs…").to_string(),
        )
    };

    let banner_bg = blend_rgb(tone_raw, at.card_bg, if at.light { 0.11 } else { 0.16 });
    let banner_bdr = blend_rgb(tone_raw, at.border, 0.55);
    let banner_ink = theme::ensure_visible_on_bg(tone_raw, banner_bg, 4.5);
    let max_bw = (w - s(38)).max(s(120));
    let banner_lines = wrap_lines(text, &badge_msg, max_bw, 13.5, scale, FontRole::UiBold, 3);
    let (ba, _, blh) = text.line_metrics(13.5, scale, FontRole::UiBold);
    let line_step = blh + s(4);
    let banner_h = s(20) + (banner_lines.len().max(1) as i32) * line_step - s(4);

    if vis(y, banner_h) {
        draw_styled_card(surf, at, x, y, w, banner_h, banner_bg, banner_bdr);
        let stripe_w = s(4).max(3);
        if at.modern {
            fill_round_rect(
                surf,
                x + s(4),
                y + s(6),
                stripe_w,
                (banner_h - s(12)).max(s(8)),
                (stripe_w as f32) * 0.5,
                tone_raw,
                255,
            );
        } else {
            surf.fill_rect(x, y, stripe_w, banner_h, tone_raw);
        }
        let mut by = y + s(10);
        for line in &banner_lines {
            let el = text.elide_right(line, max_bw, 13.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                x + s(18),
                by + ba,
                x + w - s(14),
                &el,
                13.5,
                scale,
                FontRole::UiBold,
                banner_ink,
            );
            by += line_step;
        }
    }
    y += banner_h + s(10);

    let fastest_lbl = hz_plan
        .fastest_output
        .as_ref()
        .map(|f| {
            let fhz = mixed_hz::format_hz_label(f.refresh_hz);
            crate::l10n::format_fastest_display_label(loc, &f.name, f.width, f.height, &fhz, f.is_primary)
        })
        .unwrap_or_else(|| crate::l10n::tr_for(loc, "Detecting…").into());
    let sync_lbl = if let Some(st) = view.mixed_hz_sync_status {
        crate::l10n::tr_mixed_hz_sync_target(loc, &st.summary).into_owned()
    } else if hz_plan.is_mixed_hz && pin_on {
        let fast = hz_plan.fastest_output.as_ref().map_or("—", |f| f.name.as_str());
        crate::l10n::format_via_file(loc, fast, mixed_hz::DROPIN_FILENAME)
    } else {
        crate::l10n::tr_for(loc, "Default (driver auto)").into()
    };

    y = draw_kv_card(
        surf,
        text,
        at,
        x,
        y,
        w,
        ph,
        &[
            (crate::l10n::tr_for(loc, "Fastest active display"), fastest_lbl),
            (crate::l10n::tr_for(loc, "Active GPU sync target"), sync_lbl),
        ],
        scale,
    );

    y = draw_live_toggle_block(
        surf,
        text,
        hits,
        pal,
        loc,
        x,
        y,
        w,
        ph,
        "live:disp_pin_fastest_sync",
        crate::l10n::tr_for(loc, "Pin GPU sync to fastest display (prevents 60 Hz lock)"),
        pin_on,
        crate::l10n::tr_for(
            loc,
            "Generates ~/.config/environment.d/60-nfua-display-sync.conf (__GL_SYNC_DISPLAY_DEVICE) when mixed refresh rates are detected.",
        ),
        Some(crate::l10n::tr_for(
            loc,
            "Stored in: ~/.config/environment.d/60-nfua-display-sync.conf · ~/.config/nfua/settings/display-sync.json",
        )),
        view.show_details,
        scale,
    );

    let pri_scale = mixed_hz::effective_primary_scale(&outputs, display_layout::session_scale());
    if let Some(dpi_plan) = mixed_hz::plan_mixed_dpi(&outputs, pri_scale) {
        let sum_tr = crate::l10n::tr_mixed_dpi_summary(loc, &dpi_plan.summary);
        if dpi_plan.mismatched_resolutions {
            y += s(4);
            y = draw_wrapped_dim(surf, text, x, y, w, ph, &sum_tr, 13.0, pal.dim, scale);
            y += s(6);
            let lbl = crate::l10n::tr_for(loc, "Match Secondary Monitor Scale");
            let bw = (text.measure_width(lbl, 13.5, scale, FontRole::UiRegular) + s(32))
                .min(w)
                .max(s(220));
            let bh = s(32);
            if vis(y, bh) {
                draw_styled_btn(
                    surf,
                    text,
                    hits,
                    at,
                    "live:disp_match_scale",
                    lbl,
                    x,
                    y,
                    bw,
                    bh,
                    true,
                    true,
                    view.hover_id,
                    scale,
                );
            }
            y += bh + s(10);
        } else {
            y = draw_wrapped_dim(surf, text, x, y, w, ph, &sum_tr, 12.5, pal.dim, scale)
                + s(6);
        }
    }

    y
}

#[allow(clippy::too_many_arguments)]
fn draw_language_picker(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    lang_sb: &mut Option<VScrollbar>,
    text_boxes: &mut Vec<crate::render::TextBoxGeom>,
    pal: &Palette,
    at: &AdvTheme,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    use crate::lang_picker;
    use nfua_common_rs::i18n;

    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    let loc = crate::l10n::view_locale(view.active_locale);

    let active_code = if view.active_locale.is_empty() {
        lang_picker::active_locale()
    } else {
        view.active_locale.to_string()
    };
    let active_meta = i18n::resolve_locale(&active_code);
    let selected_code = view.lang_draft.unwrap_or(active_meta.code);
    let selected_meta = i18n::resolve_locale(selected_code);

    y = draw_live_combo_row(
        surf,
        text,
        hits,
        pal,
        at,
        view,
        x,
        y,
        w,
        ph,
        "live_lang_display",
        crate::l10n::tr_for(loc, "Display language (111 global languages)"),
        &lang_picker::format_locale_label(active_meta),
        crate::l10n::tr_for(
            loc,
            "Persisted in ~/.config/nfua/locale.json. Supports 111 global languages with live shell preview and RTL script support.",
        ),
        scale,
    );

    let filtered = lang_picker::filter_locales(view.lang_query);
    let total = filtered.len();

    // Picker header + match count
    y += s(6);
    let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
    if vis(y, llh) {
        let cnt_lbl = format!("{total} / {}", lang_picker::all_locales().len());
        let cnt_w = text.measure_width(&cnt_lbl, 12.5, scale, FontRole::Mono);
        let title_el = text.elide_right(
            crate::l10n::tr_for(loc, "Browse & search all 111 languages"),
            (w - cnt_w - s(16)).max(s(80)),
            15.0,
            scale,
            FontRole::UiRegular,
        );
        surf.draw_text(
            text,
            x,
            y + la,
            x + w - cnt_w - s(8),
            &title_el,
            15.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        let (ca, _, _) = text.line_metrics(12.5, scale, FontRole::Mono);
        surf.draw_text(
            text,
            x + w - cnt_w,
            y + ca + s(1),
            x + w,
            &cnt_lbl,
            12.5,
            scale,
            FontRole::Mono,
            pal.dim,
        );
    }
    y += llh + s(6);

    // Live search field
    let has_q = !view.lang_query.is_empty() || (view.focused_text_key == Some("lang_search") && !view.focused_text_buf.is_empty());
    let clear_w = if has_q { s(32) } else { 0 };
    let gap = if has_q { s(6) } else { 0 };
    let sw = (w - clear_w - gap).max(s(140));
    let sh = s(32);
    let search_focused = view.focused_text_key == Some("lang_search");
    let query_shown = if search_focused {
        view.focused_text_buf
    } else {
        view.lang_query
    };
    if vis(y, sh) {
        if at.modern {
            fill_round_rect(surf, x, y, sw, sh, at.r_input, at.field_bg, 255);
            stroke_round_rect(
                surf,
                x,
                y,
                sw,
                sh,
                at.r_input,
                if search_focused { 1.5 } else { 1.0 },
                if search_focused { at.accent } else { at.field_border },
            );
        } else {
            surf.fill_rect(x, y, sw, sh, at.field_bg);
            surf.stroke_rect(
                x,
                y,
                sw,
                sh,
                s(2).max(2),
                if search_focused { at.accent } else { at.field_border },
            );
        }
        let ph_txt = crate::l10n::tr_for(loc, "Search language, native name, BCP-47 tag, or RTL…");
        let tx = x + s(10);
        let text_max_x = x + sw - s(8);
        let font_px = 13.5;
        let text_ink = theme::ensure_visible_on_bg(at.text, at.field_bg, 4.5);
        crate::render::draw_editable_text_contents(
            surf,
            text,
            view,
            tx,
            text_max_x,
            y,
            sh,
            font_px,
            scale,
            query_shown,
            ph_txt,
            search_focused,
            text_ink,
            at.dim,
            at.accent,
            at.accent_ink,
            at.text,
        );
        text_boxes.push(crate::render::TextBoxGeom {
            key: "lang_search".into(),
            text_x: tx,
            font_px,
        });
        hits.push(HitRect {
            id: "lang_search".into(),
            x,
            y,
            w: sw,
            h: sh,
            cursor: CursorKind::Text,
        });
        if has_q {
            draw_styled_btn(
                surf,
                text,
                hits,
                at,
                "live:lang_search_clear",
                "\u{00d7}",
                x + sw + gap,
                y,
                clear_w,
                sh,
                false,
                true,
                view.hover_id,
                scale,
            );
        }
    }
    y += sh + s(8);

    // Scrollable 50-language list
    let visible_cap = lang_picker::VISIBLE_ROWS;
    let rows_shown = total.clamp(1, visible_cap);
    let row_h = s(36);
    let list_h = (rows_shown as i32) * row_h + s(2);
    let max_scroll = total.saturating_sub(visible_cap);
    let scroll = view.lang_scroll.min(max_scroll);
    let scrolls = max_scroll > 0;
    let sb_gutter = if scrolls { s(16) } else { 0 };

    if vis(y, list_h) {
        draw_styled_card(surf, at, x, y, w, list_h, at.card_bg, at.border);
        hits.push(HitRect {
            id: "lang_list_viewport".into(),
            x,
            y,
            w: w - sb_gutter,
            h: list_h,
            cursor: CursorKind::Arrow,
        });
    }

    if total == 0 {
        if vis(y, list_h) {
            let (ea, _, elh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
            let msg = crate::l10n::tr_for(loc, "No matching language found across the 111 supported locales.");
            let el = text.elide_right(msg, w - s(24), 13.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                x + s(12),
                y + (list_h - elh) / 2 + ea,
                x + w - s(12),
                &el,
                13.5,
                scale,
                FontRole::UiRegular,
                at.dim,
            );
        }
    } else {
        let row_w = w - sb_gutter - s(2);
        let (ra, _, rlh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
        let active_pill_lbl = crate::l10n::tr_for(loc, "Active");
        let rtl_pill_lbl = "RTL";
        for slot in 0..rows_shown {
            let idx = scroll + slot;
            let Some(&meta) = filtered.get(idx) else {
                break;
            };
            let ry = y + s(1) + (slot as i32) * row_h;
            if !vis(ry, row_h) {
                continue;
            }
            let is_sel = meta.code == selected_meta.code;
            let is_act = meta.code == active_meta.code;
            let hid = format!("live:lang_pick:{}", meta.code);
            let hov = view.hover_id == Some(hid.as_str());

            let row_bg = if is_sel {
                blend_rgb(at.accent, at.card_bg, 0.22)
            } else if hov {
                blend_rgb(at.text, at.card_bg, 0.08)
            } else if slot % 2 == 1 {
                at.card_alt
            } else {
                at.card_bg
            };
            if is_sel || hov || slot % 2 == 1 {
                surf.fill_rect(x + 1, ry, row_w, row_h, row_bg);
            }
            if is_sel {
                surf.fill_rect(x + 1, ry + s(5), s(3).max(2), row_h - s(10), at.accent);
            }
            draw_radio_circle(
                surf,
                x + s(12),
                ry + (row_h - s(18)) / 2,
                scale,
                is_sel,
                pal.accent,
                pal.groove,
            );

            let cy = ry + row_h / 2;
            let mut right_edge = x + row_w - s(8);
            right_edge -= draw_pill_badge_rtl(surf, text, at, right_edge, cy, meta.code, at.dim, true, scale);
            if lang_picker::is_rtl(meta.code) {
                right_edge -= draw_pill_badge_rtl(surf, text, at, right_edge, cy, rtl_pill_lbl, at.warn, false, scale);
            }
            if lang_picker::has_full_translation(meta.code) {
                let full_lbl = crate::l10n::tr_for(loc, "Full");
                right_edge -= draw_pill_badge_rtl(surf, text, at, right_edge, cy, full_lbl, at.accent, false, scale);
            }
            if is_act {
                right_edge -= draw_pill_badge_rtl(surf, text, at, right_edge, cy, active_pill_lbl, at.ok, false, scale);
            }

            let text_x = x + s(36);
            let text_max_w = (right_edge - text_x - s(6)).max(s(60));
            let label = if meta.native_name == meta.english_name {
                meta.native_name.to_string()
            } else {
                format!("{} · {}", meta.native_name, meta.english_name)
            };
            let ink = theme::ensure_visible_on_bg(at.text, row_bg, 4.5);
            let role = if is_sel { FontRole::UiBold } else { FontRole::UiRegular };
            let el = text.elide_right(&label, text_max_w, 13.5, scale, role);
            surf.draw_text(text, text_x, ry + (row_h - rlh) / 2 + ra, right_edge - s(4), &el, 13.5, scale, role, ink);
            hits.push(HitRect {
                id: hid,
                x: x + 1,
                y: ry,
                w: row_w,
                h: row_h,
                cursor: CursorKind::Pointer,
            });
        }
        if scrolls {
            *lang_sb = VScrollbar::from_counts(
                x + w - s(10),
                y + s(3),
                s(6),
                list_h - s(6),
                visible_cap as i32,
                total as i32,
                scroll as i32,
                s(22),
                s(14),
            );
            if let Some(sb) = *lang_sb {
                surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll);
                let sb_hov = matches!(view.hover_id, Some("lang_sb"));
                surf.fill_rect(
                    sb.track_x,
                    sb.thumb_y,
                    sb.track_w,
                    sb.thumb_h,
                    if sb_hov { pal.button_hover } else { pal.scroll_handle },
                );
                hits.push(HitRect {
                    id: "lang_sb".into(),
                    x: sb.hit_x,
                    y: sb.track_y,
                    w: sb.hit_w,
                    h: sb.track_h,
                    cursor: CursorKind::Pointer,
                });
            }
        }
    }
    y += list_h + s(10);

    // Live UI Preview Card + Apply button
    let prev = lang_picker::preview_for(selected_meta.code);
    let (pa_b, _, plh_b) = text.line_metrics(14.5, scale, FontRole::UiBold);
    let (pa_r, _, plh_r) = text.line_metrics(13.0, scale, FontRole::UiRegular);
    let row_step = plh_r + s(8);
    let btn_h = s(32);
    let hdr = crate::l10n::tr_lang_preview_header(loc, prev.native_name, prev.english_name);
    let dir_badge = if prev.rtl { "RTL" } else { "LTR" };
    let has_full_pack = lang_picker::has_full_translation(prev.code);
    let pack_badge = crate::l10n::tr_for(loc, if has_full_pack { "100%" } else { "Core" });
    let badge_w = |lbl: &str, mono: bool, text: &mut TextEngine| -> i32 {
        let role = if mono { FontRole::Mono } else { FontRole::UiBold };
        let px = if mono { 11.5 } else { 11.0 };
        text.measure_width(lbl, px, scale, role) + s(16) + s(6)
    };
    let badges_total_w = badge_w(prev.code, true, text)
        + badge_w(dir_badge, false, text)
        + badge_w(pack_badge, false, text);
    let hdr_w = text.measure_width(&hdr, 14.5, scale, FontRole::UiBold);
    let badges_on_second_row = hdr_w + badges_total_w + s(34) > w;
    let hdr_extra_h = if badges_on_second_row { s(26) } else { 0 };
    let prev_card_h = s(14) + plh_b + hdr_extra_h + s(10) + 4 * row_step + s(10) + btn_h + s(14);
    if vis(y, prev_card_h) {
        draw_styled_card(surf, at, x, y, w, prev_card_h, at.card_bg, at.border);
        let mut py = y + s(12);
        if badges_on_second_row {
            let hdr_max_w = (w - s(28)).max(s(80));
            let hdr_el = text.elide_right(&hdr, hdr_max_w, 14.5, scale, FontRole::UiBold);
            surf.draw_text(text, x + s(14), py + pa_b, x + w - s(14), &hdr_el, 14.5, scale, FontRole::UiBold, at.text);
            py += plh_b + s(6);
            let mut hdr_right = x + w - s(14);
            let badge_cy = py + s(10);
            hdr_right -= draw_pill_badge_rtl(surf, text, at, hdr_right, badge_cy, prev.code, at.accent, true, scale);
            hdr_right -= draw_pill_badge_rtl(
                surf,
                text,
                at,
                hdr_right,
                badge_cy,
                dir_badge,
                if prev.rtl { at.warn } else { at.dim },
                false,
                scale,
            );
            let _ = draw_pill_badge_rtl(
                surf,
                text,
                at,
                hdr_right,
                badge_cy,
                pack_badge,
                if has_full_pack { at.ok } else { at.dim },
                false,
                scale,
            );
            py += s(20) + s(10);
        } else {
            let mut hdr_right = x + w - s(14);
            hdr_right -= draw_pill_badge_rtl(surf, text, at, hdr_right, py + plh_b / 2, prev.code, at.accent, true, scale);
            hdr_right -= draw_pill_badge_rtl(
                surf,
                text,
                at,
                hdr_right,
                py + plh_b / 2,
                dir_badge,
                if prev.rtl { at.warn } else { at.dim },
                false,
                scale,
            );
            hdr_right -= draw_pill_badge_rtl(
                surf,
                text,
                at,
                hdr_right,
                py + plh_b / 2,
                pack_badge,
                if has_full_pack { at.ok } else { at.dim },
                false,
                scale,
            );
            let hdr_el = text.elide_right(&hdr, (hdr_right - x - s(20)).max(s(80)), 14.5, scale, FontRole::UiBold);
            surf.draw_text(text, x + s(14), py + pa_b, hdr_right - s(6), &hdr_el, 14.5, scale, FontRole::UiBold, at.text);
            py += plh_b + s(10);
        }

        let key_col_w = s(148).min(w / 3);
        let val_x = x + s(14) + key_col_w;
        let val_max_w = (w - key_col_w - s(28)).max(s(80));
        for (k_lbl, v_txt) in [
            (crate::l10n::tr_for(loc, "Personalize"), prev.personalize),
            (crate::l10n::tr_for(loc, "Settings"), prev.settings),
            (crate::l10n::tr_for(loc, "Shut down"), prev.shut_down),
            (crate::l10n::tr_for(loc, "Task Manager"), prev.task_manager),
        ] {
            let k_el = text.elide_right(k_lbl, key_col_w - s(8), 13.0, scale, FontRole::UiRegular);
            surf.draw_text(text, x + s(14), py + pa_r, val_x - s(6), &k_el, 13.0, scale, FontRole::UiRegular, at.dim);
            let vel = text.elide_right(v_txt, val_max_w, 13.0, scale, FontRole::UiBold);
            surf.draw_text(text, val_x, py + pa_r, x + w - s(14), &vel, 13.0, scale, FontRole::UiBold, at.text);
            py += row_step;
        }
        py += s(8);

        let apply_lbl = crate::l10n::tr_for(loc, "Apply");
        let apply_w = (text.measure_width(apply_lbl, 13.5, scale, FontRole::UiRegular) + s(28))
            .max(s(108))
            .min(w - s(28));
        let pending = prev.code != active_meta.code;
        draw_styled_btn(
            surf,
            text,
            hits,
            at,
            "live:lang_apply",
            apply_lbl,
            x + s(14),
            py,
            apply_w,
            btn_h,
            true,
            true,
            view.hover_id,
            scale,
        );
        let mut next_x = x + s(14) + apply_w + s(10);
        if !has_full_pack {
            let dl_lbl = crate::l10n::tr_for(loc, "Download pack (~330 KB)");
            let dl_w = (text.measure_width(dl_lbl, 13.0, scale, FontRole::UiRegular) + s(24))
                .max(s(140))
                .min((x + w - s(14) - next_x).max(s(110)));
            let dl_id = format!("live:lang_download_pack:{}", prev.code);
            draw_styled_btn(
                surf,
                text,
                hits,
                at,
                &dl_id,
                dl_lbl,
                next_x,
                py,
                dl_w,
                btn_h,
                false,
                true,
                view.hover_id,
                scale,
            );
            next_x += dl_w + s(10);
        }
        let note = crate::l10n::tr_lang_apply_note(
            loc,
            pending,
            prev.code,
            prev.posix_locale,
            prev.font_family_hint,
        );
        let (na, _, nlh) = text.line_metrics(12.5, scale, FontRole::UiRegular);
        let note_x = next_x;
        if x + w - s(14) > note_x + s(40) {
            let note_el = text.elide_right(&note, (x + w - s(14) - note_x).max(s(40)), 12.5, scale, FontRole::UiRegular);
            surf.draw_text(text, note_x, py + (btn_h - nlh) / 2 + na, x + w - s(14), &note_el, 12.5, scale, FontRole::UiRegular, at.dim);
        }
    }
    y += prev_card_h + s(10);

    // Optional on-demand CJK / complex-script IME & font pack card
    let extra_target = lang_picker::language_extra_pack(selected_meta.code)
        .map(|p| (selected_meta, p))
        .or_else(|| lang_picker::language_extra_pack(active_meta.code).map(|p| (active_meta, p)));
    if let Some((pack_meta, pack)) = extra_target {
        let (pack_title, pack_desc) = crate::l10n::tr_lang_extra_pack(loc, &pack);
        let inner_w = (w - s(28)).max(s(120));
        let desc_lines = wrap_lines(text, pack_desc, inner_w, 12.5, scale, FontRole::UiRegular, 3);
        let pkg_text = crate::l10n::format_lang_apt_pkgs(loc, pack.apt_packages);
        let pkg_lines = wrap_lines(text, &pkg_text, inner_w, 12.0, scale, FontRole::Mono, 4);
        let ime_note = if pack.needs_fcitx5 {
            Some(crate::l10n::format_lang_ime_env(loc, lang_picker::IME_DROPIN_FILENAME))
        } else {
            None
        };
        let ime_lines = ime_note
            .as_deref()
            .map(|n| wrap_lines(text, n, inner_w, 12.0, scale, FontRole::UiRegular, 2))
            .unwrap_or_default();

        let (ea_b, _, elh_b) = text.line_metrics(14.5, scale, FontRole::UiBold);
        let (ea_t, _, elh_t) = text.line_metrics(13.0, scale, FontRole::UiBold);
        let (ea_d, _, elh_d) = text.line_metrics(12.5, scale, FontRole::UiRegular);
        let (ea_m, _, elh_m) = text.line_metrics(12.0, scale, FontRole::Mono);
        let (ea_u, _, elh_u) = text.line_metrics(12.0, scale, FontRole::UiRegular);

        let desc_h = (desc_lines.len() as i32) * (elh_d + s(2));
        let pkg_h = (pkg_lines.len() as i32) * (elh_m + s(2));
        let ime_h = if ime_lines.is_empty() {
            0
        } else {
            (ime_lines.len() as i32) * (elh_u + s(2)) + s(4)
        };
        let extra_card_h =
            s(14) + elh_b + s(6) + elh_t + s(4) + desc_h + s(6) + pkg_h + ime_h + s(10) + btn_h + s(14);

        if vis(y, extra_card_h) {
            draw_styled_card(surf, at, x, y, w, extra_card_h, at.card_bg, at.border);
            let mut ey = y + s(14);
            let mut hdr_right = x + w - s(14);
            hdr_right -= draw_pill_badge_rtl(
                surf,
                text,
                at,
                hdr_right,
                ey + elh_b / 2,
                pack_meta.code,
                at.accent,
                true,
                scale,
            );
            hdr_right -= draw_pill_badge_rtl(
                surf,
                text,
                at,
                hdr_right,
                ey + elh_b / 2,
                crate::l10n::tr_for(loc, if pack.needs_fcitx5 { "Fcitx5 IME" } else { "Noto Fonts" }),
                if pack.needs_fcitx5 { at.ok } else { at.dim },
                false,
                scale,
            );
            let hdr_el = text.elide_right(
                crate::l10n::tr_for(loc, "Optional Language Input & Fonts Pack"),
                (hdr_right - x - s(20)).max(s(80)),
                14.5,
                scale,
                FontRole::UiBold,
            );
            surf.draw_text(
                text,
                x + s(14),
                ey + ea_b,
                hdr_right - s(6),
                &hdr_el,
                14.5,
                scale,
                FontRole::UiBold,
                at.text,
            );
            ey += elh_b + s(6);

            let title_el = text.elide_right(pack_title, inner_w, 13.0, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                x + s(14),
                ey + ea_t,
                x + w - s(14),
                &title_el,
                13.0,
                scale,
                FontRole::UiBold,
                at.accent,
            );
            ey += elh_t + s(4);

            for line in &desc_lines {
                surf.draw_text(
                    text,
                    x + s(14),
                    ey + ea_d,
                    x + w - s(14),
                    line,
                    12.5,
                    scale,
                    FontRole::UiRegular,
                    at.dim,
                );
                ey += elh_d + s(2);
            }
            ey += s(6);

            for line in &pkg_lines {
                surf.draw_text(
                    text,
                    x + s(14),
                    ey + ea_m,
                    x + w - s(14),
                    line,
                    12.0,
                    scale,
                    FontRole::Mono,
                    at.text,
                );
                ey += elh_m + s(2);
            }
            if !ime_lines.is_empty() {
                ey += s(4);
                for line in &ime_lines {
                    surf.draw_text(
                        text,
                        x + s(14),
                        ey + ea_u,
                        x + w - s(14),
                        line,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        at.dim,
                    );
                    ey += elh_u + s(2);
                }
            }
            ey += s(10);

            let btn_lbl = crate::l10n::tr_for(loc, "Install Input & Fonts Pack…");
            let btn_w = (text.measure_width(btn_lbl, 13.5, scale, FontRole::UiRegular) + s(28))
                .min(inner_w)
                .max(s(220));
            let btn_id = format!("live:lang_install_extras:{}", pack_meta.code);
            draw_styled_btn(
                surf,
                text,
                hits,
                at,
                &btn_id,
                btn_lbl,
                x + s(14),
                ey,
                btn_w,
                btn_h,
                true,
                true,
                view.hover_id,
                scale,
            );
        }
        y += extra_card_h + s(10);
    }

    // Section 2: Keyboard Layouts & Input Switching
    y = draw_section_heading(
        surf,
        text,
        pal,
        x,
        y,
        w,
        ph,
        crate::l10n::tr_for(loc, "Keyboard layouts & input switching"),
        scale,
    );
    if let Some(dt) = view.timelang_state {
        y = draw_xkb_controls(surf, text, hits, pal, at, view, dt, x, y, w, ph, false, scale);
    } else {
        y = draw_loading_card(
            surf,
            text,
            at,
            x,
            y,
            w,
            ph,
            crate::l10n::tr_for(loc, "Reading active XKB keyboard layouts (setxkbmap -query)…"),
            scale,
        );
    }

    // Section 3: Region & Number / Date / Time Format Summary Card
    y = draw_section_heading(
        surf,
        text,
        pal,
        x,
        y,
        w,
        ph,
        crate::l10n::tr_for(loc, "Region & number, date, and time formats"),
        scale,
    );
    let clock_mode = view.timelang_state.map_or("system", |dt| dt.clock_mode.as_str());
    let reg = lang_picker::region_summary_for(selected_meta.code, clock_mode, None);
    let mut reg_rows = vec![
        (crate::l10n::tr_for(loc, "POSIX locale"), reg.posix_locale.to_string()),
        (
            crate::l10n::tr_for(loc, "24h / 12h clock"),
            crate::l10n::format_lang_clock_row(
                loc,
                reg.clock_mode_label,
                reg.time_24h_example,
                reg.time_12h_example,
            ),
        ),
        (
            crate::l10n::tr_for(loc, "Date format"),
            crate::l10n::format_lang_date_row(loc, reg.date_format_label, reg.date_example),
        ),
        (crate::l10n::tr_for(loc, "Number format"), reg.number_example.to_string()),
        (
            crate::l10n::tr_for(loc, "First day of week"),
            crate::l10n::tr_for(loc, reg.week_start).to_string(),
        ),
        (
            crate::l10n::tr_for(loc, "Active shell locale"),
            format!("{} — {} [{}]", active_meta.native_name, active_meta.english_name, active_meta.code),
        ),
    ];
    if let Some(dt) = view.timelang_state {
        let locs = if dt.installed_locales.is_empty() {
            dt.system_lang.clone()
        } else {
            dt.installed_locales.join(" · ")
        };
        reg_rows.push((crate::l10n::tr_for(loc, "Active system LANG"), dt.system_lang.clone()));
        reg_rows.push((crate::l10n::tr_for(loc, "Installed system locales"), locs));
    }
    y = draw_kv_card(surf, text, at, x, y, w, ph, &reg_rows, scale);
    y
}

/// Today's local date and time in the chosen regional formats (the "Live" preview rows).
fn region_preview_now(date_fmt: &str, clock_mode: &str) -> (String, String) {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&now, &mut tm);
    }
    format_region_preview(
        date_fmt,
        clock_mode,
        (tm.tm_year + 1900, (tm.tm_mon + 1) as u32, tm.tm_mday as u32),
        (tm.tm_hour as u32, tm.tm_min as u32),
    )
}

/// Format a date and a time the way the Region page's preview shows them.
pub fn format_region_preview(
    date_fmt: &str,
    clock_mode: &str,
    (y, mo, d): (i32, u32, u32),
    (h, mi): (u32, u32),
) -> (String, String) {
    let date = match date_fmt {
        "YYYY-MM-DD" => format!("{y:04}-{mo:02}-{d:02}"),
        "MM/DD/YYYY" => format!("{mo:02}/{d:02}/{y:04}"),
        "DD/MM/YYYY" => format!("{d:02}/{mo:02}/{y:04}"),
        _ => format!("{d:02}.{mo:02}.{y:04}"),
    };
    let time = if clock_mode == "12" {
        let h12 = if h % 12 == 0 { 12 } else { h % 12 };
        format!("{h12}:{mi:02} {}", if h < 12 { "AM" } else { "PM" })
    } else {
        format!("{h:02}:{mi:02}")
    };
    (date, time)
}

#[allow(clippy::too_many_arguments)]
fn measure_pill_row_height(text: &mut TextEngine, labels: &[&str], w: i32, scale: f32) -> i32 {
    let s = |v: i32| sc(v, scale);
    let bh = s(32);
    let gap = s(8);
    let mut cx = 0;
    let mut cy = s(6);
    for label in labels {
        let bw = (text.measure_width(label, 13.5, scale, FontRole::UiRegular) + s(32))
            .max(s(84))
            .min(w);
        if cx > 0 && cx + bw > w {
            cx = 0;
            cy += bh + gap;
        }
        cx += bw + gap;
    }
    cy + bh + s(8)
}

fn card_slider_height(text: &mut TextEngine, w: i32, desc: &str, scale: f32) -> i32 {
    let s = |v: i32| sc(v, scale);
    let (_, _, llh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
    let mut h = s(6) + llh + s(6) + s(24) + s(4);
    if !desc.is_empty() {
        let lines = wrap_lines(text, desc, w, 12.5, scale, FontRole::UiRegular, 6);
        let (_, _, dlh) = text.line_metrics(12.5, scale, FontRole::UiRegular);
        h += (lines.len() as i32) * (dlh + s(2));
    }
    h + s(6)
}

#[allow(clippy::too_many_arguments)]
fn draw_card_slider_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    sliders: &mut Vec<SliderTrack>,
    pal: &Palette,
    at: &AdvTheme,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    key: &str,
    label: &str,
    val: i64,
    min: i64,
    max: i64,
    step: i64,
    val_label: &str,
    desc: &str,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    y += s(6);
    let (la, _, llh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
    if vis(y, llh) {
        surf.draw_text(text, x, y + la, x + w, label, 14.5, scale, FontRole::UiRegular, at.text);
    }
    y += llh + s(6);

    let max = max.max(min);
    let clamped = val.clamp(min, max);
    let tw = s(300).min(w - s(110)).max(s(120));
    let th = s(24);
    if vis(y, th) {
        let frac = if max > min {
            ((clamped - min) as f32 / (max - min) as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let cy = y + th / 2;
        let fill_w = ((tw as f32) * frac).round() as i32;
        surf.fill_rect(x, cy - s(1).max(1), tw, s(2).max(2), pal.groove);
        surf.fill_rect(x, cy - s(1).max(1), fill_w, s(2).max(2), at.accent);
        let kx = x + fill_w;
        fill_round_rect(surf, kx - s(4), cy - s(11), s(8), s(22), s(4) as f32, at.accent, 255);
        let (va, _, vlh) = text.line_metrics(13.0, scale, FontRole::UiRegular);
        let v_el = text.elide_right(val_label, (w - tw - s(16)).max(s(36)), 13.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x + tw + s(14),
            y + (th - vlh) / 2 + va,
            x + w,
            &v_el,
            13.0,
            scale,
            FontRole::UiRegular,
            at.dim,
        );
        hits.push(HitRect {
            id: format!("slider:{key}"),
            x: x - s(6),
            y,
            w: tw + s(12),
            h: th,
            cursor: CursorKind::Pointer,
        });
        sliders.push(SliderTrack {
            key: key.to_string(),
            x,
            w: tw,
            min,
            max,
            step,
        });
    }
    y += th + s(4);
    if !desc.is_empty() {
        y = draw_wrapped_dim(surf, text, x, y, w, ph, desc, 12.5, at.dim, scale);
    }
    y + s(6)
}

fn card_toggle_height(text: &mut TextEngine, w: i32, desc: &str, scale: f32) -> i32 {
    let s = |v: i32| sc(v, scale);
    let (_, _, llh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
    let mut h = s(6) + llh + s(6) + s(20) + s(6);
    if !desc.is_empty() {
        let lines = wrap_lines(text, desc, w, 12.5, scale, FontRole::UiRegular, 6);
        let (_, _, dlh) = text.line_metrics(12.5, scale, FontRole::UiRegular);
        h += (lines.len() as i32) * (dlh + s(2));
    }
    h + s(6)
}

#[allow(clippy::too_many_arguments)]
fn draw_card_toggle_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    at: &AdvTheme,
    loc: &str,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    hit_id: &str,
    label: &str,
    on: bool,
    desc: &str,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    y += s(6);
    let (la, _, llh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
    if vis(y, llh) {
        let el = text.elide_right(label, w, 14.5, scale, FontRole::UiRegular);
        surf.draw_text(text, x, y + la, x + w, &el, 14.5, scale, FontRole::UiRegular, at.text);
    }
    y += llh + s(6);
    let sw_w = s(44);
    let sw_h = s(20);
    if vis(y, sw_h + s(4)) {
        draw_toggle_switch(surf, x, y, scale, on, true, at.accent, at.text, at.light);
        let state_lbl = crate::l10n::on_off(loc, on);
        let (sa, _, slh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x + sw_w + s(12),
            y + (sw_h - slh) / 2 + sa,
            x + w,
            state_lbl,
            14.0,
            scale,
            FontRole::UiRegular,
            at.text,
        );
        let state_w = text.measure_width(state_lbl, 14.0, scale, FontRole::UiRegular);
        hits.push(HitRect {
            id: hit_id.into(),
            x,
            y: y - s(2),
            w: (sw_w + s(18) + state_w).max(sw_w + s(56)).min(w),
            h: sw_h + s(4),
            cursor: CursorKind::Pointer,
        });
    }
    y += sw_h + s(6);
    if !desc.is_empty() {
        y = draw_wrapped_dim(surf, text, x, y, w, ph, desc, 12.5, at.dim, scale);
    }
    y + s(6)
}

#[allow(clippy::too_many_arguments)]
fn draw_a11y_vision_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    sliders: &mut Vec<SliderTrack>,
    pal: &Palette,
    at: &AdvTheme,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    use crate::a11y_page;
    use nfua_common_rs::a11y::{ColorVisionMode, ORCA_APT_PACKAGES};

    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    let loc = crate::l10n::view_locale(view.active_locale);
    let cfg = &view.a11y_cfg;
    let strength = cfg.clamped_color_vision_strength();
    let ix = x + s(16);
    let iw = (w - s(32)).max(s(140));

    // =========================================================================
    // Card 1 — Color Filters (Color Vision)
    // =========================================================================
    let c1_sub = crate::l10n::tr_for(
        loc,
        "LMS Daltonization shifts lost red-green or blue-yellow contrast onto visible color channels with a real-time swatch & status preview.",
    );
    let c1_sub_lines = wrap_lines(text, c1_sub, iw, 13.0, scale, FontRole::UiRegular, 4);
    let mode_labels: Vec<&str> = ColorVisionMode::ALL
        .iter()
        .map(|m| crate::l10n::tr_a11y_mode_pill(loc, *m))
        .collect();
    let preset_labels: Vec<&str> = a11y_page::STRENGTH_PRESETS
        .iter()
        .map(|(preset, l)| crate::l10n::tr_a11y_strength_preset(loc, *preset, l))
        .collect();

    let (_, _, c1_th) = text.line_metrics(15.5, scale, FontRole::UiBold);
    let (_, _, c1_dh) = text.line_metrics(13.0, scale, FontRole::UiRegular);
    let (_, _, c1_mh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
    let (_, _, prev_hh) = text.line_metrics(13.0, scale, FontRole::UiBold);
    let (_, _, det_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    let mode_pills_h = measure_pill_row_height(text, &mode_labels, iw, scale);
    let strength_slider_h = card_slider_height(text, iw, "", scale);
    let preset_pills_h = measure_pill_row_height(text, &preset_labels, iw, scale);

    let sw_h = s(28);
    let pill_h = s(24);
    let prev_box_h = s(12) + prev_hh + s(8) + sw_h + s(6) + sw_h + s(10) + pill_h + s(12);
    let c1_det_txt = crate::l10n::tr_for(
        loc,
        "Stored in: ~/.config/nfua/shell/a11y.json (color_vision_mode, color_vision_strength)",
    );
    let c1_det_lines = if view.show_details {
        wrap_lines(text, c1_det_txt, iw, 12.0, scale, FontRole::UiRegular, 2)
    } else {
        Vec::new()
    };
    let c1_det_h = if c1_det_lines.is_empty() {
        0
    } else {
        s(8) + (c1_det_lines.len() as i32) * (det_lh + s(2))
    };

    let c1_h = s(14)
        + c1_th
        + s(6)
        + (c1_sub_lines.len() as i32) * (c1_dh + s(2))
        + s(10)
        + c1_mh
        + s(4)
        + mode_pills_h
        + s(4)
        + strength_slider_h
        + preset_pills_h
        + s(6)
        + prev_box_h
        + c1_det_h
        + s(14);

    if vis(y, c1_h) {
        draw_styled_card(surf, at, x, y, w, c1_h, at.card_bg, at.border);
        let mut cy = y + s(14);

        let (ta, _, _) = text.line_metrics(15.5, scale, FontRole::UiBold);
        let badge_lbl = if cfg.color_vision_mode == ColorVisionMode::Off {
            crate::l10n::tr_for(loc, "Off").to_string()
        } else {
            format!("{} · {strength}%", crate::l10n::tr_a11y_mode_short(loc, cfg.color_vision_mode))
        };
        let badge_tone = if cfg.color_vision_mode == ColorVisionMode::Off {
            at.dim
        } else {
            at.accent
        };
        let mut hdr_right = x + w - s(14);
        hdr_right -= draw_pill_badge_rtl(
            surf,
            text,
            at,
            hdr_right,
            cy + c1_th / 2,
            &badge_lbl,
            badge_tone,
            false,
            scale,
        );
        let c1_title_el = text.elide_right(
            crate::l10n::tr_for(loc, "Color Filters (Color Vision)"),
            (hdr_right - ix - s(8)).max(s(60)),
            15.5,
            scale,
            FontRole::UiBold,
        );
        surf.draw_text(
            text,
            ix,
            cy + ta,
            hdr_right - s(4),
            &c1_title_el,
            15.5,
            scale,
            FontRole::UiBold,
            at.text,
        );
        cy += c1_th + s(6);

        let (da, _, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);
        for ln in &c1_sub_lines {
            if vis(cy, c1_dh) {
                surf.draw_text(text, ix, cy + da, ix + iw, ln, 13.0, scale, FontRole::UiRegular, at.dim);
            }
            cy += c1_dh + s(2);
        }
        cy += s(10);

        let (ma, _, _) = text.line_metrics(13.5, scale, FontRole::UiRegular);
        if vis(cy, c1_mh) {
            surf.draw_text(
                text,
                ix,
                cy + ma,
                ix + iw,
                crate::l10n::tr_for(loc, "Color filter mode"),
                13.5,
                scale,
                FontRole::UiRegular,
                at.text,
            );
        }
        cy += c1_mh + s(4);

        let mode_pills: Vec<(String, String, bool)> = ColorVisionMode::ALL
            .iter()
            .map(|m| {
                (
                    format!("live:a11y_cv_mode:{}", m.as_str()),
                    crate::l10n::tr_a11y_mode_pill(loc, *m).to_string(),
                    cfg.color_vision_mode == *m,
                )
            })
            .collect();
        cy = draw_live_pill_row(surf, text, hits, at, view, ix, cy, iw, ph, &mode_pills, scale);
        cy += s(4);

        let strength_lbl = format!("{strength}%");
        cy = draw_card_slider_row(
            surf,
            text,
            hits,
            sliders,
            pal,
            at,
            ix,
            cy,
            iw,
            ph,
            "live_a11y_cv_strength",
            crate::l10n::tr_for(loc, "Filter strength"),
            i64::from(strength),
            0,
            100,
            1,
            &strength_lbl,
            "",
            scale,
        );

        let preset_pills: Vec<(String, String, bool)> = a11y_page::STRENGTH_PRESETS
            .iter()
            .map(|(preset, lbl)| {
                let pct = preset.percent();
                (
                    format!("live:a11y_cv_preset:{pct}"),
                    crate::l10n::tr_a11y_strength_preset(loc, *preset, lbl).to_string(),
                    strength == pct,
                )
            })
            .collect();
        cy = draw_live_pill_row(surf, text, hits, at, view, ix, cy, iw, ph, &preset_pills, scale);
        cy += s(6);

        // Live Visual Color-Strip Preview box
        if vis(cy, prev_box_h) {
            draw_styled_card(surf, at, ix, cy, iw, prev_box_h, at.card_alt, at.border);
            let px = ix + s(12);
            let pw_in = (iw - s(24)).max(s(120));
            let mut py = cy + s(12);

            let (pa, _, _) = text.line_metrics(13.0, scale, FontRole::UiBold);
            let summary = if cfg.color_vision_mode == ColorVisionMode::Off || strength == 0 {
                crate::l10n::tr_for(loc, "Identity (No filter)").to_string()
            } else {
                format!(
                    "{} ({strength}%)",
                    crate::l10n::tr_a11y_mode_short(loc, cfg.color_vision_mode)
                )
            };
            let sum_w = text.measure_width(&summary, 12.0, scale, FontRole::Mono);
            let (sa, _, _) = text.line_metrics(12.0, scale, FontRole::Mono);
            let hdr_max_w = (pw_in - sum_w - s(10)).max(s(60));
            let hdr_el = text.elide_right(
                crate::l10n::tr_for(loc, "Live Visual Preview"),
                hdr_max_w,
                13.0,
                scale,
                FontRole::UiBold,
            );
            surf.draw_text(
                text,
                px,
                py + pa,
                px + hdr_max_w,
                &hdr_el,
                13.0,
                scale,
                FontRole::UiBold,
                at.text,
            );
            surf.draw_text(
                text,
                px + pw_in - sum_w,
                py + sa + s(1),
                px + pw_in,
                &summary,
                12.0,
                scale,
                FontRole::Mono,
                at.dim,
            );
            py += prev_hh + s(8);

            let lbl_w = s(98).min(pw_in / 4);
            let strip_x = px + lbl_w + s(8);
            let strip_w = (pw_in - lbl_w - s(8)).max(s(90));
            let sw_gap = s(4);
            let sw_w = ((strip_w - 5 * sw_gap) / 6).max(s(10));
            let swatches = a11y_page::preview_swatches(cfg);
            let (la, _, llh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let (swa, _, swlh) = text.line_metrics(11.0, scale, FontRole::UiBold);
            let sw_rad = if at.modern { s(4) as f32 } else { 0.0 };

            // Top row = Original swatches
            let orig_el = text.elide_right(
                crate::l10n::tr_for(loc, "Original"),
                lbl_w,
                12.0,
                scale,
                FontRole::UiRegular,
            );
            surf.draw_text(
                text,
                px,
                py + (sw_h - llh) / 2 + la,
                px + lbl_w,
                &orig_el,
                12.0,
                scale,
                FontRole::UiRegular,
                at.dim,
            );
            for (idx, (name, orig_rgb, _)) in swatches.iter().enumerate() {
                let sx = strip_x + (idx as i32) * (sw_w + sw_gap);
                let bdr = blend_rgb(at.border, *orig_rgb, 0.35);
                if sw_rad > 0.0 {
                    fill_round_rect(surf, sx, py, sw_w, sw_h, sw_rad, *orig_rgb, 255);
                    stroke_round_rect(surf, sx, py, sw_w, sw_h, sw_rad, 1.0, bdr);
                } else {
                    surf.fill_rect(sx, py, sw_w, sw_h, *orig_rgb);
                    surf.stroke_rect(sx, py, sw_w, sw_h, 1, bdr);
                }
                let sw_lbl = crate::l10n::tr_a11y_swatch(loc, name);
                let el = text.elide_right(sw_lbl, (sw_w - s(4)).max(s(6)), 11.0, scale, FontRole::UiBold);
                let tw = text.measure_width(&el, 11.0, scale, FontRole::UiBold);
                let ink = theme::contrast_ink(*orig_rgb);
                surf.draw_text(
                    text,
                    sx + ((sw_w - tw) / 2).max(s(2)),
                    py + (sw_h - swlh) / 2 + swa,
                    sx + sw_w - s(2),
                    &el,
                    11.0,
                    scale,
                    FontRole::UiBold,
                    ink,
                );
            }
            py += sw_h + s(6);

            // Bottom row = Live Corrected preview
            let corr_el = text.elide_right(
                crate::l10n::tr_for(loc, "Corrected"),
                lbl_w,
                12.0,
                scale,
                FontRole::UiRegular,
            );
            surf.draw_text(
                text,
                px,
                py + (sw_h - llh) / 2 + la,
                px + lbl_w,
                &corr_el,
                12.0,
                scale,
                FontRole::UiRegular,
                at.dim,
            );
            for (idx, (name, _, corr_rgb)) in swatches.iter().enumerate() {
                let sx = strip_x + (idx as i32) * (sw_w + sw_gap);
                let bdr = blend_rgb(at.border, *corr_rgb, 0.35);
                if sw_rad > 0.0 {
                    fill_round_rect(surf, sx, py, sw_w, sw_h, sw_rad, *corr_rgb, 255);
                    stroke_round_rect(surf, sx, py, sw_w, sw_h, sw_rad, 1.0, bdr);
                } else {
                    surf.fill_rect(sx, py, sw_w, sw_h, *corr_rgb);
                    surf.stroke_rect(sx, py, sw_w, sw_h, 1, bdr);
                }
                let sw_lbl = crate::l10n::tr_a11y_swatch(loc, name);
                let el = text.elide_right(sw_lbl, (sw_w - s(4)).max(s(6)), 11.0, scale, FontRole::UiBold);
                let tw = text.measure_width(&el, 11.0, scale, FontRole::UiBold);
                let ink = theme::contrast_ink(*corr_rgb);
                surf.draw_text(
                    text,
                    sx + ((sw_w - tw) / 2).max(s(2)),
                    py + (sw_h - swlh) / 2 + swa,
                    sx + sw_w - s(2),
                    &el,
                    11.0,
                    scale,
                    FontRole::UiBold,
                    ink,
                );
            }
            py += sw_h + s(10);

            // Live Status Pills row (OK / Warning / Error)
            let pills_hdr_el = text.elide_right(
                crate::l10n::tr_for(loc, "Status Pills"),
                lbl_w,
                12.0,
                scale,
                FontRole::UiRegular,
            );
            surf.draw_text(
                text,
                px,
                py + (pill_h - llh) / 2 + la,
                px + lbl_w,
                &pills_hdr_el,
                12.0,
                scale,
                FontRole::UiRegular,
                at.dim,
            );
            let (ok_rgb, warn_rgb, err_rgb) = a11y_page::preview_status_pills(cfg, !at.light);
            let pill_gap = s(8);
            let max_pill_w = ((strip_w - 2 * pill_gap) / 3).max(s(24));
            let (pa_p, _, plh_p) = text.line_metrics(11.5, scale, FontRole::UiBold);
            let pill_rad = if at.modern { s(6) as f32 } else { 0.0 };
            let mut spx = strip_x;
            for (lbl_en, prgb) in [("OK", ok_rgb), ("Warning", warn_rgb), ("Error", err_rgb)] {
                let lbl = crate::l10n::tr_for(loc, lbl_en);
                let pw_p = (text.measure_width(lbl, 11.5, scale, FontRole::UiBold) + s(24))
                    .max(s(52))
                    .min(max_pill_w);
                let pbdr = blend_rgb(at.border, prgb, 0.35);
                if pill_rad > 0.0 {
                    fill_round_rect(surf, spx, py, pw_p, pill_h, pill_rad, prgb, 255);
                    stroke_round_rect(surf, spx, py, pw_p, pill_h, pill_rad, 1.0, pbdr);
                } else {
                    surf.fill_rect(spx, py, pw_p, pill_h, prgb);
                    surf.stroke_rect(spx, py, pw_p, pill_h, 1, pbdr);
                }
                let el = text.elide_right(lbl, (pw_p - s(6)).max(s(8)), 11.5, scale, FontRole::UiBold);
                let tw = text.measure_width(&el, 11.5, scale, FontRole::UiBold);
                let ink = theme::contrast_ink(prgb);
                surf.draw_text(
                    text,
                    spx + ((pw_p - tw) / 2).max(s(3)),
                    py + (pill_h - plh_p) / 2 + pa_p,
                    spx + pw_p - s(2),
                    &el,
                    11.5,
                    scale,
                    FontRole::UiBold,
                    ink,
                );
                spx += pw_p + pill_gap;
            }
        }
        cy += prev_box_h;

        if !c1_det_lines.is_empty() {
            cy += s(8);
            let (fa, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            for ln in &c1_det_lines {
                if vis(cy, det_lh) {
                    surf.draw_text(text, ix, cy + fa, ix + iw, ln, 12.0, scale, FontRole::UiRegular, at.dim);
                }
                cy += det_lh + s(2);
            }
        }
    }
    y += c1_h + s(12);

    // =========================================================================
    // Card 2 — Screen Reader & AT-SPI2 Bridge
    // =========================================================================
    let sr_desc = crate::l10n::tr_for(
        loc,
        "Announces focused controls, dialogs, and live status regions over Speech Dispatcher (SSIP).",
    );
    let bridge_desc = crate::l10n::tr_for(
        loc,
        "Exposes the pure-Rust semantic widget tree on org.a11y.Bus for assistive tools (0.5 ns idle gate when off).",
    );
    let rate_desc = crate::l10n::tr_for(
        loc,
        "Adjusts Speech Dispatcher speaking speed (-100 slowest to +100 fastest).",
    );
    let orca_desc = crate::l10n::tr_for(
        loc,
        "On-demand screen reader & speech bundle (kept optional so the base OS stays lean):",
    );
    let orca_pkgs = crate::l10n::format_lang_apt_pkgs(loc, ORCA_APT_PACKAGES);

    let c2_sr_h = card_toggle_height(text, iw, sr_desc, scale);
    let c2_br_h = card_toggle_height(text, iw, bridge_desc, scale);
    let c2_rate_h = card_slider_height(text, iw, rate_desc, scale);

    let (_, _, c2_th) = text.line_metrics(15.5, scale, FontRole::UiBold);
    let (_, _, orca_th) = text.line_metrics(13.5, scale, FontRole::UiBold);
    let (_, _, orca_dh) = text.line_metrics(12.5, scale, FontRole::UiRegular);
    let (_, _, orca_mh) = text.line_metrics(12.0, scale, FontRole::Mono);
    let orca_desc_lines = wrap_lines(text, orca_desc, iw, 12.5, scale, FontRole::UiRegular, 3);
    let orca_pkg_lines = wrap_lines(text, &orca_pkgs, iw, 12.0, scale, FontRole::Mono, 3);
    let c2_btn_h = s(32);

    let c2_det_txt = crate::l10n::tr_for(
        loc,
        "Stored in: ~/.config/nfua/shell/a11y.json (screen_reader, atspi_bridge, speech_rate)",
    );
    let c2_det_lines = if view.show_details {
        wrap_lines(text, c2_det_txt, iw, 12.0, scale, FontRole::UiRegular, 2)
    } else {
        Vec::new()
    };
    let c2_det_h = if c2_det_lines.is_empty() {
        0
    } else {
        s(8) + (c2_det_lines.len() as i32) * (det_lh + s(2))
    };

    let c2_orca_h = s(10)
        + orca_th
        + s(4)
        + (orca_desc_lines.len() as i32) * (orca_dh + s(2))
        + s(4)
        + (orca_pkg_lines.len() as i32) * (orca_mh + s(2))
        + s(10)
        + c2_btn_h;

    let c2_h = s(14)
        + c2_th
        + s(8)
        + c2_sr_h
        + s(5)
        + c2_br_h
        + s(5)
        + c2_rate_h
        + s(5)
        + c2_orca_h
        + c2_det_h
        + s(14);

    if vis(y, c2_h) {
        draw_styled_card(surf, at, x, y, w, c2_h, at.card_bg, at.border);
        let mut cy = y + s(14);

        let (ta, _, _) = text.line_metrics(15.5, scale, FontRole::UiBold);
        let bridge_active = cfg.should_enable_bridge();
        let (br_lbl, br_tone) = if bridge_active {
            (crate::l10n::tr_for(loc, "Bridge Active"), at.ok)
        } else {
            (crate::l10n::tr_for(loc, "Idle"), at.dim)
        };
        let mut hdr_right = x + w - s(14);
        hdr_right -= draw_pill_badge_rtl(
            surf,
            text,
            at,
            hdr_right,
            cy + c2_th / 2,
            br_lbl,
            br_tone,
            false,
            scale,
        );
        let c2_title_el = text.elide_right(
            crate::l10n::tr_for(loc, "Screen Reader & AT-SPI2 Bridge"),
            (hdr_right - ix - s(8)).max(s(60)),
            15.5,
            scale,
            FontRole::UiBold,
        );
        surf.draw_text(
            text,
            ix,
            cy + ta,
            hdr_right - s(4),
            &c2_title_el,
            15.5,
            scale,
            FontRole::UiBold,
            at.text,
        );
        cy += c2_th + s(8);

        cy = draw_card_toggle_row(
            surf,
            text,
            hits,
            at,
            loc,
            ix,
            cy,
            iw,
            ph,
            "live:a11y_toggle:screen_reader",
            crate::l10n::tr_for(loc, "Screen Reader announcements"),
            cfg.screen_reader,
            sr_desc,
            scale,
        );
        if vis(cy, 1) {
            surf.fill_rect(ix, cy + s(2), iw, 1, at.divider);
        }
        cy += s(5);

        cy = draw_card_toggle_row(
            surf,
            text,
            hits,
            at,
            loc,
            ix,
            cy,
            iw,
            ph,
            "live:a11y_toggle:atspi_bridge",
            crate::l10n::tr_for(loc, "AT-SPI2 Accessibility Bridge"),
            cfg.atspi_bridge,
            bridge_desc,
            scale,
        );
        if vis(cy, 1) {
            surf.fill_rect(ix, cy + s(2), iw, 1, at.divider);
        }
        cy += s(5);

        let rate = cfg.clamped_speech_rate();
        let rate_lbl = crate::l10n::tr_a11y_speech_rate(loc, rate);
        cy = draw_card_slider_row(
            surf,
            text,
            hits,
            sliders,
            pal,
            at,
            ix,
            cy,
            iw,
            ph,
            "live_a11y_speech_rate",
            crate::l10n::tr_for(loc, "Speech Rate"),
            i64::from(rate),
            -100,
            100,
            5,
            &rate_lbl,
            rate_desc,
            scale,
        );
        if vis(cy, 1) {
            surf.fill_rect(ix, cy + s(2), iw, 1, at.divider);
        }
        cy += s(5);

        // Orca Screen Reader pack subsection
        cy += s(10);
        let (oa, _, _) = text.line_metrics(13.5, scale, FontRole::UiBold);
        if vis(cy, orca_th) {
            let mut o_right = x + w - s(14);
            let (orca_badge, orca_tone) = if view.a11y_orca_installed {
                (crate::l10n::tr_for(loc, "Installed"), at.ok)
            } else {
                (crate::l10n::tr_for(loc, "Optional APT Pack"), at.dim)
            };
            o_right -= draw_pill_badge_rtl(
                surf,
                text,
                at,
                o_right,
                cy + orca_th / 2,
                orca_badge,
                orca_tone,
                false,
                scale,
            );
            let o_el = text.elide_right(
                crate::l10n::tr_for(loc, "Orca Screen Reader"),
                (o_right - ix - s(8)).max(s(60)),
                13.5,
                scale,
                FontRole::UiBold,
            );
            surf.draw_text(text, ix, cy + oa, o_right - s(4), &o_el, 13.5, scale, FontRole::UiBold, at.text);
        }
        cy += orca_th + s(4);

        let (oda, _, _) = text.line_metrics(12.5, scale, FontRole::UiRegular);
        for ln in &orca_desc_lines {
            if vis(cy, orca_dh) {
                surf.draw_text(text, ix, cy + oda, ix + iw, ln, 12.5, scale, FontRole::UiRegular, at.dim);
            }
            cy += orca_dh + s(2);
        }
        cy += s(4);

        let (oma, _, _) = text.line_metrics(12.0, scale, FontRole::Mono);
        for ln in &orca_pkg_lines {
            if vis(cy, orca_mh) {
                surf.draw_text(text, ix, cy + oma, ix + iw, ln, 12.0, scale, FontRole::Mono, at.text);
            }
            cy += orca_mh + s(2);
        }
        cy += s(10);

        if vis(cy, c2_btn_h) {
            let btn_lbl = crate::l10n::tr_for(loc, "Install Orca Screen Reader…");
            let btn_w = (text.measure_width(btn_lbl, 13.5, scale, FontRole::UiRegular) + s(32))
                .max(s(220))
                .min(iw);
            draw_styled_btn(
                surf,
                text,
                hits,
                at,
                "live:a11y_install_orca",
                btn_lbl,
                ix,
                cy,
                btn_w,
                c2_btn_h,
                !view.a11y_orca_installed && !view.a11y_orca_busy,
                true,
                view.hover_id,
                scale,
            );
        }
        cy += c2_btn_h;

        if !c2_det_lines.is_empty() {
            cy += s(8);
            let (fa, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            for ln in &c2_det_lines {
                if vis(cy, det_lh) {
                    surf.draw_text(text, ix, cy + fa, ix + iw, ln, 12.0, scale, FontRole::UiRegular, at.dim);
                }
                cy += det_lh + s(2);
            }
        }
    }
    y += c2_h + s(12);

    // =========================================================================
    // Card 3 — Visual & Focus Aids
    // =========================================================================
    let hc_desc = crate::l10n::tr_for(
        loc,
        "Boosts borders, selection outlines, and text contrast across NFUA OS shell surfaces.",
    );
    let ring_desc = crate::l10n::tr_for(
        loc,
        "Keeps high-visibility keyboard focus outlines visible even after pointer interactions.",
    );
    let motion_desc = crate::l10n::tr_for(
        loc,
        "Minimizes window springs, animated scene motion, and transition effects.",
    );

    let c3_hc_h = card_toggle_height(text, iw, hc_desc, scale);
    let c3_ring_h = card_toggle_height(text, iw, ring_desc, scale);
    let c3_motion_h = card_toggle_height(text, iw, motion_desc, scale);

    let (_, _, c3_th) = text.line_metrics(15.5, scale, FontRole::UiBold);
    let c3_det_txt = crate::l10n::tr_for(
        loc,
        "Stored in: ~/.config/nfua/shell/a11y.json (high_contrast, always_show_focus_ring, reduce_motion)",
    );
    let c3_det_lines = if view.show_details {
        wrap_lines(text, c3_det_txt, iw, 12.0, scale, FontRole::UiRegular, 2)
    } else {
        Vec::new()
    };
    let c3_det_h = if c3_det_lines.is_empty() {
        0
    } else {
        s(8) + (c3_det_lines.len() as i32) * (det_lh + s(2))
    };

    let c3_h = s(14) + c3_th + s(8) + c3_hc_h + s(5) + c3_ring_h + s(5) + c3_motion_h + c3_det_h + s(14);
    if vis(y, c3_h) {
        draw_styled_card(surf, at, x, y, w, c3_h, at.card_bg, at.border);
        let mut cy = y + s(14);

        let (ta, _, _) = text.line_metrics(15.5, scale, FontRole::UiBold);
        let active_aids = usize::from(cfg.high_contrast)
            + usize::from(cfg.always_show_focus_ring)
            + usize::from(cfg.reduce_motion);
        let aids_lbl = if active_aids == 0 {
            crate::l10n::tr_for(loc, "Standard").to_string()
        } else {
            crate::l10n::format_a11y_active_aids(loc, active_aids)
        };
        let aids_tone = if active_aids == 0 { at.dim } else { at.accent };
        let mut hdr_right = x + w - s(14);
        hdr_right -= draw_pill_badge_rtl(
            surf,
            text,
            at,
            hdr_right,
            cy + c3_th / 2,
            &aids_lbl,
            aids_tone,
            false,
            scale,
        );
        let c3_title_el = text.elide_right(
            crate::l10n::tr_for(loc, "Visual & Focus Aids"),
            (hdr_right - ix - s(8)).max(s(60)),
            15.5,
            scale,
            FontRole::UiBold,
        );
        surf.draw_text(
            text,
            ix,
            cy + ta,
            hdr_right - s(4),
            &c3_title_el,
            15.5,
            scale,
            FontRole::UiBold,
            at.text,
        );
        cy += c3_th + s(8);

        cy = draw_card_toggle_row(
            surf,
            text,
            hits,
            at,
            loc,
            ix,
            cy,
            iw,
            ph,
            "live:a11y_toggle:high_contrast",
            crate::l10n::tr_for(loc, "High Contrast Mode"),
            cfg.high_contrast,
            hc_desc,
            scale,
        );
        if vis(cy, 1) {
            surf.fill_rect(ix, cy + s(2), iw, 1, at.divider);
        }
        cy += s(5);

        cy = draw_card_toggle_row(
            surf,
            text,
            hits,
            at,
            loc,
            ix,
            cy,
            iw,
            ph,
            "live:a11y_toggle:always_show_focus_ring",
            crate::l10n::tr_for(loc, "Always Show Keyboard Focus Rings"),
            cfg.always_show_focus_ring,
            ring_desc,
            scale,
        );
        if vis(cy, 1) {
            surf.fill_rect(ix, cy + s(2), iw, 1, at.divider);
        }
        cy += s(5);

        cy = draw_card_toggle_row(
            surf,
            text,
            hits,
            at,
            loc,
            ix,
            cy,
            iw,
            ph,
            "live:a11y_toggle:reduce_motion",
            crate::l10n::tr_for(loc, "Reduce Motion"),
            cfg.reduce_motion,
            motion_desc,
            scale,
        );

        if !c3_det_lines.is_empty() {
            cy += s(8);
            let (fa, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            for ln in &c3_det_lines {
                if vis(cy, det_lh) {
                    surf.draw_text(text, ix, cy + fa, ix + iw, ln, 12.0, scale, FontRole::UiRegular, at.dim);
                }
                cy += det_lh + s(2);
            }
        }
    }
    y + c3_h + s(12)
}

#[cfg(test)]
mod tests {
    use super::format_region_preview;

    #[test]
    fn test_region_preview_uses_the_given_date_not_a_fixed_sample() {
        // Regression: the "Live date preview" always showed 02.12.2026 19:05.
        let day = (2027, 3, 9);
        assert_eq!(format_region_preview("DD.MM.YYYY", "24", day, (8, 4)), ("09.03.2027".into(), "08:04".into()));
        assert_eq!(format_region_preview("YYYY-MM-DD", "24", day, (23, 59)).0, "2027-03-09");
        assert_eq!(format_region_preview("MM/DD/YYYY", "24", day, (0, 0)).0, "03/09/2027");
        assert_eq!(format_region_preview("DD/MM/YYYY", "24", day, (0, 0)).0, "09/03/2027");
        assert_eq!(format_region_preview("", "12", day, (0, 5)).1, "12:05 AM");
        assert_eq!(format_region_preview("", "12", day, (12, 30)).1, "12:30 PM");
        assert_eq!(format_region_preview("", "12", day, (19, 5)).1, "7:05 PM");
    }
}
