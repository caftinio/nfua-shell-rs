//! Native 200% HiDPI X11 main window for Key Binder (`nfua-keybinder-rs`).
//! 1:1 visual & interactive parity with `nfua_keybinder/app.py`.
//!
//! Uses `nfua_common_rs` toolkit:
//! - `window_geom` (zero-flicker window creation & drift-free geometry persistence)
//! - `xcursor::CursorManager` (themed HiDPI Xcursors)
//! - `wheel::WheelCoalescer::dir_from_button` (natural per-event table scrolling)
//! - `context_menu` (Theme dropdown & right-click context menu with RAII grabs)
//! - `dialogs` (red safety confirmation, About dialog with strict 90° sharp 3×3 NFUA logo, Shortcuts dialog)

use crate::combo::{self, Mods};
use crate::dialogs_ui::{self, EditInit, OverlayDialogAction};
use crate::draw::{self, RectF};
use crate::kb_view::{self, KeyboardCanvas};
use crate::look::{self, Palette};
use crate::model::{is_shown, kind_text, Binding, APP, KINDS, NAME, VERSION};
use crate::readers::CollectResult;
use crate::{apply, gate, journal, layouts, plan, readers, store, xkb};
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::xkb::{self as common_xkb, CoreKeymap};
use serde_json::Value;
use std::collections::HashSet;
use std::env;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, KeyButMask, KeyPressEvent, PropMode,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

/// Fallback re-read of the shell theme when no inotify watch could be set up.
const THEME_POLL_FALLBACK: Duration = Duration::from_secs(5);
const DEFAULT_W_LOGICAL: f32 = 1500.0;
const DEFAULT_H_LOGICAL: f32 = 820.0;
const MIN_W_LOGICAL: f32 = 960.0;
const MIN_H_LOGICAL: f32 = 560.0;

pub struct LaunchOpts {
    pub layer: Option<String>,
    pub key: Option<String>,
    pub group: Option<usize>,
    pub theme_override: Option<String>,
    pub shot_path: Option<PathBuf>,
    pub standalone: bool,
}

#[derive(Default)]
struct UiRects {
    search: RectF,
    search_clear: RectF,
    new_btn: RectF,
    restore_all_btn: RectF,
    overlay_btn: RectF,
    undo_btn: RectF,
    theme_btn: RectF,
    group_btns: Vec<RectF>,
    mod_btns: [RectF; 4],
    kb_area: RectF,
    hint_rect: RectF,
    legend_rect: RectF,
    table_rect: RectF,
    table_header: RectF,
    table_body: RectF,
    splitter: RectF,
    details_rect: RectF,
    tech_link: RectF,
    edit_btn: RectF,
    bind_btn: RectF,
    restore_btn: RectF,
}

struct AppState {
    result: CollectResult,
    canvas: KeyboardCanvas,
    pal: Palette,
    theme_choice: String,
    theme_forced: Option<String>,
    search: String,
    search_focused: bool,
    selected_row: usize,
    table_scroll: usize,
    tech_expanded: bool,
    split_ratio: f32,
    dragging_split: bool,
    hover_pos: (f32, f32),
    last_click_time: Instant,
    last_click_key: Option<String>,
    last_click_row: Option<usize>,
    status_toast: Option<(String, Instant)>,
    rects: UiRects,
}

impl AppState {
    fn new(result: CollectResult, opts: &LaunchOpts) -> Self {
        let theme_choice = look::setting();
        let pal = look::effective_palette(Some(&theme_choice), opts.theme_override.as_deref());
        let mut canvas = KeyboardCanvas::new();
        canvas.sync_keys(&result);
        if let Some(ref l) = opts.layer {
            if let Ok(m) = combo::layer_from_text(l) {
                canvas.layer = m;
            }
        }
        if let Some(g) = opts.group {
            let max_g = result.spec.layouts().len().saturating_sub(1);
            canvas.group = g.min(max_g);
        }
        if let Some(ref k) = opts.key {
            canvas.selected_key = Some(k.to_uppercase());
        }
        Self {
            result,
            canvas,
            pal,
            theme_choice,
            theme_forced: opts.theme_override.clone(),
            search: String::new(),
            search_focused: false,
            selected_row: 0,
            table_scroll: 0,
            tech_expanded: false,
            split_ratio: 0.54,
            dragging_split: false,
            hover_pos: (-1.0, -1.0),
            last_click_time: Instant::now() - Duration::from_secs(10),
            last_click_key: None,
            last_click_row: None,
            status_toast: None,
            rects: UiRects::default(),
        }
    }

    fn reload(&mut self) {
        let sel = self.canvas.selected_key.clone();
        let layer = self.canvas.layer.clone();
        let group = self.canvas.group;
        self.result = readers::collect();
        self.canvas.sync_keys(&self.result);
        self.canvas.selected_key = sel;
        self.canvas.layer = layer;
        let max_g = self.result.spec.layouts().len().saturating_sub(1);
        self.canvas.group = group.min(max_g);
        self.update_search_highlights();
        self.clamp_row();
    }

    fn update_search_highlights(&mut self) {
        let q = self.search.trim();
        if q.is_empty() {
            self.canvas.search_keys.clear();
        } else {
            let mut set = HashSet::new();
            for b in &self.result.bindings {
                if is_shown(&b.state) && b.matches(q) {
                    for k in &b.keys {
                        set.insert(k.clone());
                    }
                }
            }
            self.canvas.search_keys = set;
        }
    }

    fn panel_bindings(&self) -> Vec<&Binding> {
        let q = self.search.trim();
        let layer = &self.canvas.layer;
        let mut bs: Vec<&Binding> = if !q.is_empty() {
            self.result
                .bindings
                .iter()
                .filter(|b| is_shown(&b.state) && b.matches(q))
                .collect()
        } else if let Some(ref key) = self.canvas.selected_key {
            self.result
                .bindings
                .iter()
                .filter(|b| b.keys.iter().any(|k| k == key))
                .collect()
        } else {
            self.result
                .bindings
                .iter()
                .filter(|b| is_shown(&b.state) && &b.mods == layer)
                .collect()
        };
        let state_ord = |s: &str| match s {
            "active" => 0u8,
            "missing" => 1,
            "planned" => 2,
            _ => 3,
        };
        bs.sort_by(|a, b| {
            (
                state_ord(&a.state),
                &a.mods != layer,
                a.mods.len(),
                a.combo_text(),
            )
                .cmp(&(
                    state_ord(&b.state),
                    &b.mods != layer,
                    b.mods.len(),
                    b.combo_text(),
                ))
        });
        bs
    }

    fn clamp_row(&mut self) {
        let len = self.panel_bindings().len();
        if len == 0 {
            self.selected_row = 0;
            self.table_scroll = 0;
        } else if self.selected_row >= len {
            self.selected_row = len - 1;
        }
    }

    fn current_binding(&self) -> Option<&Binding> {
        let list = self.panel_bindings();
        list.get(self.selected_row).copied()
    }

    fn can_edit_current(&self) -> bool {
        let Some(b) = self.current_binding() else {
            return false;
        };
        if b.source.id == "xkb" {
            return true;
        }
        b.keysym.is_some()
            && b.chord.is_none()
            && !b.source.id.starts_with("watcher:")
    }

    fn can_bind_selected_key(&self) -> bool {
        self.canvas
            .selected_key
            .as_deref()
            .map(|k| !k.starts_with("sym:"))
            .unwrap_or(false)
    }

    fn can_restore_current(&self) -> bool {
        let Some(b) = self.current_binding() else {
            return false;
        };
        b.state == "active"
            && ((b.changed && b.source.id.starts_with("xfconf-")) || b.source.id == "remaps")
    }

    fn can_undo(&self) -> bool {
        journal::last_undoable().is_some() && gate::writes_allowed(false).0
    }

    fn set_theme(&mut self, value: &str) {
        let _ = look::save_setting(value);
        self.theme_choice = value.to_string();
        self.theme_forced = None;
        self.pal = look::effective_palette(Some(value), None);
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now() + Duration::from_secs(4)));
    }
}

fn theme_btn_label() -> String {
    if i18n::active_locale() == "en" {
        "Theme ▾".to_string()
    } else {
        format!("{} ▾", i18n::t(MsgKey::Themes))
    }
}

fn search_placeholder() -> String {
    if i18n::active_locale() == "en" {
        "Find: a key (alt+s) or what it does (terminal)".to_string()
    } else {
        format!("{}: alt+s / terminal", i18n::t(MsgKey::Search))
    }
}

/// Standard localized chrome strings resolved through `nfua_common_rs::i18n::t`.
#[cfg(test)]
pub fn chrome_common_labels() -> [&'static str; 9] {
    [
        i18n::t(MsgKey::Search),
        i18n::t(MsgKey::Apply),
        i18n::t(MsgKey::Cancel),
        i18n::t(MsgKey::Close),
        i18n::t(MsgKey::Save),
        i18n::t(MsgKey::Settings),
        i18n::t(MsgKey::Reset),
        i18n::t(MsgKey::Delete),
        i18n::t(MsgKey::Ok),
    ]
}

fn draw_spaced_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pos: (i32, i32, i32),
    s: &str,
    style: (f32, f32, FontRole, i32, (u8, u8, u8)),
) {
    let (x, baseline_y, max_x) = pos;
    let (lpx, scale, role, spacing_px, rgb) = style;
    let mut cx = x;
    let mut buf = [0u8; 4];
    for ch in s.chars() {
        let cs = ch.encode_utf8(&mut buf);
        let w = surf.draw_text(text, cx, baseline_y, max_x, cs, lpx, scale, role, rgb);
        cx += w + spacing_px;
        if cx >= max_x {
            break;
        }
    }
}

fn draw_btn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: RectF,
    label: &str,
    scale: f32,
    pal: Palette,
    state: (bool, bool, bool),
) {
    let (primary, hovered, enabled) = state;
    let rad = 4.0 * scale;
    let (bg, border, fg, bw) = if !enabled {
        (pal.key_top, pal.key_edge, pal.text_dim, scale)
    } else if primary {
        (
            pal.bg,
            pal.select,
            pal.on_checked,
            if hovered { 2.0 * scale } else { scale },
        )
    } else {
        (
            pal.key_top,
            if hovered { pal.select } else { pal.key_edge },
            pal.text,
            scale,
        )
    };
    draw::fill_rrect(surf, r, rad, bg, 255);
    if primary && enabled {
        draw::fill_rrect(surf, r, rad, pal.mod_on_bg, pal.mod_on_alpha);
    }
    draw::stroke_rrect(surf, r, rad, bw, border, 255);
    let role = if primary && enabled {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let lpx = 13.0;
    let tw = text.measure_width(label, lpx, scale, role);
    let (asc, desc, _) = text.line_metrics(lpx, scale, role);
    let tx = r.x as i32 + ((r.w as i32 - tw) / 2).max(3);
    let ty = r.y as i32 + (r.h as i32 + asc - desc.abs()) / 2;
    surf.draw_text(text, tx, ty, r.right() as i32 - 3, label, lpx, scale, role, fg);
}

fn compute_layout(st: &mut AppState, text: &mut TextEngine, w: u32, h: u32, scale: f32) {
    let wf = w as f32;
    let hf = h as f32;
    let mx = 14.0 * scale;
    let my = 10.0 * scale;
    let sp = 8.0 * scale;
    let top_h = 40.0 * scale;

    // Right-to-left top bar controls
    let btn_h = 30.0 * scale;
    let btn_y = my + (top_h - btn_h) * 0.5;
    let mut rx = wf - mx;

    let layouts = st.result.spec.layouts();
    let mut grp_rects = vec![RectF::default(); layouts.len()];
    let pill_gap = 4.0 * scale;
    for (i, code) in layouts.iter().enumerate().rev() {
        let lbl = layouts::layout_badge(code);
        let tw = text.measure_width(&lbl, 13.0, scale, FontRole::UiBold) as f32;
        let gw = (tw + 20.0 * scale).max(40.0 * scale);
        rx -= gw;
        grp_rects[i] = RectF::new(rx, btn_y, gw, btn_h);
        if i > 0 {
            rx -= pill_gap;
        }
    }
    rx -= sp;

    let make_top_btn = |rx: &mut f32, label: &str, bold: bool, pad_x: f32, text: &mut TextEngine| -> RectF {
        let role = if bold { FontRole::UiBold } else { FontRole::UiRegular };
        let tw = text.measure_width(label, 13.0, scale, role) as f32;
        let bw = tw + pad_x * 2.0 * scale;
        *rx -= bw;
        let r = RectF::new(*rx, btn_y, bw, btn_h);
        *rx -= sp;
        r
    };

    let theme_lbl = theme_btn_label();
    let theme_btn = make_top_btn(&mut rx, &theme_lbl, false, 13.0, text);
    let undo_btn = make_top_btn(&mut rx, "Undo", false, 13.0, text);
    let overlay_btn = make_top_btn(&mut rx, "Overlay…", false, 13.0, text);
    let restore_all_btn = make_top_btn(&mut rx, "Restore all…", false, 13.0, text);
    let new_btn = make_top_btn(&mut rx, "+ New shortcut", true, 15.0, text);

    let title_w = text.measure_width(&NAME.to_uppercase(), 20.0, scale, FontRole::UiBold) as f32
        + (NAME.chars().count() as f32) * 3.0 * scale;
    let min_search_x = mx + title_w.min(185.0 * scale) + 12.0 * scale;
    let max_search_w = 212.0 * scale;
    let avail_search_w = (rx - min_search_x).max(88.0 * scale);
    let search_w = max_search_w.min(avail_search_w);
    let search = RectF::new((rx - search_w).max(mx + 130.0 * scale), btn_y, search_w, btn_h);
    let clear_sz = 20.0 * scale;
    let search_clear = RectF::new(
        search.right() - clear_sz - 4.0 * scale,
        search.y + (search.h - clear_sz) * 0.5,
        clear_sz,
        clear_sz,
    );

    // Remaining height split: mid (weight 3), legend (22px), bottom (weight 2)
    let mid_y = my + top_h + sp;
    let legend_h = 22.0 * scale;
    let avail_h = (hf - mid_y - my - legend_h - sp * 2.0).max(200.0 * scale);
    let mid_h = avail_h * 0.59;
    let bot_h = avail_h - mid_h;

    // Left modifier column
    let mod_col_w = 96.0 * scale;
    let pill_h = 36.0 * scale;
    let pill_gap = 12.0 * scale;
    let head_h = 18.0 * scale;
    let total_mod_h = head_h + 6.0 * scale + 4.0 * pill_h + 3.0 * pill_gap;
    let mut py = mid_y + (mid_h - total_mod_h) * 0.5 + head_h + 6.0 * scale;
    let mut mod_btns = [RectF::default(); 4];
    for r in &mut mod_btns {
        *r = RectF::new(mx, py, mod_col_w, pill_h);
        py += pill_h + pill_gap;
    }

    let hint_h = 18.0 * scale;
    let kb_x = mx + mod_col_w + sp;
    let kb_w = (wf - mx - kb_x).max(200.0 * scale);
    let kb_area = RectF::new(kb_x, mid_y, kb_w, (mid_h - hint_h - 4.0 * scale).max(120.0 * scale));
    let hint_rect = RectF::new(kb_x, kb_area.bottom() + 4.0 * scale, kb_w, hint_h);

    let legend_rect = RectF::new(mx, mid_y + mid_h + sp, wf - 2.0 * mx, legend_h);

    let bot_y = legend_rect.bottom() + sp;
    let split_w = 8.0 * scale;
    let total_bot_w = wf - 2.0 * mx - split_w;
    let left_w = (total_bot_w * st.split_ratio.clamp(0.28, 0.78)).round();
    let right_w = (total_bot_w - left_w).max(220.0 * scale);
    let table_rect = RectF::new(mx, bot_y, left_w, bot_h);
    let header_h = 25.0 * scale;
    let table_header = RectF::new(table_rect.x, table_rect.y, table_rect.w, header_h);
    let table_body = RectF::new(
        table_rect.x,
        table_rect.y + header_h,
        table_rect.w,
        (table_rect.h - header_h).max(20.0),
    );
    let splitter = RectF::new(table_rect.right(), bot_y, split_w, bot_h);
    let details_rect = RectF::new(splitter.right(), bot_y, right_w, bot_h);

    // Details pane bottom buttons
    let d_pad = 12.0 * scale;
    let d_btn_h = 30.0 * scale;
    let d_btn_y = details_rect.bottom() - d_pad - d_btn_h;
    let mut bx = details_rect.x + d_pad;
    let edit_w = (text.measure_width("Edit shortcut…", 13.0, scale, FontRole::UiBold) as f32 + 26.0 * scale).max(114.0 * scale);
    let edit_btn = RectF::new(bx, d_btn_y, edit_w, d_btn_h);
    bx += edit_w + 8.0 * scale;
    let bind_w = (text.measure_width("Bind this key…", 13.0, scale, FontRole::UiBold) as f32 + 26.0 * scale).max(114.0 * scale);
    let bind_btn = RectF::new(bx, d_btn_y, bind_w, d_btn_h);
    bx += bind_w + 8.0 * scale;
    let rest_w = (text.measure_width("Restore default…", 13.0, scale, FontRole::UiRegular) as f32 + 24.0 * scale).max(120.0 * scale);
    let restore_btn = RectF::new(bx, d_btn_y, rest_w, d_btn_h);

    let tech_link = RectF::new(details_rect.x + d_pad, details_rect.y + 108.0 * scale, 96.0 * scale, 22.0 * scale);

    st.rects = UiRects {
        search,
        search_clear,
        new_btn,
        restore_all_btn,
        overlay_btn,
        undo_btn,
        theme_btn,
        group_btns: grp_rects,
        mod_btns,
        kb_area,
        hint_rect,
        legend_rect,
        table_rect,
        table_header,
        table_body,
        splitter,
        details_rect,
        tech_link,
        edit_btn,
        bind_btn,
        restore_btn,
    };
}

fn paint_window(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut AppState,
    w: u32,
    h: u32,
    scale: f32,
) {
    compute_layout(st, text, w, h, scale);
    let pal = st.pal;
    surf.clear(pal.bg);

    let mx = (14.0 * scale) as i32;
    let my = (10.0 * scale) as i32;

    // 1. Title & subtitle
    let (t_asc, _, _) = text.line_metrics(20.0, scale, FontRole::UiBold);
    draw_spaced_text(
        surf,
        text,
        (mx, my + t_asc, st.rects.search.x as i32 - (10.0 * scale) as i32),
        &NAME.to_uppercase(),
        (20.0, scale, FontRole::UiBold, (3.0 * scale).round() as i32, pal.select),
    );
    let summary = format!(
        "{} bindings · {} active · {} conflicts",
        st.result.bindings.len(),
        st.result.active().len(),
        st.result.conflicts.len()
    );
    let (sub_asc, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let sub_clip = st.rects.search.x as i32 - (10.0 * scale) as i32;
    let sub_el = text.elide_right(&summary, (sub_clip - mx).max(40), 12.0, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        mx,
        my + (23.0 * scale) as i32 + sub_asc,
        sub_clip,
        &sub_el,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    // 2. Top-right controls: Search, buttons, Theme, Layout group
    {
        let sr = st.rects.search;
        let rad = 4.0 * scale;
        draw::fill_rrect(surf, sr, rad, pal.key_bottom, 255);
        draw::stroke_rrect(
            surf,
            sr,
            rad,
            scale,
            if st.search_focused { pal.select } else { pal.key_edge },
            255,
        );
        let (asc, desc, _) = text.line_metrics(12.5, scale, FontRole::UiRegular);
        let ty = sr.y as i32 + (sr.h as i32 + asc - desc.abs()) / 2;
        let pad = (8.0 * scale) as i32;
        let right_lim = if st.search.is_empty() {
            sr.right() as i32 - pad
        } else {
            st.rects.search_clear.x as i32 - 2
        };
        if st.search.is_empty() {
            let ph = search_placeholder();
            let el = text.elide_right(
                &ph,
                (right_lim - (sr.x as i32 + pad)).max(20),
                12.5,
                scale,
                FontRole::UiRegular,
            );
            surf.draw_text(text, sr.x as i32 + pad, ty, right_lim, &el, 12.5, scale, FontRole::UiRegular, pal.text_dim);
        } else {
            let el = text.elide_right(
                &st.search,
                (right_lim - (sr.x as i32 + pad)).max(20),
                12.5,
                scale,
                FontRole::UiRegular,
            );
            let drawn = surf.draw_text(text, sr.x as i32 + pad, ty, right_lim, &el, 12.5, scale, FontRole::UiRegular, pal.text);
            if st.search_focused {
                let cx = (sr.x.round() as i32 + pad + drawn + 1).min(right_lim);
                let cy0 = (sr.y + 5.0 * scale).round() as i32;
                let cy1 = (sr.bottom() - 5.0 * scale).round() as i32;
                let cw = scale.round().max(1.0) as i32;
                surf.fill_rect(cx, cy0, cw, (cy1 - cy0).max(1), pal.select);
            }
            // Clear '×' button
            let cr = st.rects.search_clear;
            let xtw = text.measure_width("×", 13.0, scale, FontRole::UiBold);
            surf.draw_text(text, cr.x as i32 + (cr.w as i32 - xtw) / 2, ty, cr.right() as i32, "×", 13.0, scale, FontRole::UiBold, pal.text_dim);
        }
    }

    let hp = st.hover_pos;
    draw_btn(surf, text, st.rects.new_btn, i18n::tr("+ New shortcut"), scale, pal, (true, st.rects.new_btn.contains(hp.0, hp.1), true));
    draw_btn(surf, text, st.rects.restore_all_btn, i18n::tr("Restore all…"), scale, pal, (false, st.rects.restore_all_btn.contains(hp.0, hp.1), true));
    draw_btn(surf, text, st.rects.overlay_btn, i18n::tr("Overlay…"), scale, pal, (false, st.rects.overlay_btn.contains(hp.0, hp.1), true));
    let undo_en = st.can_undo();
    draw_btn(surf, text, st.rects.undo_btn, i18n::tr("Undo"), scale, pal, (false, st.rects.undo_btn.contains(hp.0, hp.1), undo_en));
    let theme_lbl = theme_btn_label();
    draw_btn(surf, text, st.rects.theme_btn, &theme_lbl, scale, pal, (false, st.rects.theme_btn.contains(hp.0, hp.1), true));

    let layout_pairs = st.result.spec.layout_pairs();
    let mut hovered_pill: Option<usize> = None;
    for (i, (code, _)) in layout_pairs.iter().enumerate() {
        let Some(&gr) = st.rects.group_btns.get(i) else {
            continue;
        };
        let checked = i == st.canvas.group;
        let hov = gr.contains(hp.0, hp.1);
        if hov {
            hovered_pill = Some(i);
        }
        let lbl = layouts::layout_badge(code);
        let rad = 4.0 * scale;
        if checked {
            draw::fill_rrect(surf, gr, rad, pal.bg, 255);
            draw::fill_rrect(surf, gr, rad, pal.mod_on_bg, pal.mod_on_alpha);
            draw::stroke_rrect(surf, gr, rad, (1.8 * scale).max(scale), pal.select, 255);
        } else {
            draw::fill_rrect(surf, gr, rad, pal.key_bottom, 255);
            draw::stroke_rrect(
                surf,
                gr,
                rad,
                scale,
                if hov { pal.hover } else { pal.key_edge },
                255,
            );
        }
        let role = if checked {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let tw = text.measure_width(&lbl, 13.0, scale, role);
        let (asc, desc, _) = text.line_metrics(13.0, scale, role);
        let fg = if checked {
            pal.on_checked
        } else if hov {
            pal.text
        } else {
            pal.text_dim
        };
        surf.draw_text(
            text,
            gr.x as i32 + (gr.w as i32 - tw) / 2,
            gr.y as i32 + (gr.h as i32 + asc - desc.abs()) / 2,
            gr.right() as i32,
            &lbl,
            13.0,
            scale,
            role,
            fg,
        );
    }

    // 3. Left HOLD / LAYER column
    {
        let head = "HOLD / LAYER";
        let hw = text.measure_width(head, 11.0, scale, FontRole::UiBold);
        let first_r = st.rects.mod_btns[0];
        surf.draw_text(
            text,
            first_r.x as i32 + (first_r.w as i32 - hw) / 2,
            (first_r.y - 10.0 * scale) as i32,
            first_r.right() as i32 + 10,
            head,
            11.0,
            scale,
            FontRole::UiBold,
            pal.text_dim,
        );
        for (i, &m) in combo::MODS.iter().enumerate() {
            let r = st.rects.mod_btns[i];
            let on = st.canvas.layer.contains(m);
            let hov = r.contains(hp.0, hp.1);
            let rad = r.h * 0.5;
            if on {
                draw::fill_rrect(surf, r, rad, pal.bg, 255);
                draw::fill_rrect(surf, r, rad, pal.mod_on_bg, pal.mod_on_alpha);
                draw::stroke_rrect(surf, r, rad, 2.0 * scale, pal.layer_mod, 255);
            } else {
                draw::fill_rrect(surf, r, rad, pal.key_bottom, 255);
                draw::stroke_rrect(surf, r, rad, scale, if hov { pal.hover } else { pal.key_edge }, 255);
            }
            let lbl = combo::mod_text(m);
            let tw = text.measure_width(lbl, 14.0, scale, FontRole::UiRegular);
            let (asc, desc, _) = text.line_metrics(14.0, scale, FontRole::UiRegular);
            let fg = if on {
                pal.on_checked
            } else if hov {
                pal.text
            } else {
                pal.text_dim
            };
            surf.draw_text(
                text,
                r.x as i32 + (r.w as i32 - tw) / 2,
                r.y as i32 + (r.h as i32 + asc - desc.abs()) / 2,
                r.right() as i32,
                lbl,
                14.0,
                scale,
                FontRole::UiRegular,
                fg,
            );
        }
    }

    // 4. Keyboard canvas
    st.canvas.paint(surf, text, st.rects.kb_area, scale, pal, &st.result);

    // Hint line under keyboard
    {
        let hr = st.rects.hint_rect;
        let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let ty = hr.y as i32 + (hr.h as i32 + asc - desc.abs()) / 2;
        let msg = if let Some((ref toast, exp)) = st.status_toast {
            if Instant::now() < exp {
                toast.as_str()
            } else {
                "Click a key to inspect, double-click to bind — toggle Ctrl/Shift/Alt/Super for combos"
            }
        } else {
            "Click a key to inspect, double-click to bind — toggle Ctrl/Shift/Alt/Super for combos"
        };
        surf.draw_text(text, hr.x as i32, ty, hr.right() as i32, msg, 12.0, scale, FontRole::UiRegular, pal.text_dim);
    }

    // 5. Legend bar
    {
        let lr = st.rects.legend_rect;
        let (asc, desc, _) = text.line_metrics(12.5, scale, FontRole::UiRegular);
        let ty = lr.y as i32 + (lr.h as i32 + asc - desc.abs()) / 2;
        let layer_bs: Vec<&Binding> = st
            .result
            .bindings
            .iter()
            .filter(|b| is_shown(&b.state) && b.mods == st.canvas.layer)
            .collect();
        let layer_lbl = if st.canvas.layer.is_empty() {
            i18n::tr("no modifier").to_string()
        } else {
            combo::layer_name(&st.canvas.layer)
        };
        let mut cx = lr.x as i32;
        let max_x = lr.right() as i32;
        let layer_prefix = format!("{} ", i18n::tr("Layer"));
        cx += surf.draw_text(text, cx, ty, max_x, &layer_prefix, 12.5, scale, FontRole::UiRegular, pal.text);
        cx += surf.draw_text(text, cx, ty, max_x, &layer_lbl, 12.5, scale, FontRole::UiBold, pal.text);
        cx += surf.draw_text(
            text,
            cx,
            ty,
            max_x,
            &format!(": {} {}", layer_bs.len(), i18n::tr("bindings")),
            12.5,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        cx += (14.0 * scale) as i32;
        for kind in KINDS {
            let cnt = layer_bs.iter().filter(|b| b.kind == kind).count();
            let sq = (7.0 * scale).round() as i32;
            surf.fill_rect(cx, lr.y as i32 + (lr.h as i32 - sq) / 2, sq, sq, pal.kind_color(kind));
            cx += sq + (5.0 * scale) as i32;
            cx += surf.draw_text(
                text,
                cx,
                ty,
                max_x,
                &format!("{} ", i18n::tr(kind_text(kind))),
                12.5,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            cx += surf.draw_text(
                text,
                cx,
                ty,
                max_x,
                &cnt.to_string(),
                12.5,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            cx += (12.0 * scale) as i32;
        }
    }

    // 6. Bottom splitter: Table (left) + Handle + Details pane (right)
    {
        let tr = st.rects.table_rect;
        let th = st.rects.table_header;
        let tb = st.rects.table_body;
        let (tr_x, tr_y, tr_w, tr_h) = tr.snap_edges();
        let (th_x, th_y, th_w, th_h) = th.snap_edges();
        let (tb_x, tb_y, tb_w, tb_h) = tb.snap_edges();
        let bdr = scale.round().max(1.0) as i32;
        surf.fill_rect(tr_x, tr_y, tr_w, tr_h, pal.board);

        let cols = [
            ("Keys", 0.14f32),
            ("Does", 0.34),
            ("Kind", 0.13),
            ("Comes from", 0.25),
            ("State", 0.14),
        ];
        surf.fill_rect(th_x, th_y, th_w, th_h, pal.key_bottom);
        let (h_asc, h_desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let hty = th_y + (th_h + h_asc - h_desc.abs()) / 2;
        let mut col_xs = [0i32; 6];
        let mut acc = th.x;
        let pad6 = (6.0 * scale).round() as i32;
        let pad4 = (4.0 * scale).round() as i32;
        for (i, &(hdr, frac)) in cols.iter().enumerate() {
            col_xs[i] = acc.round() as i32;
            let next_acc = if i == 4 { th.right() } else { acc + (th.w * frac).round() };
            let next_x = next_acc.round() as i32;
            surf.draw_text(
                text,
                col_xs[i] + pad6,
                hty,
                next_x - pad4,
                hdr,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            if i < 4 {
                surf.fill_rect(next_x, th_y, bdr, th_h, pal.board_line);
            }
            acc = next_acc;
        }
        col_xs[5] = th.right().round() as i32;

        let rows = st.panel_bindings();
        let row_h = (22.0 * scale).round() as i32;
        let vis_rows = (tb_h / row_h).max(1) as usize;
        let (r_asc, r_desc, _) = text.line_metrics(12.5, scale, FontRole::UiRegular);

        for (vi, b) in rows.iter().enumerate().skip(st.table_scroll).take(vis_rows) {
            let ry = tb_y + ((vi - st.table_scroll) as i32) * row_h;
            let bg = if vi == st.selected_row {
                pal.sel_row
            } else if vi % 2 == 1 {
                pal.alt_row
            } else {
                pal.board
            };
            surf.fill_rect(tb_x + bdr, ry, (tb_w - 2 * bdr).max(0), row_h, bg);
            let fg = if b.state == "active" { pal.text } else { pal.text_dim };
            let mut st_str = match b.state.as_str() {
                "active" => "in use",
                "inactive" => "not used",
                "missing" => "missing",
                "planned" => "planned",
                other => other,
            }
            .to_string();
            if b.changed {
                st_str.push_str(", changed");
            }
            let cells = [
                (b.combo_text(), fg),
                (b.label.clone(), fg),
                (kind_text(&b.kind).to_string(), pal.kind_color(&b.kind)),
                (b.source.label.clone(), fg),
                (st_str, fg),
            ];
            let rty = ry + (row_h + r_asc - r_desc.abs()) / 2;
            for (ci, (val, col)) in cells.iter().enumerate() {
                let x0 = col_xs[ci] + pad6;
                let x1 = col_xs[ci + 1] - pad4;
                let el = text.elide_right(val, (x1 - x0).max(8), 12.5, scale, FontRole::UiRegular);
                surf.draw_text(text, x0, rty, x1, &el, 12.5, scale, FontRole::UiRegular, *col);
            }
        }
        surf.stroke_rect(tr_x, tr_y, tr_w, tr_h, bdr, pal.board_line);
    }

    // Splitter grip dots
    {
        let sp_r = st.rects.splitter;
        let cx = (sp_r.x + sp_r.w * 0.5).round() as i32;
        let cy = (sp_r.y + sp_r.h * 0.5).round() as i32;
        let dot = (2.0 * scale).round().max(1.0) as i32;
        for dy in -3..=3 {
            surf.fill_rect(cx - dot / 2, cy + dy * (dot + 2), dot, dot, pal.text_dim);
        }
    }

    // Details pane (right)
    {
        let dr = st.rects.details_rect;
        let (dr_x, dr_y, dr_w, dr_h) = dr.snap_edges();
        let bdr = scale.round().max(1.0) as i32;
        surf.fill_rect(dr_x, dr_y, dr_w, dr_h, pal.board);
        surf.stroke_rect(dr_x, dr_y, dr_w, dr_h, bdr, pal.board_line);

        let pad = (12.0 * scale) as i32;
        let x0 = dr.x as i32 + pad;
        let max_x = dr.right() as i32 - pad;
        let mut cy = dr.y as i32 + pad;

        if let Some(b) = st.current_binding().cloned() {
            let (c_asc, _, _) = text.line_metrics(17.0, scale, FontRole::UiBold);
            cy += c_asc;
            let cw = surf.draw_text(text, x0, cy, max_x, &b.combo_text(), 17.0, scale, FontRole::UiBold, pal.text);
            let sq = (7.0 * scale).round() as i32;
            let sx = x0 + cw + (10.0 * scale) as i32;
            surf.fill_rect(sx, cy - sq - (2.0 * scale) as i32, sq, sq, pal.kind_color(&b.kind));
            surf.draw_text(
                text,
                sx + sq + (5.0 * scale) as i32,
                cy - (1.0 * scale) as i32,
                max_x,
                kind_text(&b.kind),
                12.5,
                scale,
                FontRole::UiRegular,
                pal.kind_color(&b.kind),
            );

            cy += (28.0 * scale) as i32;
            let lbl_el = text.elide_right(&b.label, (max_x - x0).max(40), 15.0, scale, FontRole::UiRegular);
            surf.draw_text(text, x0, cy, max_x, &lbl_el, 15.0, scale, FontRole::UiRegular, pal.text);

            cy += (26.0 * scale) as i32;
            let status_line: Option<((u8, u8, u8), String)> = if b.state == "inactive" {
                Some((pal.text_dim, format!("Not in use: {}", b.note)))
            } else if b.state == "missing" {
                Some((pal.missing, format!("Missing: {}", b.label)))
            } else if b.state == "planned" {
                Some((pal.search, format!("Planned: reserved for {}, which is not installed yet", b.source.label)))
            } else if b.changed {
                let d_lbl = b
                    .default
                    .as_ref()
                    .and_then(|d| d.get("label"))
                    .and_then(Value::as_str)
                    .unwrap_or("nothing (your own addition)");
                Some((pal.search, format!("Changed — the default is: {d_lbl}")))
            } else if b.source.id.starts_with("xfconf-") {
                Some((pal.text_dim, "Default".into()))
            } else {
                None
            };
            if let Some((col, line)) = status_line {
                let el = text.elide_right(&line, (max_x - x0).max(40), 12.5, scale, FontRole::UiRegular);
                surf.draw_text(text, x0, cy, max_x, &el, 12.5, scale, FontRole::UiRegular, col);
                cy += (22.0 * scale) as i32;
            }
            if !b.expected_by.is_empty() {
                let line = format!("Expected by: {}", b.expected_by.join(", "));
                let el = text.elide_right(&line, (max_x - x0).max(40), 12.0, scale, FontRole::UiRegular);
                surf.draw_text(text, x0, cy, max_x, &el, 12.0, scale, FontRole::UiRegular, pal.text_dim);
                cy += (20.0 * scale) as i32;
            }
            for c in &st.result.conflicts {
                if c.bindings.iter().any(|id| id == &b.id) {
                    let line = format!("Conflict: {}", c.labels.join(" / "));
                    let el = text.elide_right(&line, (max_x - x0).max(40), 12.5, scale, FontRole::UiBold);
                    surf.draw_text(text, x0, cy, max_x, &el, 12.5, scale, FontRole::UiBold, pal.conflict);
                    cy += (22.0 * scale) as i32;
                }
            }

            // Expandable Details ▸ / ▾ link
            let link_y = cy - (12.0 * scale) as i32;
            st.rects.tech_link = RectF::new(x0 as f32, link_y as f32, 92.0 * scale, 22.0 * scale);
            let link_lbl = if st.tech_expanded { "Details ▾" } else { "Details ▸" };
            surf.draw_text(text, x0, cy + (4.0 * scale) as i32, max_x, link_lbl, 12.5, scale, FontRole::UiRegular, pal.select);
            cy += (24.0 * scale) as i32;

            if st.tech_expanded && cy < st.rects.edit_btn.y as i32 - (10.0 * scale) as i32 {
                let s1 = format!("Source: {}", b.source.label);
                let el1 = text.elide_right(&s1, (max_x - x0).max(40), 11.5, scale, FontRole::UiRegular);
                surf.draw_text(text, x0, cy, max_x, &el1, 11.5, scale, FontRole::UiRegular, pal.text_dim);
                cy += (17.0 * scale) as i32;
                let el2 = text.elide_right(&b.where_from, (max_x - x0).max(40), 11.0, scale, FontRole::Mono);
                surf.draw_text(text, x0, cy, max_x, &el2, 11.0, scale, FontRole::Mono, pal.text_dim);
                if !b.note.is_empty() && b.state != "inactive" {
                    cy += (17.0 * scale) as i32;
                    if cy < st.rects.edit_btn.y as i32 - (6.0 * scale) as i32 {
                        let el3 = text.elide_right(&b.note, (max_x - x0).max(40), 11.5, scale, FontRole::UiRegular);
                        surf.draw_text(text, x0, cy, max_x, &el3, 11.5, scale, FontRole::UiRegular, pal.text_dim);
                    }
                }
            }
        } else {
            st.rects.tech_link = RectF::default();
            let (asc, _, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);
            let where_s = match st.canvas.selected_key {
                Some(ref k) => format!("the key {k}"),
                None => "this layer".into(),
            };
            let msg = format!(
                "Nothing on {where_s} in the layer {}.",
                combo::layer_name(&st.canvas.layer)
            );
            surf.draw_text(text, x0, cy + asc, max_x, &msg, 13.0, scale, FontRole::UiRegular, pal.text_dim);
        }

        let edit_en = st.can_edit_current();
        let bind_en = st.can_bind_selected_key();
        let rest_en = st.can_restore_current();
        draw_btn(surf, text, st.rects.edit_btn, i18n::tr("Edit shortcut…"), scale, pal, (edit_en, st.rects.edit_btn.contains(hp.0, hp.1), edit_en));
        draw_btn(surf, text, st.rects.bind_btn, i18n::tr("Bind this key…"), scale, pal, (!edit_en && bind_en, st.rects.bind_btn.contains(hp.0, hp.1), bind_en));
        draw_btn(surf, text, st.rects.restore_btn, i18n::tr("Restore default…"), scale, pal, (false, st.rects.restore_btn.contains(hp.0, hp.1), rest_en));
    }

    // 7. Hover tooltip over keyboard key or layout pill
    if let Some(ref hk) = st.canvas.hover_key {
        let lines = st.canvas.tooltip_lines(&st.result, hk);
        if !lines.is_empty() && st.rects.kb_area.contains(hp.0, hp.1) {
            let lpx = 12.0;
            let row_h = (18.0 * scale).round() as i32;
            let pad = (8.0 * scale).round() as i32;
            let mut max_tw = 0i32;
            let rendered: Vec<((u8, u8, u8), String)> = lines
                .into_iter()
                .map(|(_, kind, main, src)| {
                    let s = format!("{main} {src}");
                    let tw = text.measure_width(&s, lpx, scale, FontRole::UiRegular);
                    max_tw = max_tw.max(tw);
                    (pal.kind_color(&kind), s)
                })
                .collect();
            let box_w = (max_tw + pad * 2 + (14.0 * scale) as i32).min(w as i32 - 20);
            let box_h = rendered.len() as i32 * row_h + pad * 2;
            let mut tx = hp.0 as i32 + (14.0 * scale) as i32;
            let mut ty = hp.1 as i32 + (18.0 * scale) as i32;
            if tx + box_w > w as i32 - 8 {
                tx = (hp.0 as i32 - box_w - 8).max(8);
            }
            if ty + box_h > h as i32 - 8 {
                ty = (hp.1 as i32 - box_h - 8).max(8);
            }
            let tip_r = RectF::new(tx as f32, ty as f32, box_w as f32, box_h as f32);
            draw::fill_rrect(surf, tip_r, 4.0 * scale, pal.tooltip_bg, 248);
            draw::stroke_rrect(surf, tip_r, 4.0 * scale, scale, pal.select, 255);
            let (asc, desc, _) = text.line_metrics(lpx, scale, FontRole::UiRegular);
            let sq = (6.0 * scale).round() as i32;
            for (i, (col, line)) in rendered.iter().enumerate() {
                let ry = ty + pad + i as i32 * row_h;
                surf.fill_rect(tx + pad, ry + (row_h - sq) / 2, sq, sq, *col);
                let el = text.elide_right(line, box_w - pad * 2 - sq - 8, lpx, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    tx + pad + sq + (6.0 * scale) as i32,
                    ry + (row_h + asc - desc.abs()) / 2,
                    tx + box_w - pad,
                    &el,
                    lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        }
    } else if let Some(pi) = hovered_pill {
        if let (Some((code, variant)), Some(&gr)) = (layout_pairs.get(pi), st.rects.group_btns.get(pi)) {
            let lpx = 12.0;
            let pad = (8.0 * scale).round() as i32;
            let msg = format!(
                "{} — keyboard layout preview",
                layouts::layout_display_name(code, variant)
            );
            let tw = text.measure_width(&msg, lpx, scale, FontRole::UiRegular);
            let (asc, desc, _) = text.line_metrics(lpx, scale, FontRole::UiRegular);
            let box_w = (tw + pad * 2).min(w as i32 - 16);
            let box_h = (22.0 * scale).round() as i32 + pad;
            let tx = (gr.right() as i32 - box_w).max(8).min(w as i32 - box_w - 8);
            let ty = gr.bottom() as i32 + (6.0 * scale).round() as i32;
            let tip_r = RectF::new(tx as f32, ty as f32, box_w as f32, box_h as f32);
            draw::fill_rrect(surf, tip_r, 4.0 * scale, pal.tooltip_bg, 248);
            draw::stroke_rrect(surf, tip_r, 4.0 * scale, scale, pal.select, 255);
            let el = text.elide_right(&msg, box_w - pad * 2, lpx, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                tx + pad,
                ty + (box_h + asc - desc.abs()) / 2,
                tx + box_w - pad,
                &el,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }
    }
}

fn keep_seconds() -> u32 {
    env::var("NFUA_KEYBINDER_KEEP_S")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .map(|v| v.max(1))
        .unwrap_or(15)
}

#[allow(clippy::too_many_arguments)]
fn execute_change(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    scale: f32,
    st: &mut AppState,
    ops: &[Value],
    what: &str,
    red: bool,
    warn_body: &str,
    present_host: &mut dyn FnMut(),
) -> bool {
    if red {
        let light = st.pal.is_light;
        let ok = dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win,
            text,
            scale,
            light,
            &ConfirmOpts {
                title: "Change keys",
                heading: "Confirm sensitive key change",
                body: warn_body,
                confirm_label: i18n::t(MsgKey::Apply),
                cancel_label: i18n::t(MsgKey::Cancel),
                danger: true,
            },
            present_host,
        );
        if !ok {
            return false;
        }
    }
    let entry = match apply::run(ops, what, if red { "red" } else { "normal" }, true) {
        Ok(e) => e,
        Err(e) => {
            st.set_toast(format!("Not changed: {e}"));
            st.reload();
            return false;
        }
    };
    st.reload();
    if red {
        let secs = keep_seconds();
        let pal = st.pal;
        if !dialogs_ui::show_keep_dialog(conn, screen_num, win, text, scale, pal, secs, what, present_host) {
            let eid = entry.get("id").and_then(Value::as_u64);
            if let Err(e) = apply::undo(eid) {
                st.set_toast(format!("Undo failed: {e}"));
            } else {
                st.set_toast("Reverted key change.");
            }
            st.reload();
            return false;
        }
    }
    st.set_toast(format!("Applied: {what}"));
    true
}

#[allow(clippy::too_many_arguments)]
fn apply_plan_ui(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    scale: f32,
    st: &mut AppState,
    p: &Value,
    present_host: &mut dyn FnMut(),
) -> bool {
    let ops = match apply::ops_for_plan(p, &st.result) {
        Ok(o) => o,
        Err(e) => {
            st.set_toast(format!("Not changed: {e}"));
            return false;
        }
    };
    let red = p["safety"]["level"].as_str() == Some("red");
    let combo_s = p["combo"].as_str().unwrap_or("");
    let why = p["safety"]["why"].as_str().unwrap_or("touches input");
    let warn = format!(
        "{combo_s} {why}. After applying, the change undoes itself in {} s unless you keep it.",
        keep_seconds()
    );
    let what = format!(
        "{combo_s}: {}",
        p.get("action").map(plan::action_text).unwrap_or_default()
    );
    execute_change(conn, screen_num, win, text, scale, st, &ops, &what, red, &warn, present_host)
}

#[allow(clippy::too_many_arguments)]
fn open_edit_for_current(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    scale: f32,
    st: &mut AppState,
    present_host: &mut dyn FnMut(),
) {
    let Some(b) = st.current_binding().cloned() else {
        return;
    };
    let init = if b.source.id == "xkb" {
        EditInit {
            mods: Mods::new(),
            keysym: b
                .action
                .get("from")
                .and_then(Value::as_str)
                .map(String::from)
                .or(b.keysym.clone())
                .unwrap_or_default(),
            kind: "key".into(),
            value: b.action.get("to").and_then(Value::as_str).unwrap_or("").into(),
            start_recording: false,
        }
    } else if b.source.id == "remaps" {
        let sym = b
            .keys
            .first()
            .and_then(|k| st.result.keymap.as_ref().and_then(|km| km.sym(k, 0, 0)))
            .map(String::from)
            .or(b.keysym.clone())
            .unwrap_or_default();
        EditInit {
            mods: Mods::new(),
            keysym: sym,
            kind: "key".into(),
            value: b.action.get("to").and_then(Value::as_str).unwrap_or("").into(),
            start_recording: false,
        }
    } else {
        let kind = match b.kind.as_str() {
            "shell" => "shell",
            "window" => "wm",
            "disabled" => "none",
            _ => "program",
        };
        let val = if kind == "shell" {
            b.action.get("shell").and_then(Value::as_str).unwrap_or("")
        } else if kind == "wm" || kind == "program" {
            b.action.get("value").and_then(Value::as_str).unwrap_or("")
        } else {
            ""
        };
        EditInit {
            mods: b.mods.clone(),
            keysym: b.keysym.clone().unwrap_or_default(),
            kind: kind.into(),
            value: val.into(),
            start_recording: false,
        }
    };
    let res_clone = st.result.clone();
    let pal = st.pal;
    let plan_opt =
        dialogs_ui::show_edit_dialog(conn, screen_num, win, text, scale, pal, &res_clone, init, present_host);
    if let Some(p) = plan_opt {
        apply_plan_ui(conn, screen_num, win, text, scale, st, &p, present_host);
    }
}

#[allow(clippy::too_many_arguments)]
fn open_edit_new(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    scale: f32,
    st: &mut AppState,
    force_record: bool,
    preset_shell: Option<&str>,
    present_host: &mut dyn FnMut(),
) {
    let key = st.canvas.selected_key.clone();
    let sym = if preset_shell.is_some() {
        String::new()
    } else {
        key.as_deref()
            .filter(|k| !k.starts_with("sym:"))
            .and_then(|k| st.result.keymap.as_ref().and_then(|km| km.sym(k, 0, 0)))
            .unwrap_or("")
            .to_string()
    };
    let mods = if preset_shell.is_some() {
        Mods::from_names(["super"])
    } else {
        st.canvas.layer.clone()
    };
    let init = EditInit {
        mods,
        keysym: sym.clone(),
        kind: "shell".into(),
        value: preset_shell.unwrap_or("").into(),
        start_recording: force_record && sym.is_empty(),
    };
    let res_clone = st.result.clone();
    let pal = st.pal;
    let plan_opt =
        dialogs_ui::show_edit_dialog(conn, screen_num, win, text, scale, pal, &res_clone, init, present_host);
    if let Some(p) = plan_opt {
        apply_plan_ui(conn, screen_num, win, text, scale, st, &p, present_host);
    }
}

#[allow(clippy::too_many_arguments)]
fn open_restore_current(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    scale: f32,
    st: &mut AppState,
    present_host: &mut dyn FnMut(),
) {
    let Some(b) = st.current_binding().cloned() else {
        return;
    };
    let plan_res = if b.source.id == "remaps" {
        b.keys
            .first()
            .ok_or_else(|| "no key".to_string())
            .and_then(|k| plan::restore_remap(k, &st.result))
    } else {
        plan::make(
            &format!("{}=default", b.accel.as_deref().unwrap_or("")),
            &st.result,
        )
    };
    let Ok(p) = plan_res else {
        st.set_toast("Cannot build restore plan.");
        return;
    };
    let lines = dialogs_ui::plan_preview_lines(Some(&p), None, st.pal);
    let allowed = p["would_write_here"].as_bool().unwrap_or(false);
    let pal = st.pal;
    let ok = dialogs_ui::show_plan_dialog(conn, screen_num, win, text, scale, pal, "Restore default", &lines, allowed, present_host);
    if ok {
        apply_plan_ui(conn, screen_num, win, text, scale, st, &p, present_host);
    }
}

#[allow(clippy::too_many_arguments)]
fn open_restore_all(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    scale: f32,
    st: &mut AppState,
    present_host: &mut dyn FnMut(),
) {
    let r = plan::restore_all(&st.result);
    let lines = dialogs_ui::restore_all_preview_lines(&r, st.pal);
    let allowed = r["would_write_here"].as_bool().unwrap_or(false);
    let pal = st.pal;
    let ok = dialogs_ui::show_plan_dialog(conn, screen_num, win, text, scale, pal, "Restore all", &lines, allowed, present_host);
    if !ok {
        return;
    }
    let backup = match apply::ensure_backup() {
        Ok(b) => b,
        Err(e) => {
            st.set_toast(format!("No backup could be made: {e}"));
            return;
        }
    };
    let b_cnt = r["counts"]["back_to_default"].as_u64().unwrap_or(0);
    let r_cnt = r["counts"]["removed"].as_u64().unwrap_or(0);
    let d_cnt = r["counts"]["defaults_back"].as_u64().unwrap_or(0);
    let warn = format!(
        "Restore all changes many keys at once (Ctrl+Alt+Del and Alt+Tab among them): \
         {b_cnt} back to default, {r_cnt} own bindings removed, {d_cnt} defaults come back. \
         Backup saved to {backup}. Auto-reverts in {} s unless kept.",
        keep_seconds()
    );
    let ops = apply::ops_restore_all(&st.result);
    execute_change(
        conn,
        screen_num,
        win,
        text,
        scale,
        st,
        &ops,
        "restore all shortcuts to their defaults",
        true,
        &warn,
        present_host,
    );
}

#[allow(clippy::too_many_arguments)]
fn open_about(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    scale: f32,
    st: &mut AppState,
    present_host: &mut dyn FnMut(),
) {
    let light = st.pal.is_light;
    dialogs::show_about_dialog(
        conn,
        screen_num,
        win,
        text,
        scale,
        light,
        &AboutInfo {
            app_name: NAME,
            version: VERSION,
            summary: "Visual keyboard binding inspector, rebind editor, and live cheat-sheet overlay for NFUA OS.",
            bullets: &[
                "Inspects xfconf commands, window manager actions, XKB options, own remaps, and raw-key watchers",
                "Safe rebinding with automatic backups, undo journal, and 15 s keep-or-revert protection",
                "Click-through shaped key overlay with full-screen game guard",
            ],
            shortcuts: &[
                ("Ctrl+F", "Focus search box"),
                ("Ctrl+N", "New shortcut"),
                ("Ctrl+Z", "Undo last change"),
                ("F5", "Reload bindings"),
                ("Esc", "Clear search / selection"),
            ],
            footer: "NFUA OS",
        },
        present_host,
    );
}

#[allow(clippy::too_many_arguments)]
fn open_shortcuts_help(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    scale: f32,
    st: &mut AppState,
    present_host: &mut dyn FnMut(),
) {
    let light = st.pal.is_light;
    dialogs::show_shortcuts_dialog(
        conn,
        screen_num,
        win,
        text,
        scale,
        light,
        "Key Binder Shortcuts",
        &[
            (
                "Navigation",
                &[
                    ("Ctrl+F", "Focus search box"),
                    ("Up / Down", "Select previous / next binding row"),
                    ("Enter", "Edit selected shortcut"),
                    ("Esc", "Clear search or key selection"),
                ],
            ),
            (
                "Actions",
                &[
                    ("Ctrl+N", "New shortcut"),
                    ("Ctrl+Z", "Undo last change"),
                    ("F5", "Reload bindings"),
                    ("F1", "Show shortcuts help"),
                ],
            ),
        ],
        present_host,
    );
}

fn key_input_char(
    ev: &KeyPressEvent,
    core_km: &CoreKeymap,
    l3_mask: u16,
    pkeys: &PhysicalKeys,
) -> Option<char> {
    if ev.state.intersects(KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4) {
        return None;
    }
    if !core_km.is_empty() {
        let sym = core_km.lookup_with_level3(ev.detail, ev.state.bits(), l3_mask);
        if let Some(ch) = common_xkb::keysym_to_char(sym).filter(|c| !c.is_control()) {
            return Some(ch);
        }
    }
    let shift = ev.state.contains(KeyButMask::SHIFT);
    let sym = pkeys.shifted_keysym(ev.detail, shift);
    if (0x20..=0x7E).contains(&sym) {
        char::from_u32(sym)
    } else {
        None
    }
}

pub fn run_window(opts: LaunchOpts) -> i32 {
    shm_surface::configure_glibc_allocator();
    i18n::reload_active_locale();

    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("{APP}: cannot connect to X display");
        return 1;
    };
    let geom_store = WindowGeomStore::for_app("keybinder").ok();
    let fallback_scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let place_hint = if opts.shot_path.is_none() && !opts.standalone {
        geom_store
            .as_ref()
            .and_then(|s| s.load("main", fallback_scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2))
    } else {
        None
    };
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);
    let depth = conn.setup().roots[screen_num].root_depth;

    let result = readers::collect();
    let mut st = AppState::new(result, &opts);
    if opts.group.is_none() {
        if let Some(lg) = xkb::query_live_group(&conn) {
            let max_g = st.result.spec.layouts().len().saturating_sub(1);
            st.canvas.group = lg.min(max_g);
        }
    }

    let def_w = (DEFAULT_W_LOGICAL * scale).round() as u32;
    let def_h = (DEFAULT_H_LOGICAL * scale).round() as u32;
    let min_w = (MIN_W_LOGICAL * scale).round() as u32;
    let min_h = (MIN_H_LOGICAL * scale).round() as u32;

    let saved = if opts.shot_path.is_some() || opts.standalone {
        None
    } else {
        geom_store.as_ref().and_then(|s| s.load("main", scale))
    };
    let init_g = saved.unwrap_or(SavedGeom::new(80, 60, def_w, def_h, false, scale));
    let (wx, wy, mut ww, mut wh) = if opts.shot_path.is_some() {
        (40, 40, def_w, def_h)
    } else {
        window_geom::clamp_to_workarea(&conn, screen_num, init_g.x, init_g.y, init_g.w, init_g.h, min_w, min_h)
    };

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let Ok(win) = window_geom::create_zero_flicker_window(
        &conn, screen_num, wx, wy, ww, wh, min_w, min_h, None, mask,
    ) else {
        eprintln!("{APP}: failed to create window");
        return 1;
    };
    window_geom::set_window_title(&conn, win.window, NAME);
    window_geom::set_wm_class(&conn, win.window, APP, APP);
    let mut win_scale = WindowScale::attach(&conn, win.root, win.window, scale);

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("{APP}: FreeType text engine unavailable");
        surf.release(&conn);
        let _ = conn.destroy_window(win.window);
        return 1;
    };
    let mut icons = IconLoader::new();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut pkeys = PhysicalKeys::from_connection(&conn);
    let xkb_event = common_xkb::enable_xkb_text_input(&conn);
    let mut core_km = CoreKeymap::from_connection(&conn);
    let mut l3_mask = common_xkb::level3_mask(&conn, &core_km);

    // Pre-map paint -> zero flash!
    paint_window(&mut surf, &mut text, &mut st, ww, wh, scale);
    if let Some(ref shot) = opts.shot_path {
        if let Some(parent) = shot.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = surf.save_png(shot) {
            eprintln!("{APP}: failed to save shot: {e}");
            cursors.release(&conn);
            surf.release(&conn);
            let _ = conn.destroy_window(win.window);
            return 1;
        }
        cursors.release(&conn);
        surf.release(&conn);
        let _ = conn.destroy_window(win.window);
        let _ = conn.flush();
        return 0;
    }

    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, depth);
    let _ = conn.flush();

    let mut dirty = false;
    let mut last_theme_poll = Instant::now();
    // Following the shell theme is event driven: the theme file is watched, so an idle window
    // makes no wakeups. Only when inotify is unavailable does it fall back to a slow re-read.
    let follows_shell = |st: &AppState| st.theme_forced.is_none() && st.theme_choice == "follow";
    let mut theme_watch =
        FileWatcher::new(&[nfua_common_rs::theme::theme_file(), look::settings_file()]).ok();

    'main: loop {
        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                // X server gone (logout, crash): leave instead of spinning on a dead socket.
                Err(_) => break 'main,
            };
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                scale = ch.new;
                icons.clear();
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                let min_w = (MIN_W_LOGICAL * scale).round() as u32;
                let min_h = (MIN_H_LOGICAL * scale).round() as u32;
                let mut hints = [0u32; 18];
                hints[0] = 1 << 4; // PMinSize
                hints[5] = min_w;
                hints[6] = min_h;
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    win.window,
                    AtomEnum::WM_NORMAL_HINTS,
                    AtomEnum::WM_SIZE_HINTS,
                    &hints,
                );
                st.dragging_split = false;
                st.hover_pos = (-1.0, -1.0);
                st.canvas.hover_key = None;
                dirty = true;
            }
            match ev {
                Event::Expose(e) if e.window == win.window && e.count == 0 => {
                    let _ = surf.present(&conn, win.window, win.gc, depth);
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    let nw = (e.width as u32).max(1);
                    let nh = (e.height as u32).max(1);
                    if nw != ww || nh != wh {
                        ww = nw;
                        wh = nh;
                        surf.ensure_size(&conn, ww, wh);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == win.window => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        break 'main;
                    }
                }
                Event::LeaveNotify(l) if l.event == win.window => {
                    st.hover_pos = (-1.0, -1.0);
                    if st.canvas.hover_key.is_some() {
                        st.canvas.hover_key = None;
                        dirty = true;
                    }
                }
                Event::MotionNotify(m) if m.event == win.window => {
                    let prev_hp = st.hover_pos;
                    let px = m.event_x as f32;
                    let py = m.event_y as f32;
                    st.hover_pos = (px, py);
                    if st.dragging_split {
                        let mx = 14.0 * scale;
                        let total = (ww as f32 - 2.0 * mx - 8.0 * scale).max(100.0);
                        st.split_ratio = ((px - mx) / total).clamp(0.28, 0.78);
                        dirty = true;
                        continue;
                    }
                    let new_hk = if st.rects.kb_area.contains(px, py) {
                        st.canvas.key_at(px, py)
                    } else {
                        None
                    };
                    let pill_hit = st.rects.group_btns.iter().any(|r| r.contains(px, py));
                    let prev_pill_hit = st.rects.group_btns.iter().any(|r| r.contains(prev_hp.0, prev_hp.1));
                    if new_hk != st.canvas.hover_key || new_hk.is_some() || pill_hit != prev_pill_hit {
                        st.canvas.hover_key = new_hk;
                        dirty = true;
                    }
                    let kind = if st.rects.splitter.contains(px, py) {
                        CursorKind::ResizeEW
                    } else if st.rects.search.contains(px, py) {
                        CursorKind::Text
                    } else if st.rects.new_btn.contains(px, py)
                        || st.rects.restore_all_btn.contains(px, py)
                        || st.rects.overlay_btn.contains(px, py)
                        || st.rects.undo_btn.contains(px, py)
                        || st.rects.theme_btn.contains(px, py)
                        || st.rects.edit_btn.contains(px, py)
                        || st.rects.bind_btn.contains(px, py)
                        || st.rects.restore_btn.contains(px, py)
                        || st.rects.tech_link.contains(px, py)
                        || st.rects.mod_btns.iter().any(|r| r.contains(px, py))
                        || st.rects.group_btns.iter().any(|r| r.contains(px, py))
                    {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    };
                    cursors.set(&conn, win.window, kind);
                }
                Event::ButtonRelease(br) if br.event == win.window && br.detail == 1 => {
                    st.dragging_split = false;
                }
                Event::ButtonPress(bp) if bp.event == win.window => {
                    let px = bp.event_x as f32;
                    let py = bp.event_y as f32;
                    // Wheel scrolling in binding table
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if st.rects.table_body.contains(px, py) {
                            let len = st.panel_bindings().len();
                            if dir > 0 {
                                st.table_scroll = st.table_scroll.saturating_sub(1);
                            } else {
                                st.table_scroll = (st.table_scroll + 1).min(len.saturating_sub(1));
                            }
                            dirty = true;
                        }
                        continue;
                    }

                    // Right-click context menu
                    if bp.detail == 3 {
                        if st.rects.kb_area.contains(px, py) {
                            if let Some(k) = st.canvas.key_at(px, py) {
                                st.canvas.selected_key = Some(k);
                                st.selected_row = 0;
                                st.table_scroll = 0;
                                paint_window(&mut surf, &mut text, &mut st, ww, wh, scale);
                                let _ = surf.present(&conn, win.window, win.gc, depth);
                            }
                        } else if st.rects.table_body.contains(px, py) {
                            let row_h = (22.0 * scale).round() as i32;
                            let idx = st.table_scroll + ((py - st.rects.table_body.y).max(0.0) as i32 / row_h) as usize;
                            if idx < st.panel_bindings().len() {
                                st.selected_row = idx;
                                paint_window(&mut surf, &mut text, &mut st, ww, wh, scale);
                                let _ = surf.present(&conn, win.window, win.gc, depth);
                            }
                        }
                        let items = vec![
                            MenuItem::action("edit", i18n::tr("Edit shortcut…")).with_enabled(st.can_edit_current()),
                            MenuItem::action("bind", i18n::tr("Bind this key…")).with_enabled(st.can_bind_selected_key()),
                            MenuItem::action("restore", i18n::tr("Restore default…")).with_enabled(st.can_restore_current()),
                            MenuItem::Separator,
                            MenuItem::action("reload", i18n::tr("Reload bindings")).with_shortcut("F5"),
                            MenuItem::action("shortcuts", i18n::tr("Keyboard shortcuts…")).with_shortcut("F1"),
                            MenuItem::action("about", i18n::tr("About Key Binder…")),
                        ];
                        let light = st.pal.is_light;
                        let picked = {
                            let mut repaint = || {
                                let _ = surf.present(&conn, win.window, win.gc, depth);
                            };
                            context_menu::show_context_menu_with_expose(
                                &conn,
                                screen_num,
                                &mut text,
                                &mut icons,
                                &items,
                                bp.root_x as i32,
                                bp.root_y as i32,
                                scale,
                                None,
                                Some(light),
                                Some(&mut repaint),
                            )
                        };
                        let mut host_repaint = || {
                            let _ = surf.present(&conn, win.window, win.gc, depth);
                        };
                        match picked.as_deref() {
                            Some("edit") => open_edit_for_current(&conn, screen_num, win.window, &mut text, scale, &mut st, &mut host_repaint),
                            Some("bind") => open_edit_new(&conn, screen_num, win.window, &mut text, scale, &mut st, false, None, &mut host_repaint),
                            Some("restore") => open_restore_current(&conn, screen_num, win.window, &mut text, scale, &mut st, &mut host_repaint),
                            Some("reload") => st.reload(),
                            Some("shortcuts") => open_shortcuts_help(&conn, screen_num, win.window, &mut text, scale, &mut st, &mut host_repaint),
                            Some("about") => open_about(&conn, screen_num, win.window, &mut text, scale, &mut st, &mut host_repaint),
                            _ => {}
                        }
                        dirty = true;
                        continue;
                    }

                    if bp.detail != 1 {
                        continue;
                    }

                    let mut host_repaint = || {
                        let _ = surf.present(&conn, win.window, win.gc, depth);
                    };

                    st.search_focused = false;
                    if st.rects.splitter.contains(px, py) {
                        st.dragging_split = true;
                    } else if !st.search.is_empty() && st.rects.search_clear.contains(px, py) {
                        st.search.clear();
                        st.update_search_highlights();
                        st.selected_row = 0;
                        st.table_scroll = 0;
                        dirty = true;
                    } else if st.rects.search.contains(px, py) {
                        st.search_focused = true;
                        dirty = true;
                    } else if st.rects.new_btn.contains(px, py) {
                        open_edit_new(&conn, screen_num, win.window, &mut text, scale, &mut st, true, None, &mut host_repaint);
                        dirty = true;
                    } else if st.rects.restore_all_btn.contains(px, py) {
                        open_restore_all(&conn, screen_num, win.window, &mut text, scale, &mut st, &mut host_repaint);
                        dirty = true;
                    } else if st.rects.overlay_btn.contains(px, py) {
                        let res_clone = st.result.clone();
                        let pal = st.pal;
                        let act = dialogs_ui::show_overlay_dialog(&conn, screen_num, win.window, &mut text, scale, pal, &res_clone, &mut host_repaint);
                        match act {
                            OverlayDialogAction::BindKey => {
                                open_edit_new(&conn, screen_num, win.window, &mut text, scale, &mut st, false, Some("key-overlay"), &mut host_repaint);
                            }
                            OverlayDialogAction::ShowNow => {
                                // Reap the overlay process when it exits (no zombie).
                                if let Ok(mut child) = Command::new(store::launcher()).arg("--overlay").spawn() {
                                    std::thread::spawn(move || {
                                        let _ = child.wait();
                                    });
                                }
                            }
                            OverlayDialogAction::Closed => {}
                        }
                        dirty = true;
                    } else if st.rects.undo_btn.contains(px, py) && st.can_undo() {
                        match apply::undo(None) {
                            Ok(e) => {
                                st.reload();
                                st.set_toast(format!("Undone: {}", e["what"].as_str().unwrap_or("")));
                            }
                            Err(e) => st.set_toast(format!("Not undone: {e}")),
                        }
                        dirty = true;
                    } else if st.rects.theme_btn.contains(px, py) {
                        let items: Vec<MenuItem> = look::SETTINGS
                            .iter()
                            .map(|&v| {
                                let mut it = MenuItem::action(v, look::setting_text(v));
                                if st.theme_choice == v {
                                    it = it.with_mark(MenuMark::Radio);
                                }
                                it
                            })
                            .collect();
                        let light = st.pal.is_light;
                        let ax = bp.root_x as i32 - (px - st.rects.theme_btn.x) as i32;
                        let ay = bp.root_y as i32 + (st.rects.theme_btn.bottom() - py) as i32;
                        let picked = {
                            let mut repaint = || {
                                let _ = surf.present(&conn, win.window, win.gc, depth);
                            };
                            context_menu::show_context_menu_with_expose(
                                &conn,
                                screen_num,
                                &mut text,
                                &mut icons,
                                &items,
                                ax,
                                ay,
                                scale,
                                None,
                                Some(light),
                                Some(&mut repaint),
                            )
                        };
                        if let Some(choice) = picked {
                            st.set_theme(&choice);
                            dirty = true;
                        }
                    } else if st.rects.edit_btn.contains(px, py) && st.can_edit_current() {
                        open_edit_for_current(&conn, screen_num, win.window, &mut text, scale, &mut st, &mut host_repaint);
                        dirty = true;
                    } else if st.rects.bind_btn.contains(px, py) && st.can_bind_selected_key() {
                        open_edit_new(&conn, screen_num, win.window, &mut text, scale, &mut st, false, None, &mut host_repaint);
                        dirty = true;
                    } else if st.rects.restore_btn.contains(px, py) && st.can_restore_current() {
                        open_restore_current(&conn, screen_num, win.window, &mut text, scale, &mut st, &mut host_repaint);
                        dirty = true;
                    } else if st.rects.tech_link.contains(px, py) {
                        st.tech_expanded = !st.tech_expanded;
                        dirty = true;
                    } else if st.rects.table_body.contains(px, py) {
                        let row_h = (22.0 * scale).round() as i32;
                        let idx = st.table_scroll + ((py - st.rects.table_body.y).max(0.0) as i32 / row_h) as usize;
                        if idx < st.panel_bindings().len() {
                            let is_dbl = st.last_click_row == Some(idx)
                                && st.last_click_time.elapsed() < Duration::from_millis(400);
                            st.selected_row = idx;
                            st.last_click_row = Some(idx);
                            st.last_click_key = None;
                            st.last_click_time = Instant::now();
                            if is_dbl && st.can_edit_current() {
                                open_edit_for_current(&conn, screen_num, win.window, &mut text, scale, &mut st, &mut host_repaint);
                            }
                            dirty = true;
                        }
                    } else if st.rects.kb_area.contains(px, py) {
                        if let Some(k) = st.canvas.key_at(px, py) {
                            let is_dbl = st.last_click_key.as_deref() == Some(k.as_str())
                                && st.last_click_time.elapsed() < Duration::from_millis(400);
                            st.canvas.selected_key = Some(k.clone());
                            if let Some(m) = kb_view::mod_of_key(&k) {
                                st.canvas.layer.toggle(m);
                            }
                            st.selected_row = 0;
                            st.table_scroll = 0;
                            st.last_click_key = Some(k);
                            st.last_click_row = None;
                            st.last_click_time = Instant::now();
                            if is_dbl {
                                if st.can_edit_current() {
                                    open_edit_for_current(&conn, screen_num, win.window, &mut text, scale, &mut st, &mut host_repaint);
                                } else if st.can_bind_selected_key() {
                                    open_edit_new(&conn, screen_num, win.window, &mut text, scale, &mut st, false, None, &mut host_repaint);
                                } else {
                                    open_edit_new(&conn, screen_num, win.window, &mut text, scale, &mut st, true, None, &mut host_repaint);
                                }
                            }
                            dirty = true;
                        } else if st.canvas.selected_key.is_some() {
                            st.canvas.selected_key = None;
                            st.selected_row = 0;
                            st.table_scroll = 0;
                            dirty = true;
                        }
                    } else {
                        for (i, &m) in combo::MODS.iter().enumerate() {
                            if st.rects.mod_btns[i].contains(px, py) {
                                st.canvas.layer.toggle(m);
                                st.selected_row = 0;
                                st.table_scroll = 0;
                                dirty = true;
                            }
                        }
                        for (i, gr) in st.rects.group_btns.iter().enumerate() {
                            if gr.contains(px, py) {
                                st.canvas.group = i;
                                dirty = true;
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == win.window => {
                    let g0 = pkeys.group0_keysym(kp.detail);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let mut host_repaint = || {
                        let _ = surf.present(&conn, win.window, win.gc, depth);
                    };

                    if ctrl && (g0 == b'f' as u32 || g0 == b'F' as u32) {
                        st.search_focused = true;
                        dirty = true;
                        continue;
                    }
                    if ctrl && (g0 == b'n' as u32 || g0 == b'N' as u32) {
                        open_edit_new(&conn, screen_num, win.window, &mut text, scale, &mut st, true, None, &mut host_repaint);
                        dirty = true;
                        continue;
                    }
                    if ctrl && (g0 == b'z' as u32 || g0 == b'Z' as u32) && st.can_undo() {
                        if let Ok(e) = apply::undo(None) {
                            st.reload();
                            st.set_toast(format!("Undone: {}", e["what"].as_str().unwrap_or("")));
                            dirty = true;
                        }
                        continue;
                    }
                    if g0 == 0xffc2 {
                        // F5
                        st.reload();
                        st.set_toast("Reloaded key bindings.");
                        dirty = true;
                        continue;
                    }
                    if g0 == 0xffbe {
                        // F1
                        open_shortcuts_help(&conn, screen_num, win.window, &mut text, scale, &mut st, &mut host_repaint);
                        dirty = true;
                        continue;
                    }

                    if st.search_focused {
                        if g0 == XK_ESCAPE {
                            if !st.search.is_empty() {
                                st.search.clear();
                                st.update_search_highlights();
                                st.selected_row = 0;
                                st.table_scroll = 0;
                            }
                            st.search_focused = false;
                            dirty = true;
                        } else if g0 == 0xff08 {
                            st.search.pop();
                            st.update_search_highlights();
                            st.selected_row = 0;
                            st.table_scroll = 0;
                            dirty = true;
                        } else if let Some(ch) = key_input_char(&kp, &core_km, l3_mask, &pkeys) {
                            st.search.push(ch);
                            st.update_search_highlights();
                            st.selected_row = 0;
                            st.table_scroll = 0;
                            dirty = true;
                        }
                        continue;
                    }

                    let len = st.panel_bindings().len();
                    if g0 == XK_ESCAPE {
                        if !st.search.is_empty() {
                            st.search.clear();
                            st.update_search_highlights();
                            dirty = true;
                        } else if st.canvas.selected_key.is_some() {
                            st.canvas.selected_key = None;
                            st.selected_row = 0;
                            st.table_scroll = 0;
                            dirty = true;
                        }
                    } else if g0 == XK_DOWN && len > 0 {
                        st.selected_row = (st.selected_row + 1).min(len - 1);
                        let row_h = (22.0 * scale).round() as i32;
                        let vis = ((st.rects.table_body.h as i32) / row_h).max(1) as usize;
                        if st.selected_row >= st.table_scroll + vis {
                            st.table_scroll = st.selected_row + 1 - vis;
                        }
                        dirty = true;
                    } else if g0 == XK_UP && len > 0 {
                        st.selected_row = st.selected_row.saturating_sub(1);
                        if st.selected_row < st.table_scroll {
                            st.table_scroll = st.selected_row;
                        }
                        dirty = true;
                    } else if g0 == XK_RETURN && st.can_edit_current() {
                        open_edit_for_current(&conn, screen_num, win.window, &mut text, scale, &mut st, &mut host_repaint);
                        dirty = true;
                    }
                }
                Event::MappingNotify(_) => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    core_km = CoreKeymap::from_connection(&conn);
                    l3_mask = common_xkb::level3_mask(&conn, &core_km);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    pkeys = PhysicalKeys::from_connection(&conn);
                    core_km = CoreKeymap::from_connection(&conn);
                    l3_mask = common_xkb::level3_mask(&conn, &core_km);
                }
                _ => {}
            }
        }

        // The shell theme (or the saved choice) changed: follow it.
        let theme_event = theme_watch.as_mut().is_some_and(|w| !w.drain_changes().is_empty());
        let theme_due = theme_watch.is_none() && last_theme_poll.elapsed() >= THEME_POLL_FALLBACK;
        if follows_shell(&st) && (theme_event || theme_due) {
            last_theme_poll = Instant::now();
            let want_pal = look::effective_palette(Some("follow"), None);
            if want_pal != st.pal {
                st.pal = want_pal;
                dirty = true;
            }
        }

        if dirty {
            paint_window(&mut surf, &mut text, &mut st, ww, wh, scale);
            let _ = surf.present(&conn, win.window, win.gc, depth);
            dirty = false;
        }

        // Sleep until the next X event; wake early only for a pending timer (toast expiry,
        // following the shell theme). An idle window makes no wakeups at all.
        let mut timeout_ms: i32 = -1;
        if let Some((_, exp)) = st.status_toast {
            let now = Instant::now();
            if now >= exp {
                st.status_toast = None;
                dirty = true;
                continue;
            }
            timeout_ms = (exp - now).as_millis().min(i32::MAX as u128) as i32 + 1;
        }
        if follows_shell(&st) && theme_watch.is_none() {
            let left = THEME_POLL_FALLBACK.saturating_sub(last_theme_poll.elapsed()).as_millis() as i32 + 1;
            timeout_ms = if timeout_ms < 0 { left } else { timeout_ms.min(left) };
        }
        let _ = conn.flush();
        let mut pfds = [
            libc::pollfd { fd: conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd {
                fd: theme_watch.as_ref().map_or(-1, FileWatcher::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
    }

    // Persist outer geometry on close (unless standalone/shot)
    if !opts.standalone {
        if let Some(ref gs) = geom_store {
            if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window) {
                let maxd = window_geom::is_maximized(&conn, win.window);
                let _ = gs.save("main", SavedGeom::new(ox, oy, ow, oh, maxd, scale));
            }
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    0
}
