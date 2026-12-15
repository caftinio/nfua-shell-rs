//! Dual-mode renderer for the NFUA Super+S Search Flyout:
//! - `UiStyle::Classic`: sharp 1:1 parity with classic Dark/Light + Full/Compact + top/bottom box.
//! - `UiStyle::Modern`: **Code C — Soft Fluent** floating rounded panel (`14 lpx`), top rounded
//!   search bar (`10 lpx`), full-pill category filter chips, `12 lpx` Top Apps & inspector cards,
//!   `8 lpx` rounded list hover rows, and full-pill primary/secondary action buttons.

use std::borrow::Cow;
use std::collections::HashMap;

use nfua_common_rs::glass::PopupGlassCache;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::{blit_rgba_to_bgra, IconLoader};
use nfua_common_rs::modern_ui::{
    self, draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::{clamp_len, VScrollbar};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot, UiStyle};
use serde_json::{Map, Value};

use crate::glyphs::{self, ThumbCache};
use crate::model::{
    fmt_date, fmt_size, index_status_text, short_path, type_name, ActionItem, DaemonStatus,
    GlyphKind, HitKind, HitZone, HomeResponse, LayoutMetrics, RectI, Row, RowKind, SearchItem,
    CHEV_W, TABS, TILE_W,
};
use crate::placement::LayoutMode;

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg: (u8, u8, u8),
    pub pane: (u8, u8, u8),
    pub edge: (u8, u8, u8),
    pub line: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub dim: (u8, u8, u8),
    pub faint: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub sel: (u8, u8, u8),
    pub pane_hover: (u8, u8, u8),
    pub pane_sel: (u8, u8, u8),
    pub tile: (u8, u8, u8),
    pub tile_hover: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub accent_text: (u8, u8, u8),
    pub box_focus: (u8, u8, u8),
    pub box_bg: (u8, u8, u8),
    pub box_text: (u8, u8, u8),
    pub box_hint: (u8, u8, u8),
    pub box_glyph: (u8, u8, u8),
    pub scroll: (u8, u8, u8),
}

impl Palette {
    pub fn from_snapshot(th: &ThemeSnapshot, light_override: Option<bool>) -> Self {
        let light = light_override.unwrap_or(th.shell_mode == ThemeMode::Light);
        let accent = theme::hex_to_rgb(&th.accent)
            .unwrap_or(if light { (0, 103, 192) } else { (0, 120, 215) });
        if light {
            let box_bg = (0xff, 0xff, 0xff);
            let box_focus = theme::ensure_visible_on_bg(accent, box_bg, 3.5);
            let accent_text = theme::contrast_ink(box_focus);
            Self {
                bg: (0xf2, 0xf2, 0xf2),
                pane: (0xfb, 0xfb, 0xfb),
                edge: (0xa0, 0xa0, 0xa0),
                line: (0xdc, 0xdc, 0xdc),
                text: (0x00, 0x00, 0x00),
                dim: (0x4c, 0x4c, 0x4c),
                faint: (0x5c, 0x5c, 0x5c),
                hover: (0xe5, 0xe5, 0xe5),
                sel: (0xd9, 0xd9, 0xd9),
                pane_hover: (0xec, 0xec, 0xec),
                pane_sel: (0xde, 0xde, 0xde),
                tile: (0xe6, 0xe6, 0xe6),
                tile_hover: (0xdc, 0xdc, 0xdc),
                accent,
                accent_text,
                box_focus,
                box_bg,
                box_text: (0x00, 0x00, 0x00),
                box_hint: (0x6e, 0x6e, 0x6e),
                box_glyph: (0x00, 0x00, 0x00),
                scroll: (0xa6, 0xa6, 0xa6),
            }
        } else {
            let box_bg = (0x23, 0x27, 0x33);
            let box_focus = theme::ensure_visible_on_bg(accent, box_bg, 3.5);
            let accent_text = theme::contrast_ink(box_focus);
            Self {
                bg: (0x1f, 0x1f, 0x1f),
                pane: (0x2b, 0x2b, 0x2b),
                edge: (0x3c, 0x3c, 0x3c),
                line: (0x3f, 0x3f, 0x3f),
                text: (0xff, 0xff, 0xff),
                dim: (0xa8, 0xa8, 0xa8),
                faint: (0x94, 0x94, 0x94),
                hover: (0x33, 0x33, 0x33),
                sel: (0x45, 0x45, 0x45),
                pane_hover: (0x3a, 0x3a, 0x3a),
                pane_sel: (0x4a, 0x4a, 0x4a),
                tile: (0x2d, 0x2d, 0x2d),
                tile_hover: (0x3b, 0x3b, 0x3b),
                accent,
                accent_text,
                box_focus,
                box_bg,
                box_text: (0xff, 0xff, 0xff),
                box_hint: (0x9b, 0xa3, 0xb4),
                box_glyph: (0xd8, 0xde, 0xe9),
                scroll: (0x8a, 0x8a, 0x8a),
            }
        }
    }
}

/// Snapshot of UI state needed for a single atomic frame render.
pub struct RenderCtx<'a> {
    pub w: i32,
    pub h: i32,
    pub lw: i32,
    pub scale: f32,
    pub mode: LayoutMode,
    pub expanded: bool,
    pub box_top: bool,
    pub has_box: bool,
    pub metrics: LayoutMetrics,
    pub query: &'a str,
    pub cur: usize,
    pub anchor: Option<usize>,
    pub blink: bool,
    pub cat: usize,
    pub rows: &'a [Row],
    pub sel: isize,
    pub tile: usize,
    pub scroll: i32,
    pub content_h: i32,
    pub dragging_scrollbar: bool,
    pub selected_item: Option<&'a SearchItem>,
    pub actions: &'a [ActionItem],
    pub pane_focus: bool,
    pub act_sel: usize,
    pub hover: Option<HitKind>,
    pub home: Option<&'a HomeResponse>,
    pub status: &'a DaemonStatus,
    pub cfg_cap_on: bool,
    pub snippets: &'a HashMap<String, Vec<String>>,
    pub light_override: Option<bool>,
    pub ui_style: UiStyle,
    pub theme: &'a ThemeSnapshot,
    pub custom_colors: Option<&'a Map<String, Value>>,
}

/// Logical geometry regions shared by both the renderer and event/hit-test controller.
#[derive(Debug, Clone, Copy)]
pub struct PanelRegions {
    pub box_rect: RectI,
    pub tabs_y: i32,
    pub tab_h: i32,
    pub list_rect: RectI,
    pub pane_rect: RectI,
    pub box_text_x: i32,
    pub box_text_w: i32,
}

#[allow(clippy::too_many_arguments)]
pub fn compute_panel_regions(
    w: i32,
    h: i32,
    lw: i32,
    mode: LayoutMode,
    metrics: LayoutMetrics,
    box_top: bool,
    has_box: bool,
    ui_style: UiStyle,
) -> PanelRegions {
    if !ui_style.is_modern() {
        let box_h = if has_box { metrics.box_h } else { 0 };
        let tabs_y = if box_top && has_box { metrics.box_h } else { 0 };
        let tab_h = metrics.tab_h;
        let body_y = tabs_y + tab_h;
        let body_h = (h - tab_h - box_h).max(1);
        let box_rect = RectI::new(0, if box_top { 0 } else { h - box_h }, w, box_h);
        return PanelRegions {
            box_rect,
            tabs_y,
            tab_h,
            list_rect: RectI::new(0, body_y, lw, body_h),
            pane_rect: RectI::new(lw, body_y, (w - lw).max(0), body_h),
            box_text_x: 46,
            box_text_w: (w - 46 - 14).max(40),
        };
    }

    // Modern (Code C — Soft Fluent): floating rounded panel with top rounded search input card
    let pad_x = if mode == LayoutMode::Full { 14 } else { 12 };
    let pad_top = if mode == LayoutMode::Full { 14 } else { 12 };
    let pad_bot = 12;
    let card_h = if mode == LayoutMode::Full { 42 } else { 36 };
    let tab_h = if mode == LayoutMode::Full { 40 } else { 36 };

    let (box_rect, tabs_y) = if has_box {
        let br = RectI::new(pad_x, pad_top, (w - pad_x * 2).max(40), card_h);
        (br, pad_top + card_h + 6)
    } else {
        (RectI::new(pad_x, 0, 0, 0), 10)
    };

    let body_y = tabs_y + tab_h + 4;
    let body_h = (h - body_y - pad_bot).max(1);
    let pane_x = lw + 4;
    let pane_w = (w - pane_x - pad_x).max(0);
    let box_text_x = box_rect.x + 40;
    let box_text_w = (box_rect.w - 40 - 14).max(40);

    PanelRegions {
        box_rect,
        tabs_y,
        tab_h,
        list_rect: RectI::new(0, body_y, lw, body_h),
        pane_rect: RectI::new(pane_x, body_y, pane_w, body_h),
        box_text_x,
        box_text_w,
    }
}

impl<'a> RenderCtx<'a> {
    pub fn pane_shown(&self) -> bool {
        self.mode == LayoutMode::Full || self.expanded
    }

    pub fn is_modern(&self) -> bool {
        self.ui_style.is_modern()
    }

    pub fn regions(&self) -> PanelRegions {
        compute_panel_regions(
            self.w,
            self.h,
            self.lw,
            self.mode,
            self.metrics,
            self.box_top,
            self.has_box,
            self.ui_style,
        )
    }
}

#[derive(Debug, Clone)]
pub struct TabLayout {
    pub slots: Vec<(usize, i32, i32)>,
    pub overflow: Option<(i32, i32, Vec<usize>)>,
}

fn tr_header_title(s: &str) -> Cow<'_, str> {
    if let Some(idx) = s.rfind(" (") {
        let rest = &s[idx + 2..];
        if rest.ends_with("+)") {
            let prefix = &s[..idx];
            return Cow::Owned(format!("{} ({rest}", i18n::tr_dyn(prefix)));
        }
    }
    i18n::tr_dyn(s)
}

fn tr_note_text(s: &str) -> Cow<'_, str> {
    let direct = i18n::tr_dyn(s);
    if direct.as_ref() != s {
        return direct;
    }
    if let Some(rest) = s.strip_prefix("No results for ") {
        if i18n::tr("No matches") != "No matches" {
            return Cow::Owned(format!("{} — {rest}", i18n::tr("No matches")));
        }
    }
    if let Some(after) = s.strip_prefix("Still reading file contents (") {
        if i18n::tr("Still indexing: results may be incomplete") != "Still indexing: results may be incomplete" {
            return Cow::Owned(format!("{} ({after}", i18n::tr("Still indexing: results may be incomplete")));
        }
    }
    Cow::Borrowed(s)
}

fn tr_index_status(st: &DaemonStatus, cfg_cap_on: bool) -> String {
    if st.state.is_empty() {
        return String::new();
    }
    if i18n::tr("Search service is not running") == "Search service is not running" {
        return index_status_text(st, cfg_cap_on);
    }
    let mut text = match st.state.as_str() {
        "offline" => i18n::tr("Search service is not running").to_string(),
        "idle" | "updating" => format!(
            "{} {}",
            i18n::tr("Items:"),
            crate::model::fmt_thousands(st.entries)
        ),
        "paused" => i18n::tr("Indexing is paused: results may be incomplete").to_string(),
        "indexing" | "reading contents" => format!(
            "{} • {} {}",
            i18n::tr("Still indexing: results may be incomplete"),
            i18n::tr("Items:"),
            crate::model::fmt_thousands(st.entries)
        ),
        other => format!("{}: {other}", i18n::tr("Indexing Options")),
    };
    if !text.is_empty() && (st.memory_cap_on || cfg_cap_on) {
        text.push_str(i18n::tr(" • memory cap on"));
    }
    text
}

fn tr_type_name(it: &SearchItem) -> String {
    let raw = type_name(it);
    if it.item_type == "calc" && !it.badge.is_empty() && !it.unit.is_empty() {
        return format!("{} ({})", i18n::tr("Unit Converter"), it.unit);
    }
    if raw == "C/C++ Source File" {
        let translated = i18n::tr("C++ Source File");
        if translated != "C++ Source File" {
            return translated.to_string();
        }
    }
    i18n::tr_dyn(&raw).into_owned()
}

fn tr_item_display_name(it: &SearchItem) -> Cow<'_, str> {
    match it.item_type.as_str() {
        "app" | "setting" | "command" => i18n::tr_dyn(&it.name),
        _ => Cow::Borrowed(&it.name),
    }
}

fn tr_subtitle(it: &SearchItem) -> String {
    if it.install {
        return if it.sub.is_empty() {
            i18n::tr("Install with App Installer").into()
        } else {
            i18n::tr_dyn(&it.sub).into_owned()
        };
    }
    match it.item_type.as_str() {
        "file" | "folder" => format!("{}  •  {}", tr_type_name(it), short_path(&it.dir)),
        "app" | "setting" => tr_type_name(it),
        _ => {
            if !it.sub.is_empty() {
                i18n::tr_dyn(&it.sub).into_owned()
            } else {
                tr_type_name(it)
            }
        }
    }
}

fn tr_row_extra(it: &SearchItem) -> String {
    if it.install {
        return i18n::tr("App Installer").into();
    }
    match it.item_type.as_str() {
        "file" | "folder" => {
            if it.match_how == "content" {
                if i18n::tr("Search") != "Search" {
                    short_path(&it.dir)
                } else {
                    format!("text inside • {}", short_path(&it.dir))
                }
            } else {
                short_path(&it.dir)
            }
        }
        "web" => i18n::tr("- See web results").into(),
        "url" | "calc" | "color" | "command" => i18n::tr_dyn(&it.sub).into_owned(),
        _ => String::new(),
    }
}

fn tr_action_label(raw: &str) -> String {
    let direct = i18n::tr_dyn(raw);
    if direct.as_ref() != raw {
        return direct.into_owned();
    }
    if i18n::tr("Copy") != "Copy" {
        for prefix in ["Copy number ", "Copy HEX ", "Copy RGB ", "Copy HSL "] {
            if let Some(rest) = raw.strip_prefix(prefix) {
                let tag = prefix.strip_prefix("Copy ").unwrap_or("").trim();
                return if tag == "number" {
                    format!("{} {rest}", i18n::tr("Copy"))
                } else {
                    format!("{} {tag} {rest}", i18n::tr("Copy"))
                };
            }
        }
    }
    raw.to_string()
}

pub fn compute_tab_slots(
    text: &mut TextEngine,
    w: i32,
    mode: LayoutMode,
    metrics: LayoutMetrics,
    active_cat: usize,
    scale: f32,
) -> TabLayout {
    let mut widths = Vec::with_capacity(TABS.len());
    for (i, (_, label)) in TABS.iter().enumerate() {
        let disp = i18n::tr(label);
        let role = if i == active_cat {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let lw = (text.measure_width(disp, 14.0, scale, role) as f32 / scale) as i32;
        widths.push(lw + metrics.tab_pad);
    }

    let total_w: i32 = widths.iter().sum();
    let room = w - metrics.tab_h;
    if mode == LayoutMode::Full || 8 + total_w <= room {
        let mut x = 8;
        let mut slots = Vec::with_capacity(TABS.len());
        for (i, tw) in widths.into_iter().enumerate() {
            slots.push((i, x, tw));
            x += tw;
        }
        return TabLayout {
            slots,
            overflow: None,
        };
    }

    let more_w = |rest: &[usize], te: &mut TextEngine| -> i32 {
        let act = rest.contains(&active_cat);
        let label = if act {
            i18n::tr(TABS[active_cat].1)
        } else {
            i18n::tr("More")
        };
        let role = if act {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let lw = (te.measure_width(label, 14.0, scale, role) as f32 / scale) as i32;
        lw + metrics.tab_pad + 14
    };

    let mut n = TABS.len();
    while n > 1 {
        let rest: Vec<usize> = (n..TABS.len()).collect();
        let sum_first: i32 = widths[..n].iter().sum();
        if 8 + sum_first + more_w(&rest, text) <= room {
            break;
        }
        n -= 1;
    }

    let mut x = 8;
    let mut slots = Vec::with_capacity(n);
    for (i, &tw) in widths[..n].iter().enumerate() {
        slots.push((i, x, tw));
        x += tw;
    }
    let rest: Vec<usize> = (n..TABS.len()).collect();
    let mw = more_w(&rest, text);
    TabLayout {
        slots,
        overflow: Some((x, mw, rest)),
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_tab_slots_modern(
    text: &mut TextEngine,
    w: i32,
    active_cat: usize,
    scale: f32,
    font_sz: f32,
    pad_x: i32,
    gap: i32,
    chip_pad: i32,
    more_btn_w: i32,
) -> TabLayout {
    let mut widths = Vec::with_capacity(TABS.len());
    for (i, (_, label)) in TABS.iter().enumerate() {
        let disp = i18n::tr(label);
        let role = if i == active_cat {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let lw = (text.measure_width(disp, font_sz, scale, role) as f32 / scale).ceil() as i32;
        widths.push(lw + chip_pad);
    }

    let total_w: i32 = widths.iter().sum::<i32>() + gap * (TABS.len().saturating_sub(1) as i32);
    let room = w - pad_x - more_btn_w - 8;
    if pad_x + total_w <= room {
        let mut x = pad_x;
        let mut slots = Vec::with_capacity(TABS.len());
        for (i, tw) in widths.into_iter().enumerate() {
            slots.push((i, x, tw));
            x += tw + gap;
        }
        return TabLayout {
            slots,
            overflow: None,
        };
    }

    let more_w = |rest: &[usize], te: &mut TextEngine| -> i32 {
        let act = rest.contains(&active_cat);
        let label = if act {
            i18n::tr(TABS[active_cat].1)
        } else {
            i18n::tr("More")
        };
        let role = if act {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let lw = (te.measure_width(label, font_sz, scale, role) as f32 / scale).ceil() as i32;
        lw + chip_pad + 12
    };

    let mut n = TABS.len();
    while n > 1 {
        let rest: Vec<usize> = (n..TABS.len()).collect();
        let sum_first: i32 = widths[..n].iter().sum::<i32>() + gap * (n as i32);
        if pad_x + sum_first + more_w(&rest, text) <= room {
            break;
        }
        n -= 1;
    }

    let mut x = pad_x;
    let mut slots = Vec::with_capacity(n);
    for (i, &tw) in widths[..n].iter().enumerate() {
        slots.push((i, x, tw));
        x += tw + gap;
    }
    let rest: Vec<usize> = (n..TABS.len()).collect();
    let mw = more_w(&rest, text);
    TabLayout {
        slots,
        overflow: Some((x, mw, rest)),
    }
}

fn rgb_is_light(c: (u8, u8, u8)) -> bool {
    theme::contrast_ink(c) != (255, 255, 255)
}

/// Resolve `ModernTokens` honoring BOTH dark and light `modern_colors` overrides
/// (Warm Cream, Latte Linen, Sakura Pastel, Sky Pastel, Nordic Slate, Amber Dusk, etc.)
/// whenever their brightness polarity matches `light`, preserving strict WCAG contrast.
pub fn resolve_modern_tokens(
    light: bool,
    accent_hex: &str,
    custom_colors: Option<&Map<String, Value>>,
) -> ModernTokens {
    let owned_map;
    let overrides: &Map<String, Value> = match custom_colors {
        Some(m) => m,
        None => {
            owned_map = modern_ui::current_custom_colors();
            &owned_map
        }
    };
    let mut tok = nfua_ui::palette::tokens_for(modern_ui::current_palette_id(), light, accent_hex);
    tok.apply_overrides(overrides);
    if theme::contrast_ratio_rgb(tok.muted, tok.card) < 4.5 {
        tok.muted = theme::ensure_visible_on_bg(tok.muted, tok.card, 4.5);
    }
    tok
}

/// Render the entire flyout frame into `surf` using explicit `ModernTokens` and return hit zones.
#[cfg(test)]
pub fn render_flyout_with_tokens(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    thumbs: &mut ThumbCache,
    ctx: &RenderCtx<'_>,
    pal: &Palette,
    tok: &ModernTokens,
) -> (Vec<HitZone>, Vec<usize>) {
    render_flyout_with_tokens_and_glass(surf, text, icons, thumbs, ctx, pal, tok, None)
}

/// Render the flyout frame into `surf`, optionally compositing over a Tier 1 [`PopupGlassCache`].
#[allow(clippy::too_many_arguments)]
pub fn render_flyout_with_tokens_and_glass(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    thumbs: &mut ThumbCache,
    ctx: &RenderCtx<'_>,
    pal: &Palette,
    tok: &ModernTokens,
    glass_bg: Option<&PopupGlassCache>,
) -> (Vec<HitZone>, Vec<usize>) {
    let regions = ctx.regions();
    let sc = ctx.scale;
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let mut hits = Vec::with_capacity(64);
    let use_glass = glass_bg.is_some_and(|g| g.blit_into(surf));

    if ctx.is_modern() {
        let r_win = ModernTokens::radius_px(tok.r_window, pw, ph, sc);
        if !use_glass {
            let outer = if tok.is_light {
                mix_rgb(tok.canvas, (0, 0, 0), 0.08)
            } else {
                mix_rgb(tok.canvas, (0, 0, 0), 0.45)
            };
            surf.clear(outer);
            fill_rounded_rect(surf, 0, 0, pw, ph, r_win, tok.canvas);
        }

        // 1. Top Modern Search Bar (`10 lpx` rounded input card)
        if ctx.has_box {
            paint_box(surf, text, icons, ctx, &regions, pal, tok, &mut hits);
        }

        // 2. Full-Pill Category Filter Chips
        let overflow_tabs = paint_tabs(surf, text, icons, ctx, &regions, pal, tok, &mut hits);

        // 3. Left Results List (`12 lpx` Top Apps cards + `8 lpx` rounded hover rows)
        paint_list(surf, text, icons, ctx, &regions, pal, tok, &mut hits);

        // 4. Right Preview / Inspector Card (`12 lpx` card + full-pill action buttons)
        paint_pane(surf, text, icons, thumbs, ctx, &regions, pal, tok, &mut hits);

        // 5. Crisp 1px `tok.border_strong` rounded outer border (Fresnel rim already drawn in glass mode)
        if !use_glass {
            let bw = (1.0 * sc).round().max(1.0) as i32;
            stroke_rounded_rect(surf, 0, 0, pw, ph, r_win, bw, tok.border_strong);
        }

        return (hits, overflow_tabs);
    }

    // Classic mode: 100% sharp classic Search UI (or uncomposited glass when enabled)
    if !use_glass {
        surf.clear(pal.bg);
    }

    // 1. Top Category Tabs Bar
    let overflow_tabs = paint_tabs(surf, text, icons, ctx, &regions, pal, tok, &mut hits);

    // 2. Left Results List
    paint_list(surf, text, icons, ctx, &regions, pal, tok, &mut hits);

    // 3. Right Preview / Home Pane
    paint_pane(surf, text, icons, thumbs, ctx, &regions, pal, tok, &mut hits);

    // 4. Bottom (or Top) Search Input Box
    if ctx.has_box {
        paint_box(surf, text, icons, ctx, &regions, pal, tok, &mut hits);
    }

    // 5. Crisp 1 physical px cosmetic outer edges on the sides away from the taskbar
    if !use_glass {
        let edge_y = if ctx.box_top { ph - 1 } else { 0 };
        surf.fill_rect(0, edge_y, pw, 1, pal.edge);
        surf.fill_rect(pw - 1, 0, 1, ph, pal.edge);
    }

    (hits, overflow_tabs)
}

/// Render the entire flyout frame into `surf` and return logical hit zones + overflow tab indices.
#[cfg(test)]
pub fn render_flyout(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    thumbs: &mut ThumbCache,
    ctx: &RenderCtx<'_>,
) -> (Vec<HitZone>, Vec<usize>) {
    render_flyout_with_glass(surf, text, icons, thumbs, ctx, None)
}

/// Render the entire flyout frame into `surf` with optional pre-rendered Tier 1 [`PopupGlassCache`].
pub fn render_flyout_with_glass(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    thumbs: &mut ThumbCache,
    ctx: &RenderCtx<'_>,
    glass_bg: Option<&PopupGlassCache>,
) -> (Vec<HitZone>, Vec<usize>) {
    let light = ctx
        .light_override
        .unwrap_or(ctx.theme.shell_mode == ThemeMode::Light);
    let pal = Palette::from_snapshot(ctx.theme, ctx.light_override);
    let tok = resolve_modern_tokens(light, &ctx.theme.accent, ctx.custom_colors);
    render_flyout_with_tokens_and_glass(surf, text, icons, thumbs, ctx, &pal, &tok, glass_bg)
}

#[allow(clippy::too_many_arguments)]
fn paint_tabs(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    ctx: &RenderCtx<'_>,
    regions: &PanelRegions,
    pal: &Palette,
    tok: &ModernTokens,
    hits: &mut Vec<HitZone>,
) -> Vec<usize> {
    let sc = ctx.scale;
    let px = |v: i32| ((v as f32) * sc).round() as i32;
    let ty = regions.tabs_y;
    let tab_h = regions.tab_h;

    if ctx.is_modern() {
        let pad_x = if ctx.mode == LayoutMode::Full { 14 } else { 12 };
        let gap = if ctx.mode == LayoutMode::Full { 6 } else { 5 };
        let chip_h = if ctx.mode == LayoutMode::Full { 28 } else { 26 };
        let chip_pad = if ctx.mode == LayoutMode::Full { 20 } else { 16 };
        let font_sz = if ctx.mode == LayoutMode::Full { 12.5 } else { 12.0 };
        let cy = ty + (tab_h - chip_h) / 2;
        let more_btn_w = chip_h;
        let bw = (1.0 * sc).round().max(1.0) as i32;

        let layout = compute_tab_slots_modern(
            text,
            ctx.w,
            ctx.cat,
            sc,
            font_sz,
            pad_x,
            gap,
            chip_pad,
            more_btn_w,
        );

        for &(i, x, w) in &layout.slots {
            let label = i18n::tr(TABS[i].1);
            let active = i == ctx.cat;
            let hov = ctx.hover == Some(HitKind::Tab(i));
            let rx = px(x);
            let ry = px(cy);
            let rw = px(w);
            let rh = px(chip_h);
            let r_pill = ModernTokens::radius_px(tok.r_pill, rw, rh, sc);

            let (role, col) = if active {
                fill_rounded_rect(surf, rx, ry, rw, rh, r_pill, tok.accent);
                (FontRole::UiBold, tok.accent_ink)
            } else {
                let bg = if hov { tok.hover } else { tok.card };
                let bd = if hov { tok.border_strong } else { tok.border };
                fill_rounded_rect(surf, rx, ry, rw, rh, r_pill, bg);
                stroke_rounded_rect(surf, rx, ry, rw, rh, r_pill, bw, bd);
                (FontRole::UiRegular, if hov { tok.text } else { tok.muted })
            };
            draw_text_centered(surf, text, rx, ry, rw, rh, label, font_sz, sc, role, col);
            hits.push(HitZone {
                rect: RectI::new(x, cy, w, chip_h),
                kind: HitKind::Tab(i),
            });
        }

        let mut overflow_out = Vec::new();
        if let Some((x, w, rest)) = layout.overflow {
            let active = rest.contains(&ctx.cat);
            let label = if active {
                i18n::tr(TABS[ctx.cat].1)
            } else {
                i18n::tr("More")
            };
            let hov = ctx.hover == Some(HitKind::TabMore);
            let rx = px(x);
            let ry = px(cy);
            let rw = px(w);
            let rh = px(chip_h);
            let r_pill = ModernTokens::radius_px(tok.r_pill, rw, rh, sc);

            let (role, col) = if active {
                fill_rounded_rect(surf, rx, ry, rw, rh, r_pill, tok.accent);
                (FontRole::UiBold, tok.accent_ink)
            } else {
                let bg = if hov { tok.hover } else { tok.card };
                let bd = if hov { tok.border_strong } else { tok.border };
                fill_rounded_rect(surf, rx, ry, rw, rh, r_pill, bg);
                stroke_rounded_rect(surf, rx, ry, rw, rh, r_pill, bw, bd);
                (FontRole::UiRegular, if hov { tok.text } else { tok.muted })
            };
            draw_text_centered(
                surf,
                text,
                rx,
                ry,
                px(w - 12),
                rh,
                label,
                font_sz,
                sc,
                role,
                col,
            );
            glyphs::draw_glyph(
                surf,
                icons,
                GlyphKind::ChevronDown,
                ((x + w) as f32 - 13.0) * sc,
                (cy as f32 + chip_h as f32 / 2.0) * sc,
                8.5 * sc,
                col,
            );
            hits.push(HitZone {
                rect: RectI::new(x, cy, w, chip_h),
                kind: HitKind::TabMore,
            });
            overflow_out = rest;
        }

        // Top-right `...` More circular pill button
        let mx = ctx.w - pad_x - more_btn_w;
        let hov_m = ctx.hover == Some(HitKind::More);
        let mrx = px(mx);
        let mry = px(cy);
        let mrw = px(more_btn_w);
        let mrh = px(chip_h);
        let r_pill = ModernTokens::radius_px(tok.r_pill, mrw, mrh, sc);
        fill_rounded_rect(
            surf,
            mrx,
            mry,
            mrw,
            mrh,
            r_pill,
            if hov_m { tok.hover } else { tok.card },
        );
        stroke_rounded_rect(
            surf,
            mrx,
            mry,
            mrw,
            mrh,
            r_pill,
            bw,
            if hov_m { tok.border_strong } else { tok.border },
        );
        glyphs::draw_glyph(
            surf,
            icons,
            GlyphKind::More,
            (mx as f32 + more_btn_w as f32 / 2.0) * sc,
            (cy as f32 + chip_h as f32 / 2.0) * sc,
            14.5 * sc,
            if hov_m { tok.text } else { tok.muted },
        );
        hits.push(HitZone {
            rect: RectI::new(mx, cy, more_btn_w, chip_h),
            kind: HitKind::More,
        });

        return overflow_out;
    }

    let layout = compute_tab_slots(text, ctx.w, ctx.mode, ctx.metrics, ctx.cat, sc);

    for &(i, x, w) in &layout.slots {
        let label = i18n::tr(TABS[i].1);
        let active = i == ctx.cat;
        let hov = ctx.hover == Some(HitKind::Tab(i));
        let role = if active {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let col = if active || hov { pal.text } else { pal.dim };
        draw_text_centered(surf, text, px(x), px(ty), px(w), px(tab_h), label, 14.0, sc, role, col);
        if active {
            surf.fill_rect(px(x + 11), px(ty + tab_h - 5), px(w - 22), px(3).max(2), pal.accent);
        }
        hits.push(HitZone {
            rect: RectI::new(x, ty, w, tab_h),
            kind: HitKind::Tab(i),
        });
    }

    let mut overflow_out = Vec::new();
    if let Some((x, w, rest)) = layout.overflow {
        let active = rest.contains(&ctx.cat);
        let label = if active {
            i18n::tr(TABS[ctx.cat].1)
        } else {
            i18n::tr("More")
        };
        let hov = ctx.hover == Some(HitKind::TabMore);
        let role = if active {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let col = if active || hov { pal.text } else { pal.dim };
        draw_text_centered(
            surf,
            text,
            px(x),
            px(ty),
            px(w - 14),
            px(tab_h),
            label,
            14.0,
            sc,
            role,
            col,
        );
        glyphs::draw_glyph(
            surf,
            icons,
            GlyphKind::ChevronDown,
            ((x + w) as f32 - 17.5) * sc,
            (ty as f32 + tab_h as f32 / 2.0) * sc,
            9.0 * sc,
            col,
        );
        if active {
            surf.fill_rect(px(x + 11), px(ty + tab_h - 5), px(w - 36), px(3).max(2), pal.accent);
        }
        hits.push(HitZone {
            rect: RectI::new(x, ty, w, tab_h),
            kind: HitKind::TabMore,
        });
        overflow_out = rest;
    }

    // Top-right `...` More button
    let mx = ctx.w - tab_h;
    if ctx.hover == Some(HitKind::More) {
        surf.fill_rect(px(mx), px(ty), px(tab_h), px(tab_h), pal.hover);
    }
    glyphs::draw_glyph(
        surf,
        icons,
        GlyphKind::More,
        (mx as f32 + tab_h as f32 / 2.0) * sc,
        (ty as f32 + tab_h as f32 / 2.0) * sc,
        16.0 * sc,
        pal.text,
    );
    hits.push(HitZone {
        rect: RectI::new(mx, ty, tab_h, tab_h),
        kind: HitKind::More,
    });

    overflow_out
}

#[allow(clippy::too_many_arguments)]
fn paint_list(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    ctx: &RenderCtx<'_>,
    regions: &PanelRegions,
    pal: &Palette,
    tok: &ModernTokens,
    hits: &mut Vec<HitZone>,
) {
    let sc = ctx.scale;
    let px = |v: i32| ((v as f32) * sc).round() as i32;
    let modern = ctx.is_modern();
    let lr = regions.list_rect;
    let lr_top_px = px(lr.y);
    let lr_bot_px = px(lr.y + lr.h);
    let text_col = if modern { tok.text } else { pal.text };
    let dim_col = if modern { tok.muted } else { pal.dim };
    let faint_col = if modern { tok.muted } else { pal.faint };
    let bw = (1.0 * sc).round().max(1.0) as i32;
    let fbw = (1.5 * sc).round().max(2.0) as i32;

    for (i, r) in ctx.rows.iter().enumerate() {
        let y = lr.y + r.y - ctx.scroll;
        if y + r.h <= lr.y || y >= lr.y + lr.h {
            continue;
        }
        let y_px = px(y);
        let h_px = px(r.h);

        match r.kind {
            RowKind::Header => {
                let hov = ctx.hover == Some(HitKind::Head(i)) && !r.cat.is_empty();
                let col = if hov { text_col } else { dim_col };
                let disp = tr_header_title(&r.title);
                let el = text.elide_right(&disp, px(ctx.lw - 32), 12.0, sc, FontRole::UiBold);
                draw_text_vcenter_clipped(
                    surf,
                    text,
                    px(16),
                    px(y + 6),
                    px(r.h - 6),
                    px(ctx.lw - 16),
                    lr_top_px,
                    lr_bot_px,
                    &el,
                    12.0,
                    sc,
                    FontRole::UiBold,
                    col,
                );
                if !r.cat.is_empty() && TABS.iter().any(|(c, _)| *c == r.cat) {
                    hits.push(HitZone {
                        rect: RectI::new(if modern { 10 } else { 0 }, y, if modern { ctx.lw - 18 } else { ctx.lw }, r.h),
                        kind: HitKind::Head(i),
                    });
                }
            }
            RowKind::Note => {
                let disp = tr_note_text(&r.title);
                let el = text.elide_right(&disp, px(ctx.lw - 32), 12.0, sc, FontRole::UiRegular);
                draw_text_vcenter_clipped(
                    surf,
                    text,
                    px(16),
                    y_px,
                    h_px,
                    px(ctx.lw - 16),
                    lr_top_px,
                    lr_bot_px,
                    &el,
                    12.0,
                    sc,
                    FontRole::UiRegular,
                    faint_col,
                );
            }
            RowKind::Search => {
                let sel = i as isize == ctx.sel;
                let hov = ctx.hover == Some(HitKind::Row(i));
                if modern {
                    let rx = 10;
                    let rw = (ctx.lw - 18).max(40);
                    let ry = y + 1;
                    let rh = (r.h - 2).max(4);
                    if sel || hov {
                        let bg = if sel { tok.accent_soft } else { tok.hover };
                        fill_rounded_rect_clipped_y(
                            surf,
                            px(rx),
                            px(ry),
                            px(rw),
                            px(rh),
                            ModernTokens::radius_px(8, px(rw), px(rh), sc),
                            lr_top_px,
                            lr_bot_px,
                            bg,
                        );
                        if sel && px(ry) >= lr_top_px && px(ry + rh) <= lr_bot_px {
                            let bar_w = px(3).max(2);
                            let bar_h = px((rh - 12).max(8));
                            fill_rounded_rect(
                                surf,
                                px(rx + 2),
                                px(ry + 6),
                                bar_w,
                                bar_h,
                                bar_w / 2,
                                tok.accent,
                            );
                        }
                    }
                    if span_inside(y + r.h / 2 - 7, 14, lr.y, lr.h) {
                        glyphs::draw_glyph(
                            surf,
                            icons,
                            GlyphKind::History,
                            30.5 * sc,
                            (y as f32 + r.h as f32 / 2.0 + 0.5) * sc,
                            14.0 * sc,
                            dim_col,
                        );
                    }
                    let el = text.elide_right(&r.title, px(ctx.lw - 70), 13.0, sc, FontRole::UiRegular);
                    draw_text_vcenter_clipped(
                        surf,
                        text,
                        px(50),
                        y_px,
                        h_px,
                        px(ctx.lw - 18),
                        lr_top_px,
                        lr_bot_px,
                        &el,
                        13.0,
                        sc,
                        FontRole::UiRegular,
                        text_col,
                    );
                    hits.push(HitZone {
                        rect: RectI::new(rx, y, rw, r.h),
                        kind: HitKind::Row(i),
                    });
                } else {
                    if sel || hov {
                        fill_rect_clipped(
                            surf,
                            0,
                            y_px,
                            px(ctx.lw),
                            h_px,
                            lr_top_px,
                            lr_bot_px,
                            if sel { pal.sel } else { pal.hover },
                        );
                    }
                    if span_inside(y + r.h / 2 - 7, 14, lr.y, lr.h) {
                        glyphs::draw_glyph(
                            surf,
                            icons,
                            GlyphKind::History,
                            28.5 * sc,
                            (y as f32 + r.h as f32 / 2.0 + 0.5) * sc,
                            14.0 * sc,
                            pal.dim,
                        );
                    }
                    let el = text.elide_right(&r.title, px(ctx.lw - 66), 13.0, sc, FontRole::UiRegular);
                    draw_text_vcenter_clipped(
                        surf,
                        text,
                        px(50),
                        y_px,
                        h_px,
                        px(ctx.lw - 16),
                        lr_top_px,
                        lr_bot_px,
                        &el,
                        13.0,
                        sc,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    hits.push(HitZone {
                        rect: RectI::new(0, y, ctx.lw, r.h),
                        kind: HitKind::Row(i),
                    });
                }
            }
            RowKind::Tiles => {
                let mut tx = 12;
                let th = ctx.metrics.tile_h - 4;
                for (j, it) in r.items.iter().enumerate() {
                    let sel = i as isize == ctx.sel && j == ctx.tile && !ctx.pane_focus;
                    let hov = ctx.hover == Some(HitKind::Tile(i, j));
                    if modern {
                        let fill = if sel {
                            tok.accent_soft
                        } else if hov {
                            tok.hover
                        } else {
                            tok.card
                        };
                        let border = if sel {
                            tok.accent
                        } else if hov {
                            tok.border_strong
                        } else {
                            tok.border
                        };
                        let tw_px = px(TILE_W);
                        let th_px = px(th);
                        let r_card = ModernTokens::radius_px(tok.r_card, tw_px, th_px, sc);
                        if y_px >= lr_top_px && y_px + th_px <= lr_bot_px {
                            fill_rounded_rect(surf, px(tx), y_px, tw_px, th_px, r_card, fill);
                            stroke_rounded_rect(
                                surf,
                                px(tx),
                                y_px,
                                tw_px,
                                th_px,
                                r_card,
                                if sel { fbw } else { bw },
                                border,
                            );
                        } else {
                            fill_rect_clipped(surf, px(tx), y_px, tw_px, th_px, lr_top_px, lr_bot_px, fill);
                        }
                    } else {
                        let fill = if sel {
                            pal.sel
                        } else if hov {
                            pal.tile_hover
                        } else {
                            pal.tile
                        };
                        fill_rect_clipped(surf, px(tx), y_px, px(TILE_W), px(th), lr_top_px, lr_bot_px, fill);
                    }
                    if y >= lr.y && y + th <= lr.y + lr.h {
                        let ix = px(tx + (TILE_W - 32) / 2);
                        let iy = px(y + 12);
                        glyphs::draw_item_icon(surf, text, icons, it, ix, iy, px(32), sc, text_col);
                        let disp_name = tr_item_display_name(it);
                        let name = text.elide_right(&disp_name, px(TILE_W - 10), 12.0, sc, FontRole::UiRegular);
                        draw_text_centered(
                            surf,
                            text,
                            px(tx + 5),
                            px(y + 52),
                            px(TILE_W - 10),
                            px(28),
                            &name,
                            12.0,
                            sc,
                            FontRole::UiRegular,
                            text_col,
                        );
                    }
                    hits.push(HitZone {
                        rect: RectI::new(tx, y, TILE_W, th),
                        kind: HitKind::Tile(i, j),
                    });
                    tx += TILE_W + 6;
                }
            }
            RowKind::Best | RowKind::Item => {
                let Some(ref it) = r.item else { continue };
                let sel = i as isize == ctx.sel;
                let hov = ctx.hover == Some(HitKind::Row(i)) || ctx.hover == Some(HitKind::Chev(i));
                let rx = if modern { 10 } else { 0 };
                let rw = if modern { (ctx.lw - 18).max(40) } else { ctx.lw };
                let ry = if modern { y + 1 } else { y };
                let rh = if modern { (r.h - 2).max(4) } else { r.h };

                if modern {
                    if sel {
                        let bg = if !ctx.pane_focus { tok.accent_soft } else { tok.hover };
                        let r_row = ModernTokens::radius_px(8, px(rw), px(rh), sc);
                        fill_rounded_rect_clipped_y(
                            surf,
                            px(rx),
                            px(ry),
                            px(rw),
                            px(rh),
                            r_row,
                            lr_top_px,
                            lr_bot_px,
                            bg,
                        );
                        if !ctx.pane_focus && px(ry) >= lr_top_px && px(ry + rh) <= lr_bot_px {
                            let bd = mix_rgb(tok.border, tok.accent, 0.42);
                            stroke_rounded_rect(surf, px(rx), px(ry), px(rw), px(rh), r_row, bw, bd);
                            let bar_w = px(3).max(2);
                            let inset = if r.kind == RowKind::Best { 10 } else { 6 };
                            let bar_h = px((rh - inset * 2).max(8));
                            fill_rounded_rect(
                                surf,
                                px(rx + 2),
                                px(ry + inset),
                                bar_w,
                                bar_h,
                                bar_w / 2,
                                tok.accent,
                            );
                        }
                    } else if hov {
                        let r_row = ModernTokens::radius_px(8, px(rw), px(rh), sc);
                        fill_rounded_rect_clipped_y(
                            surf,
                            px(rx),
                            px(ry),
                            px(rw),
                            px(rh),
                            r_row,
                            lr_top_px,
                            lr_bot_px,
                            tok.hover,
                        );
                    }
                } else if sel {
                    fill_rect_clipped(
                        surf,
                        0,
                        y_px,
                        px(ctx.lw),
                        h_px,
                        lr_top_px,
                        lr_bot_px,
                        if !ctx.pane_focus { pal.sel } else { pal.hover },
                    );
                } else if hov {
                    fill_rect_clipped(surf, 0, y_px, px(ctx.lw), h_px, lr_top_px, lr_bot_px, pal.hover);
                }

                let row_right = rx + rw;
                let chev_x = row_right - CHEV_W;
                if r.kind == RowKind::Best {
                    let ico_x = if modern { 20 } else { 16 };
                    let txt_x = if modern { 64 } else { 62 };
                    if span_inside(y + (r.h - 32) / 2, 32, lr.y, lr.h) {
                        let iy = px(y + (r.h - 32) / 2);
                        glyphs::draw_item_icon(surf, text, icons, it, px(ico_x), iy, px(32), sc, text_col);
                    }
                    let tw = (chev_x - txt_x).max(40);
                    let ny = (r.h - 40) / 2;
                    let name_role = if modern { FontRole::UiBold } else { FontRole::UiRegular };
                    let mut badge_draw: Option<(i32, i32, i32, i32, String)> = None;
                    let mut name_max_tw = tw;
                    if !it.badge.is_empty() && tw >= 120 {
                        let b_txt = it.badge.as_str();
                        let b_tw = text.measure_width(b_txt, 10.0, sc, FontRole::UiBold);
                        let b_lw = ((b_tw as f32 / sc).ceil() as i32) + 12;
                        if tw - b_lw - 8 >= 64 {
                            name_max_tw = tw - b_lw - 8;
                            badge_draw = Some((
                                chev_x - b_lw - 4,
                                y + ny + 1,
                                b_lw,
                                18,
                                b_txt.to_string(),
                            ));
                        }
                    }
                    let disp_name = tr_item_display_name(it);
                    let name_el = text.elide_right(&disp_name, px(name_max_tw), 15.0, sc, name_role);
                    draw_text_vcenter_clipped(
                        surf,
                        text,
                        px(txt_x),
                        px(y + ny),
                        px(20),
                        px(txt_x + name_max_tw),
                        lr_top_px,
                        lr_bot_px,
                        &name_el,
                        15.0,
                        sc,
                        name_role,
                        text_col,
                    );
                    if let Some((bx, by, bw_l, bh_l, ref b_lbl)) = badge_draw {
                        if span_inside(by, bh_l, lr.y, lr.h) {
                            let (bg, bd, fg) = if modern {
                                (tok.accent_soft, mix_rgb(tok.border, tok.accent, 0.55), tok.text)
                            } else {
                                (pal.pane, pal.edge, pal.text)
                            };
                            let brx = px(bx);
                            let bry = px(by);
                            let brw = px(bw_l);
                            let brh = px(bh_l);
                            let rad = ModernTokens::radius_px(tok.r_pill, brw, brh, sc);
                            if modern {
                                fill_rounded_rect(surf, brx, bry, brw, brh, rad, bg);
                                stroke_rounded_rect(surf, brx, bry, brw, brh, rad, bw, bd);
                            } else {
                                surf.fill_rect(brx, bry, brw, brh, bg);
                                surf.stroke_rect(brx, bry, brw, brh, bw, bd);
                            }
                            draw_text_centered(
                                surf,
                                text,
                                brx,
                                bry,
                                brw,
                                brh,
                                b_lbl,
                                10.0,
                                sc,
                                FontRole::UiBold,
                                fg,
                            );
                        }
                    }
                    let sub_s = tr_subtitle(it);
                    let sub_el = text.elide_right(&sub_s, px(tw), 12.0, sc, FontRole::UiRegular);
                    draw_text_vcenter_clipped(
                        surf,
                        text,
                        px(txt_x),
                        px(y + ny + 22),
                        px(16),
                        px(txt_x + tw),
                        lr_top_px,
                        lr_bot_px,
                        &sub_el,
                        12.0,
                        sc,
                        FontRole::UiRegular,
                        dim_col,
                    );
                } else {
                    let ico_x = if modern { 20 } else { 18 };
                    let txt_x = 50;
                    if span_inside(y + (r.h - 20) / 2, 20, lr.y, lr.h) {
                        let iy = px(y + (r.h - 20) / 2);
                        glyphs::draw_item_icon(surf, text, icons, it, px(ico_x), iy, px(20), sc, text_col);
                    }
                    let tw = (chev_x - txt_x).max(40);
                    let disp_name = tr_item_display_name(it);
                    let extra = tr_row_extra(it);
                    let nw = text.measure_width(&disp_name, 13.0, sc, FontRole::UiRegular);
                    if !extra.is_empty() && nw < px(tw - 60) {
                        draw_text_vcenter_clipped(
                            surf,
                            text,
                            px(txt_x),
                            y_px,
                            h_px,
                            px(txt_x + tw),
                            lr_top_px,
                            lr_bot_px,
                            &disp_name,
                            13.0,
                            sc,
                            FontRole::UiRegular,
                            text_col,
                        );
                        let rem = (px(tw) - nw - px(12)).max(10);
                        let ex_el = text.elide_right(&extra, rem, 12.0, sc, FontRole::UiRegular);
                        draw_text_vcenter_clipped(
                            surf,
                            text,
                            px(txt_x) + nw + px(10),
                            px(y + 1),
                            h_px,
                            px(txt_x + tw),
                            lr_top_px,
                            lr_bot_px,
                            &ex_el,
                            12.0,
                            sc,
                            FontRole::UiRegular,
                            faint_col,
                        );
                    } else {
                        let nm_el = text.elide_right(&disp_name, px(tw), 13.0, sc, FontRole::UiRegular);
                        draw_text_vcenter_clipped(
                            surf,
                            text,
                            px(txt_x),
                            y_px,
                            h_px,
                            px(txt_x + tw),
                            lr_top_px,
                            lr_bot_px,
                            &nm_el,
                            13.0,
                            sc,
                            FontRole::UiRegular,
                            text_col,
                        );
                    }
                }

                // Right-side `>` (or `<` in expanded Compact) chevron on selected/hovered row
                if sel || hov {
                    if ctx.hover == Some(HitKind::Chev(i)) {
                        if modern {
                            let cw = (CHEV_W - 6).max(16);
                            let ch = (rh - 6).max(16);
                            let cx = chev_x + 3;
                            let cy = ry + 3;
                            fill_rounded_rect_clipped_y(
                                surf,
                                px(cx),
                                px(cy),
                                px(cw),
                                px(ch),
                                ModernTokens::radius_px(6, px(cw), px(ch), sc),
                                lr_top_px,
                                lr_bot_px,
                                tok.card2,
                            );
                        } else {
                            fill_rect_clipped(
                                surf,
                                px(chev_x),
                                y_px,
                                px(CHEV_W),
                                h_px,
                                lr_top_px,
                                lr_bot_px,
                                pal.pane_sel,
                            );
                        }
                    }
                    if span_inside(y + r.h / 2 - 6, 12, lr.y, lr.h) {
                        let back = ctx.mode == LayoutMode::Compact && ctx.expanded && sel;
                        glyphs::draw_glyph(
                            surf,
                            icons,
                            if back {
                                GlyphKind::ChevronLeft
                            } else {
                                GlyphKind::ChevronRight
                            },
                            (chev_x as f32 + CHEV_W as f32 / 2.0 + 0.5) * sc,
                            (y as f32 + r.h as f32 / 2.0 + 0.5) * sc,
                            11.0 * sc,
                            text_col,
                        );
                    }
                }

                hits.push(HitZone {
                    rect: RectI::new(chev_x, y, CHEV_W, r.h),
                    kind: HitKind::Chev(i),
                });
                hits.push(HitZone {
                    rect: RectI::new(rx, y, (chev_x - rx).max(1), r.h),
                    kind: HitKind::Row(i),
                });
            }
        }
    }

    // Scrollbar on right edge of left column (draggable thumb + track click-jump + generous hit strip)
    if let Some(sb) = VScrollbar::compute(ctx.lw - 6, lr.y, 6, lr.h, lr.h, ctx.content_h, ctx.scroll, 24, 14) {
        let active = ctx.dragging_scrollbar || ctx.hover == Some(HitKind::Scrollbar);
        let sw = if active { px(5).max(4) } else { px(3).max(2) };
        if modern {
            let sx = px(ctx.lw - 2) - sw;
            let col = if active {
                mix_rgb(tok.border_strong, tok.text, 0.35)
            } else {
                tok.border_strong
            };
            fill_rounded_rect(surf, sx, px(sb.thumb_y), sw, px(sb.thumb_h), sw / 2, col);
        } else {
            let sx = px(ctx.lw - 1) - sw;
            let col = if active {
                mix_rgb(pal.scroll, pal.text, 0.35)
            } else {
                pal.scroll
            };
            surf.fill_rect(sx, px(sb.thumb_y), sw, px(sb.thumb_h), col);
        }
        hits.push(HitZone {
            rect: RectI::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
            kind: HitKind::Scrollbar,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_pane(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    thumbs: &mut ThumbCache,
    ctx: &RenderCtx<'_>,
    regions: &PanelRegions,
    pal: &Palette,
    tok: &ModernTokens,
    hits: &mut Vec<HitZone>,
) {
    let sc = ctx.scale;
    let px = |v: i32| ((v as f32) * sc).round() as i32;
    let modern = ctx.is_modern();
    let text_col = if modern { tok.text } else { pal.text };
    let dim_col = if modern { tok.muted } else { pal.dim };
    let faint_col = if modern { tok.muted } else { pal.faint };
    let line_col = if modern { tok.border } else { pal.line };
    let bw = (1.0 * sc).round().max(1.0) as i32;
    let fbw = (1.5 * sc).round().max(2.0) as i32;

    if !ctx.pane_shown() {
        // Compact with pane hidden: index status line at bottom of list when room allows
        if ctx.query.trim().is_empty() {
            let st = tr_index_status(ctx.status, ctx.cfg_cap_on);
            let lr = regions.list_rect;
            if !st.is_empty() && ctx.content_h + 30 <= lr.h {
                let el = text.elide_right(&st, px(ctx.lw - 32), 12.0, sc, FontRole::UiRegular);
                draw_text_vcenter(
                    surf,
                    text,
                    px(16),
                    px(lr.y + lr.h - 28),
                    px(22),
                    px(ctx.lw - 16),
                    &el,
                    12.0,
                    sc,
                    FontRole::UiRegular,
                    faint_col,
                );
            }
        }
        return;
    }

    let pr = regions.pane_rect;
    if modern {
        draw_card(surf, px(pr.x), px(pr.y), px(pr.w), px(pr.h), sc, tok);
    } else {
        surf.fill_rect(px(pr.x), px(pr.y), px(pr.w), px(pr.h), pal.pane);
    }

    // Compact expanded: top-left `<` collapse button
    if ctx.mode == LayoutMode::Compact {
        let rc = if modern {
            RectI::new(pr.x + 8, pr.y + 8, 30, 28)
        } else {
            RectI::new(pr.x + 4, pr.y + 4, 32, 28)
        };
        if ctx.hover == Some(HitKind::Collapse) {
            if modern {
                let r_btn = ModernTokens::radius_px(8, px(rc.w), px(rc.h), sc);
                fill_rounded_rect(surf, px(rc.x), px(rc.y), px(rc.w), px(rc.h), r_btn, tok.hover);
            } else {
                surf.fill_rect(px(rc.x), px(rc.y), px(rc.w), px(rc.h), pal.pane_hover);
            }
        }
        glyphs::draw_glyph(
            surf,
            icons,
            GlyphKind::ChevronLeft,
            (rc.x as f32 + rc.w as f32 / 2.0 + 0.5) * sc,
            (rc.y as f32 + rc.h as f32 / 2.0 + 0.5) * sc,
            11.0 * sc,
            text_col,
        );
        hits.push(HitZone {
            rect: rc,
            kind: HitKind::Collapse,
        });
    }

    let Some(it) = ctx.selected_item else {
        paint_home_pane(surf, text, icons, ctx, pr, pal, tok, hits);
        return;
    };

    let x0 = pr.x;
    let w = pr.w;
    let mut y = pr.y + if modern { 26 } else { 30 };
    let t = it.item_type.as_str();
    let big = 64;
    let mut drew = false;

    // 1. Thumbnail for local image file
    if t == "file" && it.kind == "picture" && !it.network && !it.path.is_empty() {
        let bw_img = (w - 80).clamp(40, 300);
        let bh_img = 170;
        if let Some(th) = thumbs.get_or_load(&it.path, px(bw_img) as u32, px(bh_img) as u32) {
            let sw = surf.width();
            let sh = surf.height();
            let tx = px(x0) + (px(w) - th.w as i32) / 2;
            let ty = px(y);
            blit_rgba_to_bgra(surf.pixels_mut(), sw, sh, tx, ty, th);
            if modern {
                surf.stroke_rect(tx, ty, th.w as i32, th.h as i32, bw, tok.border);
            }
            y += ((th.h as f32) / sc).round() as i32 + 14;
            drew = true;
        }
    }

    // 1.5. Large Visual Color Preview Square (`#HEX` / `rgb(...)` Color Swatch Inspector)
    if t == "color" {
        if let Some([r, g, b]) = it.color_rgb {
            let swatch_lpx = 76;
            let sw_px = px(swatch_lpx);
            let sx = px(x0 + (w - swatch_lpx) / 2);
            let sy = px(y);
            let col = (r, g, b);
            let rad = if modern {
                ModernTokens::radius_px(12, sw_px, sw_px, sc)
            } else {
                2
            };
            let sw_bd = if rgb_is_light(col) {
                mix_rgb(line_col, (0, 0, 0), 0.35)
            } else {
                mix_rgb(line_col, (255, 255, 255), 0.35)
            };
            if modern {
                fill_rounded_rect(surf, sx, sy, sw_px, sw_px, rad, col);
                stroke_rounded_rect(surf, sx, sy, sw_px, sw_px, rad, fbw, sw_bd);
            } else {
                surf.fill_rect(sx, sy, sw_px, sw_px, col);
                surf.stroke_rect(sx, sy, sw_px, sw_px, bw, sw_bd);
            }
            let sample_ink = theme::contrast_ink(col);
            draw_text_centered(
                surf,
                text,
                sx,
                sy,
                sw_px,
                sw_px,
                "Aa",
                22.0,
                sc,
                FontRole::UiBold,
                sample_ink,
            );
            y += swatch_lpx + 12;
            drew = true;
        }
    }

    // 1.8. Hero 4-Swatch Palette Strip for `theme` and `wallpaper` 1-line commands
    if t == "command" && it.swatch_colors.len() >= 4 {
        let cell_lpx = 42;
        let gap_lpx = 8;
        let total_lpx = cell_lpx * 4 + gap_lpx * 3;
        let card_pad = 8;
        let strip_x = x0 + (w - total_lpx - card_pad * 2) / 2;
        if modern {
            let rx = px(strip_x);
            let ry = px(y);
            let rw = px(total_lpx + card_pad * 2);
            let rh = px(cell_lpx + card_pad * 2);
            let r_c = ModernTokens::radius_px(tok.r_card, rw, rh, sc);
            fill_rounded_rect(surf, rx, ry, rw, rh, r_c, tok.card2);
            stroke_rounded_rect(surf, rx, ry, rw, rh, r_c, bw, tok.border);
        }
        let mut cx = strip_x + card_pad;
        let cy = y + card_pad;
        let c_px = px(cell_lpx);
        for &[sr, sg, sb] in &it.swatch_colors[..4] {
            let col = (sr, sg, sb);
            let rad = if modern {
                ModernTokens::radius_px(8, c_px, c_px, sc)
            } else {
                0
            };
            let bd = if rgb_is_light(col) {
                (68, 72, 82)
            } else {
                (190, 198, 212)
            };
            if modern {
                fill_rounded_rect(surf, px(cx), px(cy), c_px, c_px, rad, col);
                stroke_rounded_rect(surf, px(cx), px(cy), c_px, c_px, rad, bw, bd);
            } else {
                surf.fill_rect(px(cx), px(cy), c_px, c_px, col);
                surf.stroke_rect(px(cx), px(cy), c_px, c_px, bw, bd);
            }
            cx += cell_lpx + gap_lpx;
        }
        y += cell_lpx + card_pad * 2 + 12;
        drew = true;
    }

    // 2. Big calculator / unit-conversion result readout
    if t == "calc" {
        if !it.badge.is_empty() {
            let b_tw = text.measure_width(&it.badge, 10.5, sc, FontRole::UiBold);
            let b_w = ((b_tw as f32 / sc).ceil() as i32 + 20).min(w - 40);
            let b_h = 22;
            let bx = x0 + (w - b_w) / 2;
            let rx = px(bx);
            let ry = px(y);
            let rw = px(b_w);
            let rh = px(b_h);
            let r_p = ModernTokens::radius_px(tok.r_pill, rw, rh, sc);
            if modern {
                fill_rounded_rect(surf, rx, ry, rw, rh, r_p, tok.accent_soft);
                stroke_rounded_rect(surf, rx, ry, rw, rh, r_p, bw, mix_rgb(tok.border, tok.accent, 0.6));
            } else {
                surf.fill_rect(rx, ry, rw, rh, pal.tile);
                surf.stroke_rect(rx, ry, rw, rh, bw, pal.line);
            }
            draw_text_centered(
                surf,
                text,
                rx,
                ry,
                rw,
                rh,
                &it.badge,
                10.5,
                sc,
                FontRole::UiBold,
                if modern { tok.text } else { pal.text },
            );
            y += b_h + 10;
        }
        let calc_role = if modern { FontRole::UiBold } else { FontRole::UiRegular };
        let el = text.elide_right(&it.name, px(w - 40), 34.0, sc, calc_role);
        draw_text_centered(
            surf,
            text,
            px(x0 + 20),
            px(y),
            px(w - 40),
            px(48),
            &el,
            34.0,
            sc,
            calc_role,
            text_col,
        );
        y += 60;
        drew = true;
    }

    // 3. Centered 64px hero icon
    if !drew {
        let ix = px(x0 + (w - big) / 2);
        let iy = px(y);
        glyphs::draw_item_icon(surf, text, icons, it, ix, iy, px(big), sc, text_col);
        y += big + if modern { 14 } else { 16 };
    }

    // 4. Centered wrapped title (up to 2 lines, 19px)
    if t != "calc" {
        let title_role = if modern { FontRole::UiBold } else { FontRole::UiRegular };
        let disp_name = tr_item_display_name(it);
        let lines = wrap_lines(text, &disp_name, px(w - 60), 19.0, sc, title_role, 2);
        for ln in &lines {
            draw_text_centered(
                surf,
                text,
                px(x0 + 30),
                px(y),
                px(w - 60),
                px(26),
                ln,
                19.0,
                sc,
                title_role,
                text_col,
            );
            y += 26;
        }
    }
    y += 2;

    // 5. Type / Subtitle (13px, dim)
    let sub_s = if t != "calc" {
        tr_type_name(it)
    } else {
        i18n::tr_dyn(&it.sub).into_owned()
    };
    let sub_el = text.elide_right(&sub_s, px(w - 60), 13.0, sc, FontRole::UiRegular);
    draw_text_centered(
        surf,
        text,
        px(x0 + 30),
        px(y),
        px(w - 60),
        px(20),
        &sub_el,
        13.0,
        sc,
        FontRole::UiRegular,
        dim_col,
    );
    y += if modern { 28 } else { 32 };

    // 6. Horizontal separator
    let sep_in = if modern { 20 } else { 24 };
    surf.fill_rect(px(x0 + sep_in), px(y), px(w - sep_in * 2), 1, line_col);
    y += 10;

    // 7. File / Folder metadata table + optional content snippet
    if matches!(t, "file" | "folder") {
        let mut meta_rows: Vec<(&str, String)> = vec![(i18n::tr("Location"), short_path(&it.dir))];
        if it.mtime > 0 {
            let d = fmt_date(it.mtime);
            if !d.is_empty() {
                meta_rows.push((i18n::tr("Last modified"), d));
            }
        }
        if t == "file" {
            meta_rows.push((i18n::tr("Size"), fmt_size(it.size)));
        }
        let max_lbl_px = meta_rows
            .iter()
            .map(|(l, _)| text.measure_width(l, 12.0, sc, FontRole::UiRegular))
            .max()
            .unwrap_or(0)
            .max(px(90))
            .min(px((w - 110).max(60)));
        let lbl_end_px = px(x0 + 28) + max_lbl_px;
        let val_x_px = lbl_end_px + px(10);
        let vw_px = (px(x0 + w - 24) - val_x_px).max(px(40));
        for (lbl, val) in &meta_rows {
            draw_text_vcenter(
                surf,
                text,
                px(x0 + 28),
                px(y),
                px(22),
                lbl_end_px,
                lbl,
                12.0,
                sc,
                FontRole::UiRegular,
                dim_col,
            );
            let el = elide_middle(text, val, vw_px, 12.0, sc, FontRole::UiRegular);
            draw_text_vcenter(
                surf,
                text,
                val_x_px,
                px(y),
                px(22),
                val_x_px + vw_px,
                &el,
                12.0,
                sc,
                FontRole::UiRegular,
                text_col,
            );
            y += 22;
        }

        if t == "file" {
            if let Some(lines) = ctx.snippets.get(&it.path) {
                if !lines.is_empty() {
                    y += 6;
                    for ln in lines.iter().take(2) {
                        for part in wrap_lines(text, ln, px(w - 56), 12.0, sc, FontRole::UiRegular, 3) {
                            draw_text_vcenter(
                                surf,
                                text,
                                px(x0 + 28),
                                px(y),
                                px(17),
                                px(x0 + w - 28),
                                &part,
                                12.0,
                                sc,
                                FontRole::UiRegular,
                                dim_col,
                            );
                            y += 17;
                        }
                        y += 4;
                    }
                }
            }
        }
        y += 6;
        surf.fill_rect(px(x0 + sep_in), px(y), px(w - sep_in * 2), 1, line_col);
        y += 10;
    } else if !it.meta_rows.is_empty() {
        // 7.5. Power Command Palette metadata card (`HEX`/`RGB`/`HSL`/WCAG or Unit/Theme/Lang specs)
        let row_h = 21;
        let avail_h = (pr.y + pr.h - y - 54).max(row_h);
        let fit_rows = (avail_h / row_h).max(1) as usize;
        let max_rows = it.meta_rows.len().min(6).min(fit_rows);
        if modern {
            let card_x = x0 + 18;
            let card_w = (w - 36).max(60);
            let card_h = (max_rows as i32) * row_h + 12;
            let rx = px(card_x);
            let ry = px(y);
            let rw = px(card_w);
            let rh = px(card_h);
            let r_c = ModernTokens::radius_px(tok.r_card, rw, rh, sc);
            fill_rounded_rect(surf, rx, ry, rw, rh, r_c, tok.card2);
            stroke_rounded_rect(surf, rx, ry, rw, rh, r_c, bw, tok.border);
            y += 6;
        }
        let shown_meta: Vec<(Cow<'_, str>, Cow<'_, str>)> = it
            .meta_rows
            .iter()
            .take(max_rows)
            .map(|(l, v)| {
                let tl = i18n::tr_dyn(l);
                let tv = match v.as_str() {
                    "Volume" => Cow::Borrowed(i18n::tr("Volume (measurement)")),
                    "Power" => Cow::Borrowed(i18n::tr("Power (physics)")),
                    _ => i18n::tr_dyn(v),
                };
                (tl, tv)
            })
            .collect();
        let max_lbl_px = shown_meta
            .iter()
            .map(|(l, _)| text.measure_width(l, 12.0, sc, FontRole::UiRegular))
            .max()
            .unwrap_or(0)
            .max(px(76))
            .min(px((w - 110).max(52)));
        let lbl_end_px = px(x0 + 28) + max_lbl_px;
        let val_x_px = lbl_end_px + px(10);
        let vw_px = (px(x0 + w - 24) - val_x_px).max(px(40));
        for (lbl, val) in &shown_meta {
            draw_text_vcenter(
                surf,
                text,
                px(x0 + 28),
                px(y),
                px(row_h),
                lbl_end_px,
                lbl,
                12.0,
                sc,
                FontRole::UiRegular,
                dim_col,
            );
            let el = text.elide_right(val, vw_px, 12.0, sc, FontRole::UiBold);
            draw_text_vcenter(
                surf,
                text,
                val_x_px,
                px(y),
                px(row_h),
                val_x_px + vw_px,
                &el,
                12.0,
                sc,
                FontRole::UiBold,
                text_col,
            );
            y += row_h;
        }
        if modern {
            y += 6;
        }
        y += 10;
    }

    // 8. Action buttons (`Open`, `Run as administrator`, `Open file location`, `Copy path`, `Pin to Start`, ...)
    if modern {
        let btn_x = x0 + 18;
        let btn_w = (w - 36).max(60);
        let primary_h = if ctx.mode == LayoutMode::Full { 36 } else { 32 };
        let secondary_h = if ctx.mode == LayoutMode::Full { 32 } else { 28 };
        let btn_gap = if ctx.mode == LayoutMode::Full { 6 } else { 5 };

        for (i, act) in ctx.actions.iter().enumerate() {
            let is_primary = i == 0;
            let bh = if is_primary { primary_h } else { secondary_h };
            if y + bh > pr.y + pr.h - 10 {
                break;
            }
            let rc = RectI::new(btn_x, y, btn_w, bh);
            let sel = ctx.pane_focus && i == ctx.act_sel;
            let hov = ctx.hover == Some(HitKind::Act(i));
            let rx = px(rc.x);
            let ry = px(rc.y);
            let rw = px(rc.w);
            let rh = px(rc.h);
            let r_pill = ModernTokens::radius_px(tok.r_pill, rw, rh, sc);

            if is_primary {
                let fill = if hov || sel {
                    mix_rgb(tok.accent, (255, 255, 255), if tok.is_light { 0.12 } else { 0.14 })
                } else {
                    tok.accent
                };
                fill_rounded_rect(surf, rx, ry, rw, rh, r_pill, fill);
                if sel {
                    stroke_rounded_rect(surf, rx, ry, rw, rh, r_pill, fbw, tok.accent_ink);
                }
                let disp_act = tr_action_label(&act.label);
                let el = text.elide_right(&disp_act, px(btn_w - 56), 13.0, sc, FontRole::UiBold);
                let tw = text.measure_width(&el, 13.0, sc, FontRole::UiBold);
                let icon_px = px(15);
                let gap_px = px(8);
                let total_px = icon_px + gap_px + tw;
                let start_x = rx + ((rw - total_px) / 2).max(px(16));
                glyphs::draw_glyph(
                    surf,
                    icons,
                    act.glyph,
                    start_x as f32 + icon_px as f32 / 2.0,
                    (y as f32 + bh as f32 / 2.0 + 0.5) * sc,
                    15.0 * sc,
                    tok.accent_ink,
                );
                draw_text_vcenter(
                    surf,
                    text,
                    start_x + icon_px + gap_px,
                    ry,
                    rh,
                    rx + rw - px(14),
                    &el,
                    13.0,
                    sc,
                    FontRole::UiBold,
                    tok.accent_ink,
                );
            } else {
                let (fill, border, b_thick) = if sel {
                    (tok.accent_soft, tok.accent, fbw)
                } else if hov {
                    (tok.hover, tok.border_strong, bw)
                } else {
                    (tok.card2, tok.border, bw)
                };
                fill_rounded_rect(surf, rx, ry, rw, rh, r_pill, fill);
                stroke_rounded_rect(surf, rx, ry, rw, rh, r_pill, b_thick, border);
                glyphs::draw_glyph(
                    surf,
                    icons,
                    act.glyph,
                    (btn_x as f32 + 22.0) * sc,
                    (y as f32 + bh as f32 / 2.0 + 0.5) * sc,
                    14.5 * sc,
                    tok.text,
                );
                let disp_act = tr_action_label(&act.label);
                let el = text.elide_right(&disp_act, px(btn_w - 58), 13.0, sc, FontRole::UiRegular);
                draw_text_vcenter(
                    surf,
                    text,
                    px(btn_x + 42),
                    ry,
                    rh,
                    rx + rw - px(14),
                    &el,
                    13.0,
                    sc,
                    FontRole::UiRegular,
                    tok.text,
                );
            }
            hits.push(HitZone {
                rect: rc,
                kind: HitKind::Act(i),
            });
            y += bh + btn_gap;
        }
        return;
    }

    let act_h = ctx.metrics.act_h;
    for (i, act) in ctx.actions.iter().enumerate() {
        if y + act_h > pr.y + pr.h - 2 {
            break;
        }
        let rc = RectI::new(x0 + 12, y, w - 24, act_h);
        let sel = ctx.pane_focus && i == ctx.act_sel;
        let hov = ctx.hover == Some(HitKind::Act(i));
        if sel {
            surf.fill_rect(px(rc.x), px(rc.y), px(rc.w), px(rc.h), pal.pane_sel);
        } else if hov {
            surf.fill_rect(px(rc.x), px(rc.y), px(rc.w), px(rc.h), pal.pane_hover);
        }
        glyphs::draw_glyph(
            surf,
            icons,
            act.glyph,
            (x0 as f32 + 36.5) * sc,
            (y as f32 + act_h as f32 / 2.0 + 0.5) * sc,
            15.0 * sc,
            pal.text,
        );
        let disp_act = tr_action_label(&act.label);
        let el = text.elide_right(&disp_act, px(w - 84), 13.0, sc, FontRole::UiRegular);
        draw_text_vcenter(
            surf,
            text,
            px(x0 + 60),
            px(y),
            px(act_h),
            px(x0 + w - 24),
            &el,
            13.0,
            sc,
            FontRole::UiRegular,
            pal.text,
        );
        hits.push(HitZone {
            rect: rc,
            kind: HitKind::Act(i),
        });
        y += act_h;
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_home_pane(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    ctx: &RenderCtx<'_>,
    pr: RectI,
    pal: &Palette,
    tok: &ModernTokens,
    hits: &mut Vec<HitZone>,
) {
    let sc = ctx.scale;
    let px = |v: i32| ((v as f32) * sc).round() as i32;
    let modern = ctx.is_modern();
    let text_col = if modern { tok.text } else { pal.text };
    let dim_col = if modern { tok.muted } else { pal.dim };
    let faint_col = if modern { tok.muted } else { pal.faint };
    let x0 = pr.x;
    let w = pr.w;
    let mut y = pr.y + if modern { 10 } else { 6 };

    let searches: &[String] = if ctx.query.trim().is_empty() {
        ctx.home.map(|h| h.searches.as_slice()).unwrap_or(&[])
    } else {
        &[]
    };
    if !searches.is_empty() {
        draw_text_vcenter(
            surf,
            text,
            px(x0 + 20),
            px(y + 6),
            px(ctx.metrics.head_h - 6),
            px(x0 + w - 20),
            i18n::tr("Recent searches"),
            12.0,
            sc,
            FontRole::UiBold,
            dim_col,
        );
        y += ctx.metrics.head_h;
        for (i, s) in searches.iter().enumerate() {
            let rc = RectI::new(x0 + 10, y, w - 20, ctx.metrics.row_h);
            if ctx.hover == Some(HitKind::Recent(i)) {
                if modern {
                    let rh = (rc.h - 2).max(4);
                    let r_row = ModernTokens::radius_px(8, px(rc.w), px(rh), sc);
                    fill_rounded_rect(surf, px(rc.x), px(rc.y + 1), px(rc.w), px(rh), r_row, tok.hover);
                } else {
                    surf.fill_rect(px(x0 + 8), px(y), px(w - 16), px(ctx.metrics.row_h), pal.pane_hover);
                }
            }
            glyphs::draw_glyph(
                surf,
                icons,
                GlyphKind::History,
                (x0 as f32 + 30.5) * sc,
                (y as f32 + ctx.metrics.row_h as f32 / 2.0 + 0.5) * sc,
                14.0 * sc,
                dim_col,
            );
            let el = text.elide_right(s, px(w - 76), 13.0, sc, FontRole::UiRegular);
            draw_text_vcenter(
                surf,
                text,
                px(x0 + 52),
                px(y),
                px(ctx.metrics.row_h),
                px(x0 + w - 24),
                &el,
                13.0,
                sc,
                FontRole::UiRegular,
                text_col,
            );
            hits.push(HitZone {
                rect: if modern { rc } else { RectI::new(x0 + 8, y, w - 16, ctx.metrics.row_h) },
                kind: HitKind::Recent(i),
            });
            y += ctx.metrics.row_h;
        }
    }

    let st = tr_index_status(ctx.status, ctx.cfg_cap_on);
    if !st.is_empty() {
        let el = text.elide_right(&st, px(w - 40), 12.0, sc, FontRole::UiRegular);
        draw_text_vcenter(
            surf,
            text,
            px(x0 + 20),
            px(pr.y + pr.h - 30),
            px(22),
            px(x0 + w - 20),
            &el,
            12.0,
            sc,
            FontRole::UiRegular,
            faint_col,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    ctx: &RenderCtx<'_>,
    regions: &PanelRegions,
    pal: &Palette,
    tok: &ModernTokens,
    hits: &mut Vec<HitZone>,
) {
    let sc = ctx.scale;
    let px = |v: i32| ((v as f32) * sc).round() as i32;
    let modern = ctx.is_modern();
    let br = regions.box_rect;

    let (box_text, box_hint, box_glyph, sel_bg, sel_ink, caret_col) = if modern {
        let bx = px(br.x);
        let by = px(br.y);
        let bw = px(br.w);
        let bh = px(br.h);
        let r_inp = ModernTokens::radius_px(tok.r_input, bw, bh, sc);
        fill_rounded_rect(surf, bx, by, bw, bh, r_inp, tok.card);
        if !ctx.pane_focus {
            let fbw = (1.5 * sc).round().max(2.0) as i32;
            stroke_rounded_rect(surf, bx, by, bw, bh, r_inp, fbw, tok.accent);
        } else {
            let ubw = (1.0 * sc).round().max(1.0) as i32;
            stroke_rounded_rect(surf, bx, by, bw, bh, r_inp, ubw, tok.border_strong);
        }
        (
            tok.text,
            tok.muted,
            if !ctx.pane_focus { tok.accent } else { tok.muted },
            tok.accent,
            tok.accent_ink,
            tok.accent,
        )
    } else {
        let bx = px(br.x);
        let by = px(br.y);
        let bw = px(br.w);
        let bh = px(br.h);
        surf.fill_rect(bx, by, bw, bh, pal.box_bg);
        if !ctx.pane_focus {
            let fbw = (1.5 * sc).round().max(2.0) as i32;
            surf.stroke_rect(bx, by, bw, bh, fbw, pal.box_focus);
        } else {
            let ubw = (1.0 * sc).round().max(1.0) as i32;
            surf.stroke_rect(bx, by, bw, bh, ubw, pal.line);
        }
        (
            pal.box_text,
            pal.box_hint,
            pal.box_glyph,
            pal.box_focus,
            pal.accent_text,
            pal.box_text,
        )
    };

    let glyph_cx = if modern {
        (br.x as f32 + 21.0) * sc
    } else {
        22.5 * sc
    };
    let glyph_cy = (br.y as f32 + br.h as f32 / 2.0) * sc;
    glyphs::draw_glyph(
        surf,
        icons,
        GlyphKind::Search,
        glyph_cx,
        glyph_cy,
        if modern { 15.5 * sc } else { 16.0 * sc },
        box_glyph,
    );

    let tx_px = px(regions.box_text_x);
    let tw_px = px(regions.box_text_w);
    let by_px = px(br.y);
    let bh_px = px(br.h);
    let cw = if modern {
        (1.5 * sc).round().max(2.0) as i32
    } else {
        px(1).max(1)
    };
    let placeholder_gap = (2.5 * sc).round().max(3.0) as i32;

    let caret_x_px = if ctx.query.is_empty() {
        let ph_x = tx_px + cw + placeholder_gap;
        let ph_w = (tw_px - cw - placeholder_gap).max(0);
        draw_text_vcenter(
            surf,
            text,
            ph_x,
            by_px,
            bh_px,
            ph_x + ph_w,
            i18n::tr("Type here to search"),
            15.0,
            sc,
            FontRole::UiRegular,
            box_hint,
        );
        tx_px
    } else {
        let full_px = text.measure_width(ctx.query, 15.0, sc, FontRole::UiRegular);
        let cur_prefix = slice_chars(ctx.query, 0, ctx.cur);
        let cur_px = text.measure_width(&cur_prefix, 15.0, sc, FontRole::UiRegular);
        let off_px = if full_px > tw_px {
            (cur_px - tw_px + px(4)).max(0)
        } else {
            0
        };

        if let Some(anc) = ctx.anchor {
            if anc != ctx.cur {
                let (a, b) = if anc < ctx.cur { (anc, ctx.cur) } else { (ctx.cur, anc) };
                let a_px = text.measure_width(&slice_chars(ctx.query, 0, a), 15.0, sc, FontRole::UiRegular);
                let b_px = text.measure_width(&slice_chars(ctx.query, 0, b), 15.0, sc, FontRole::UiRegular);
                let sx0 = (tx_px + a_px - off_px).max(tx_px);
                let sx1 = (tx_px + b_px - off_px).min(tx_px + tw_px);
                if sx1 > sx0 {
                    if modern {
                        let sh = px((br.h - 16).max(12));
                        let r_sel = ModernTokens::radius_px(4, sx1 - sx0, sh, sc);
                        fill_rounded_rect(surf, sx0, px(br.y + 8), sx1 - sx0, sh, r_sel, sel_bg);
                    } else {
                        surf.fill_rect(sx0, px(br.y + 10), sx1 - sx0, px(br.h - 20), sel_bg);
                    }
                }
                // Draw unselected parts in box_text and selected slice in sel_ink
                draw_text_vcenter_xclip(
                    surf,
                    text,
                    tx_px - off_px,
                    by_px,
                    bh_px,
                    tx_px,
                    tx_px + tw_px,
                    ctx.query,
                    15.0,
                    sc,
                    FontRole::UiRegular,
                    box_text,
                );
                if sx1 > sx0 {
                    draw_text_vcenter_xclip(
                        surf,
                        text,
                        tx_px - off_px,
                        by_px,
                        bh_px,
                        sx0,
                        sx1,
                        ctx.query,
                        15.0,
                        sc,
                        FontRole::UiRegular,
                        sel_ink,
                    );
                }
            } else {
                draw_text_vcenter_xclip(
                    surf,
                    text,
                    tx_px - off_px,
                    by_px,
                    bh_px,
                    tx_px,
                    tx_px + tw_px,
                    ctx.query,
                    15.0,
                    sc,
                    FontRole::UiRegular,
                    box_text,
                );
            }
        } else {
            draw_text_vcenter_xclip(
                surf,
                text,
                tx_px - off_px,
                by_px,
                bh_px,
                tx_px,
                tx_px + tw_px,
                ctx.query,
                15.0,
                sc,
                FontRole::UiRegular,
                box_text,
            );
        }
        (tx_px + cur_px - off_px).clamp(tx_px, tx_px + tw_px)
    };

    if ctx.blink && !ctx.pane_focus {
        let by = text.optical_baseline_y(by_px, bh_px, 15.0, sc, FontRole::UiRegular);
        let cap_h = text.cap_height_phys(15.0, sc, FontRole::UiRegular);
        let (cy, ch) = nfua_common_rs::text::caret_rect(by, cap_h);
        if modern {
            fill_rounded_rect(surf, caret_x_px, cy, cw, ch, cw / 2, caret_col);
        } else {
            surf.fill_rect(caret_x_px, cy, cw, ch, caret_col);
        }
    }

    hits.push(HitZone {
        rect: br,
        kind: HitKind::Box,
    });
}

/// Hit-test a logical x coordinate inside the search box to find the nearest character index.
#[allow(clippy::too_many_arguments)]
pub fn box_char_index_at(
    text: &mut TextEngine,
    query: &str,
    cur: usize,
    w: i32,
    scale: f32,
    logical_x: i32,
    mode: LayoutMode,
    ui_style: UiStyle,
) -> usize {
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let (tx_log, tw_log) = if ui_style.is_modern() {
        let pad_x = if mode == LayoutMode::Full { 14 } else { 12 };
        let card_w = (w - pad_x * 2).max(40);
        (pad_x + 40, (card_w - 40 - 14).max(40))
    } else {
        (46, (w - 46 - 14).max(40))
    };
    let tw_px = px(tw_log);
    let full_px = text.measure_width(query, 15.0, scale, FontRole::UiRegular);
    let cur_px = text.measure_width(&slice_chars(query, 0, cur), 15.0, scale, FontRole::UiRegular);
    let off_px = if full_px > tw_px {
        (cur_px - tw_px + px(4)).max(0)
    } else {
        0
    };
    let target = px(logical_x - tx_log) + off_px;
    let len = query.chars().count();
    let mut best = 0usize;
    let mut best_d = i32::MAX;
    for i in 0..=len {
        let w_i = text.measure_width(&slice_chars(query, 0, i), 15.0, scale, FontRole::UiRegular);
        let d = (w_i - target).abs();
        if d < best_d {
            best_d = d;
            best = i;
        }
    }
    best
}

pub fn slice_chars(s: &str, start: usize, end: usize) -> String {
    s.chars().skip(start).take(end.saturating_sub(start)).collect()
}

/// Snapshot of state needed to render the seamless inline taskbar search pill overlay.
pub struct PillRenderCtx<'a> {
    pub scale: f32,
    pub query: &'a str,
    pub cur: usize,
    pub anchor: Option<usize>,
    pub blink: bool,
    pub pane_focus: bool,
    pub light_override: Option<bool>,
    pub ui_style: UiStyle,
    pub theme: &'a ThemeSnapshot,
    pub taskbar_bg_override: Option<(u8, u8, u8)>,
    pub placeholder: &'a str,
    pub custom_colors: Option<&'a Map<String, Value>>,
}

const PILL_FONT_LPX: f32 = 12.0;

fn pill_text_span_px(pill_phys_w: i32, scale: f32, modern: bool) -> (i32, i32) {
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let text_x = px(if modern { 32 } else { 34 });
    let right_pad = px(if modern { 14 } else { 10 });
    let text_w = (pill_phys_w - text_x - right_pad).max(px(20));
    (text_x, text_w)
}

/// Render the seamless inline active taskbar search pill directly into its exact-sized overlay surface.
pub fn render_pill_overlay(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    ctx: &PillRenderCtx<'_>,
) {
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    if pw <= 0 || ph <= 0 {
        return;
    }
    let sc = ctx.scale;
    let px = |v: i32| ((v as f32) * sc).round() as i32;
    let modern = ctx.ui_style.is_modern();
    let light = ctx
        .light_override
        .unwrap_or(ctx.theme.shell_mode == ThemeMode::Light);

    // Match taskbar bar_bg behind the rounded pill corners so the overlay blends seamlessly.
    let default_bar_bg = match (modern, light) {
        (false, false) => (0x10, 0x10, 0x10),
        (false, true) => (0xee, 0xee, 0xee),
        (true, false) => (0x1c, 0x1c, 0x1c),
        (true, true) => (0xee, 0xee, 0xee),
    };
    let bar_bg = ctx.taskbar_bg_override.unwrap_or(default_bar_bg);
    surf.clear(bar_bg);

    let (pill_bg, pill_text, pill_hint, inactive_border) = if let Some(overrides) = ctx.custom_colors {
        if modern && !overrides.is_empty() {
            let mtok = resolve_modern_tokens(light, &ctx.theme.accent, Some(overrides));
            (mtok.card, mtok.text, mtok.muted, mtok.border_strong)
        } else if light {
            (
                (0xff, 0xff, 0xff),
                (0x10, 0x14, 0x1e),
                (0x66, 0x6e, 0x7c),
                (0xc3, 0xca, 0xd8),
            )
        } else {
            (
                (0x23, 0x27, 0x33),
                (0xff, 0xff, 0xff),
                (0x9b, 0xa3, 0xb4),
                (0x4a, 0x57, 0x72),
            )
        }
    } else if light {
        (
            (0xff, 0xff, 0xff),
            (0x10, 0x14, 0x1e),
            (0x66, 0x6e, 0x7c),
            (0xc3, 0xca, 0xd8),
        )
    } else {
        (
            (0x23, 0x27, 0x33),
            (0xff, 0xff, 0xff),
            (0x9b, 0xa3, 0xb4),
            (0x4a, 0x57, 0x72),
        )
    };

    let raw_acc = theme::hex_to_rgb(&ctx.theme.accent)
        .unwrap_or(if light { (0, 103, 192) } else { (0x4c, 0xc2, 0xff) });
    let mut focus_acc = theme::ensure_visible_on_bg(raw_acc, pill_bg, 3.5);
    if theme::contrast_ratio_rgb(focus_acc, bar_bg) < 3.0 {
        focus_acc = theme::ensure_visible_on_bg(focus_acc, bar_bg, 3.0);
    }
    let sel_bg = focus_acc;
    let sel_ink = theme::contrast_ink(sel_bg);
    let caret_col = if modern {
        theme::ensure_visible_on_bg(focus_acc, pill_bg, 3.5)
    } else {
        pill_text
    };
    let border_col = if !ctx.pane_focus {
        focus_acc
    } else {
        inactive_border
    };
    let glyph_col = if !ctx.pane_focus {
        theme::ensure_visible_on_bg(focus_acc, pill_bg, 3.5)
    } else {
        pill_hint
    };

    let bw = if !ctx.pane_focus {
        (1.5 * sc).round().max(2.0) as i32
    } else {
        (1.0 * sc).round().max(1.0) as i32
    };
    if modern {
        let r_pill = (ph / 2).max(1);
        fill_rounded_rect(surf, 0, 0, pw, ph, r_pill, pill_bg);
        stroke_rounded_rect(surf, 0, 0, pw, ph, r_pill, bw, border_col);
    } else {
        surf.fill_rect(0, 0, pw, ph, pill_bg);
        surf.stroke_rect(0, 0, pw, ph, bw, border_col);
    }

    let glyph_cx = (if modern { 16.0 } else { 18.0 }) * sc;
    let glyph_cy = ph as f32 * 0.5;
    glyphs::draw_glyph(
        surf,
        icons,
        GlyphKind::Search,
        glyph_cx,
        glyph_cy,
        14.5 * sc,
        glyph_col,
    );

    let (tx_px, tw_px) = pill_text_span_px(pw, sc, modern);
    let placeholder: Cow<'_, str> = if ctx.placeholder.is_empty() {
        Cow::Borrowed(i18n::tr("Type here to search"))
    } else {
        i18n::tr_dyn(ctx.placeholder)
    };

    let cw = if modern {
        (1.5 * sc).round().max(2.0) as i32
    } else {
        px(1).max(1)
    };
    let placeholder_gap = (2.5 * sc).round().max(3.0) as i32;

    let caret_x_px = if ctx.query.is_empty() {
        let ph_x = tx_px + cw + placeholder_gap;
        let ph_w = (tw_px - cw - placeholder_gap).max(0);
        draw_text_vcenter(
            surf,
            text,
            ph_x,
            0,
            ph,
            ph_x + ph_w,
            &placeholder,
            PILL_FONT_LPX,
            sc,
            FontRole::UiRegular,
            pill_hint,
        );
        tx_px
    } else {
        let full_px = text.measure_width(ctx.query, PILL_FONT_LPX, sc, FontRole::UiRegular);
        let cur_prefix = slice_chars(ctx.query, 0, ctx.cur);
        let cur_px = text.measure_width(&cur_prefix, PILL_FONT_LPX, sc, FontRole::UiRegular);
        let off_px = if full_px > tw_px {
            (cur_px - tw_px + px(4)).max(0)
        } else {
            0
        };

        if let Some(anc) = ctx.anchor {
            if anc != ctx.cur {
                let (a, b) = if anc < ctx.cur { (anc, ctx.cur) } else { (ctx.cur, anc) };
                let a_px = text.measure_width(
                    &slice_chars(ctx.query, 0, a),
                    PILL_FONT_LPX,
                    sc,
                    FontRole::UiRegular,
                );
                let b_px = text.measure_width(
                    &slice_chars(ctx.query, 0, b),
                    PILL_FONT_LPX,
                    sc,
                    FontRole::UiRegular,
                );
                let sx0 = (tx_px + a_px - off_px).max(tx_px);
                let sx1 = (tx_px + b_px - off_px).min(tx_px + tw_px);
                if sx1 > sx0 {
                    let sh = clamp_len(ph - px(10), px(12), ph - 4);
                    let sy = (ph - sh) / 2;
                    if modern {
                        let r_sel = ModernTokens::radius_px(4, sx1 - sx0, sh, sc);
                        fill_rounded_rect(surf, sx0, sy, sx1 - sx0, sh, r_sel, sel_bg);
                    } else {
                        surf.fill_rect(sx0, sy, sx1 - sx0, sh, sel_bg);
                    }
                }
                draw_text_vcenter_xclip(
                    surf,
                    text,
                    tx_px - off_px,
                    0,
                    ph,
                    tx_px,
                    tx_px + tw_px,
                    ctx.query,
                    PILL_FONT_LPX,
                    sc,
                    FontRole::UiRegular,
                    pill_text,
                );
                if sx1 > sx0 {
                    draw_text_vcenter_xclip(
                        surf,
                        text,
                        tx_px - off_px,
                        0,
                        ph,
                        sx0,
                        sx1,
                        ctx.query,
                        PILL_FONT_LPX,
                        sc,
                        FontRole::UiRegular,
                        sel_ink,
                    );
                }
            } else {
                draw_text_vcenter_xclip(
                    surf,
                    text,
                    tx_px - off_px,
                    0,
                    ph,
                    tx_px,
                    tx_px + tw_px,
                    ctx.query,
                    PILL_FONT_LPX,
                    sc,
                    FontRole::UiRegular,
                    pill_text,
                );
            }
        } else {
            draw_text_vcenter_xclip(
                surf,
                text,
                tx_px - off_px,
                0,
                ph,
                tx_px,
                tx_px + tw_px,
                ctx.query,
                PILL_FONT_LPX,
                sc,
                FontRole::UiRegular,
                pill_text,
            );
        }
        (tx_px + cur_px - off_px).clamp(tx_px, tx_px + tw_px)
    };

    if ctx.blink && !ctx.pane_focus {
        let by = text.optical_baseline_y(0, ph, PILL_FONT_LPX, sc, FontRole::UiRegular);
        let cap_h = text.cap_height_phys(PILL_FONT_LPX, sc, FontRole::UiRegular);
        let (cy, ch) = nfua_common_rs::text::caret_rect(by, cap_h);
        if modern {
            fill_rounded_rect(surf, caret_x_px, cy, cw, ch, cw / 2, caret_col);
        } else {
            surf.fill_rect(caret_x_px, cy, cw, ch, caret_col);
        }
    }
}

/// Hit-test a pill-local physical X coordinate to find the nearest character index in the query.
pub fn pill_char_index_at(
    text: &mut TextEngine,
    query: &str,
    cur: usize,
    pill_phys_w: i32,
    scale: f32,
    pill_phys_x: i32,
    ui_style: UiStyle,
) -> usize {
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let (tx_px, tw_px) = pill_text_span_px(pill_phys_w, scale, ui_style.is_modern());
    let full_px = text.measure_width(query, PILL_FONT_LPX, scale, FontRole::UiRegular);
    let cur_px =
        text.measure_width(&slice_chars(query, 0, cur), PILL_FONT_LPX, scale, FontRole::UiRegular);
    let off_px = if full_px > tw_px {
        (cur_px - tw_px + px(4)).max(0)
    } else {
        0
    };
    let target = (pill_phys_x - tx_px) + off_px;
    let len = query.chars().count();
    let mut best = 0usize;
    let mut best_d = i32::MAX;
    for i in 0..=len {
        let w_i = text.measure_width(
            &slice_chars(query, 0, i),
            PILL_FONT_LPX,
            scale,
            FontRole::UiRegular,
        );
        let d = (w_i - target).abs();
        if d < best_d {
            best_d = d;
            best = i;
        }
    }
    best
}

/// True when the vertical span `[y, y + h)` lies fully inside the list band `[lr_y, lr_y + lr_h)`.
/// Icons and chevrons use their OWN span (not the whole row's), so a row that is half scrolled
/// out keeps its icon as long as its name text is still drawn.
fn span_inside(y: i32, h: i32, lr_y: i32, lr_h: i32) -> bool {
    y >= lr_y && y + h <= lr_y + lr_h
}

#[allow(clippy::too_many_arguments)]
fn fill_rounded_rect_clipped_y(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    clip_y0: i32,
    clip_y1: i32,
    rgb: (u8, u8, u8),
) {
    if y >= clip_y0 && y + h <= clip_y1 {
        fill_rounded_rect(surf, x, y, w, h, radius, rgb);
    } else {
        fill_rect_clipped(surf, x, y, w, h, clip_y0, clip_y1, rgb);
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_rect_clipped(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    clip_y0: i32,
    clip_y1: i32,
    rgb: (u8, u8, u8),
) {
    let y0 = y.max(clip_y0);
    let y1 = (y + h).min(clip_y1);
    if y1 > y0 {
        surf.fill_rect(x, y0, w, y1 - y0, rgb);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_centered(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: (u8, u8, u8),
) {
    if s.is_empty() {
        return;
    }
    let tw = text.measure_width(s, logical_px, scale, role);
    let ox = x + (w - tw) / 2;
    let by = text.optical_baseline_y(y, h, logical_px, scale, role);
    surf.draw_text(text, ox, by, x + w, s, logical_px, scale, role, rgb);
}

#[allow(clippy::too_many_arguments)]
fn draw_text_vcenter(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    h: i32,
    clip_max_x: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: (u8, u8, u8),
) {
    if s.is_empty() {
        return;
    }
    let by = text.optical_baseline_y(y, h, logical_px, scale, role);
    surf.draw_text(text, x, by, clip_max_x, s, logical_px, scale, role, rgb);
}

#[allow(clippy::too_many_arguments)]
fn draw_text_vcenter_clipped(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    h: i32,
    clip_max_x: i32,
    clip_y0: i32,
    clip_y1: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: (u8, u8, u8),
) {
    if s.is_empty() || y + h <= clip_y0 || y >= clip_y1 {
        return;
    }
    if y >= clip_y0 && y + h <= clip_y1 {
        draw_text_vcenter(surf, text, x, y, h, clip_max_x, s, logical_px, scale, role, rgb);
        return;
    }
    // Partial vertical clip at scroll boundary: draw only if baseline falls well inside
    let (asc, _, _) = text.line_metrics(logical_px, scale, role);
    let by = text.optical_baseline_y(y, h, logical_px, scale, role);
    if by - asc >= clip_y0 && by <= clip_y1 {
        surf.draw_text(text, x, by, clip_max_x, s, logical_px, scale, role, rgb);
    }
}

/// Draw horizontally clipped text within `[clip_x0, clip_x1)` (for scrolled search input & selection).
#[allow(clippy::too_many_arguments)]
fn draw_text_vcenter_xclip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    origin_x: i32,
    y: i32,
    h: i32,
    clip_x0: i32,
    clip_x1: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: (u8, u8, u8),
) {
    if s.is_empty() || clip_x1 <= clip_x0 || h <= 0 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let min_x = clip_x0.max(0);
    let max_x = clip_x1.min(bw);
    let min_y = y.max(0);
    let max_y = (y + h).min(bh);
    if min_x >= max_x || min_y >= max_y {
        return;
    }

    let cw = (max_x - min_x) as u32;
    let ch = (max_y - min_y) as u32;
    let stride = surf.width() as usize;
    let mut scratch = vec![0u8; (cw as usize) * (ch as usize) * 4];
    {
        let src = surf.pixels();
        for row in 0..ch as usize {
            let sy = min_y as usize + row;
            let s_off = (sy * stride + min_x as usize) * 4;
            let d_off = row * (cw as usize) * 4;
            let n = (cw as usize) * 4;
            scratch[d_off..d_off + n].copy_from_slice(&src[s_off..s_off + n]);
        }
    }

    let local_baseline = text.optical_baseline_y(y - min_y, h, logical_px, scale, role);
    text.draw_line_bgra(
        &mut scratch,
        cw,
        ch,
        origin_x - min_x,
        local_baseline,
        cw as i32,
        s,
        logical_px,
        scale,
        role,
        rgb,
    );

    let dst = surf.pixels_mut();
    for row in 0..ch as usize {
        let dy = min_y as usize + row;
        let d_off = (dy * stride + min_x as usize) * 4;
        let s_off = row * (cw as usize) * 4;
        let n = (cw as usize) * 4;
        dst[d_off..d_off + n].copy_from_slice(&scratch[s_off..s_off + n]);
    }
}

/// Word-wrap `s` into at most `max_lines` lines fitting `max_phys_w`, eliding the last line if cut.
fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_phys_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    max_lines: usize,
) -> Vec<String> {
    if s.is_empty() || max_lines == 0 || max_phys_w <= 10 {
        return Vec::new();
    }
    if text.measure_width(s, logical_px, scale, role) <= max_phys_w {
        return vec![s.to_string()];
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if text.measure_width(&cand, logical_px, scale, role) <= max_phys_w {
            cur = cand;
        } else if !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
            if lines.len() >= max_lines {
                let last = lines.pop().unwrap();
                let merged = format!("{last} {word}");
                lines.push(text.elide_right(&merged, max_phys_w, logical_px, scale, role));
                return lines;
            }
            cur = word.to_string();
        } else {
            lines.push(text.elide_right(word, max_phys_w, logical_px, scale, role));
            if lines.len() >= max_lines {
                return lines;
            }
        }
    }
    if !cur.is_empty() && lines.len() < max_lines {
        if text.measure_width(&cur, logical_px, scale, role) > max_phys_w {
            lines.push(text.elide_right(&cur, max_phys_w, logical_px, scale, role));
        } else {
            lines.push(cur);
        }
    }
    lines
}

/// Middle-elide a path string (`~/Projects/.../file.rs`) so both start and end remain visible.
fn elide_middle(
    text: &mut TextEngine,
    s: &str,
    max_phys_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> String {
    if text.measure_width(s, logical_px, scale, role) <= max_phys_w {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 4 {
        return text.elide_right(s, max_phys_w, logical_px, scale, role);
    }
    let mut lo = 1usize;
    let mut hi = chars.len() / 2;
    let mut best = "…".to_string();
    while lo <= hi {
        let mid = (lo + hi) / 2;
        let left: String = chars[..mid].iter().collect();
        let right: String = chars[chars.len() - mid..].iter().collect();
        let cand = format!("{left}…{right}");
        if text.measure_width(&cand, logical_px, scale, role) <= max_phys_w {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{COMPACT_METRICS, FULL_METRICS};

    #[test]
    fn test_span_inside_keeps_icon_of_partly_scrolled_row() {
        // List band 46..602; a 62 px Best row scrolled so it starts 44 px above the band:
        // the whole row is out of the band, but its centered 32 px icon (y+15..y+47) is not.
        let (lr_y, lr_h) = (46, 556);
        let row_y = 46 - 14;
        let row_h = 62;
        assert!(!span_inside(row_y, row_h, lr_y, lr_h), "row itself is clipped");
        assert!(span_inside(row_y + (row_h - 32) / 2, 32, lr_y, lr_h), "icon still fits");
        // Icon half out of the band stays hidden (no bleed over the tab strip)
        assert!(!span_inside(lr_y - 10, 32, lr_y, lr_h));
        // Bottom edge
        assert!(span_inside(lr_y + lr_h - 20, 20, lr_y, lr_h));
        assert!(!span_inside(lr_y + lr_h - 19, 20, lr_y, lr_h));
    }

    #[test]
    fn test_panel_regions_classic_and_modern() {
        // Classic Full (bottom search bar): exact 1:1 classic geometry
        let cl = compute_panel_regions(790, 646, 371, LayoutMode::Full, FULL_METRICS, false, true, UiStyle::Classic);
        assert_eq!(cl.tabs_y, 0);
        assert_eq!(cl.tab_h, 46);
        assert_eq!((cl.box_rect.x, cl.box_rect.y, cl.box_rect.w, cl.box_rect.h), (0, 602, 790, 44));
        assert_eq!((cl.list_rect.x, cl.list_rect.y, cl.list_rect.w, cl.list_rect.h), (0, 46, 371, 556));
        assert_eq!((cl.pane_rect.x, cl.pane_rect.y, cl.pane_rect.w, cl.pane_rect.h), (371, 46, 419, 556));
        assert_eq!(cl.box_text_x, 46);

        // Modern Full: top inset rounded search bar + pill tabs below + inset inspector card
        let md = compute_panel_regions(790, 646, 371, LayoutMode::Full, FULL_METRICS, true, true, UiStyle::Modern);
        assert_eq!((md.box_rect.x, md.box_rect.y, md.box_rect.w, md.box_rect.h), (14, 14, 762, 42));
        assert!(md.tabs_y > md.box_rect.y + md.box_rect.h);
        assert!(md.list_rect.y > md.tabs_y + md.tab_h);
        assert!(md.pane_rect.x > md.list_rect.w);
        assert_eq!(md.pane_rect.x + md.pane_rect.w, 790 - 14);
        assert_eq!(md.box_text_x, 54);

        // Modern Compact without internal search box (Protocol P1 BOX mode / pill overlay mode)
        let mb = compute_panel_regions(440, 500, 440, LayoutMode::Compact, COMPACT_METRICS, true, false, UiStyle::Modern);
        assert_eq!(mb.box_rect.h, 0);
        assert_eq!(mb.tabs_y, 10);
        assert!(mb.list_rect.h > 400);

        // Classic Full without internal search box (pill overlay mode): zero duplicate bottom bar!
        let cb = compute_panel_regions(790, 602, 371, LayoutMode::Full, FULL_METRICS, false, false, UiStyle::Classic);
        assert_eq!(cb.box_rect.h, 0);
        assert_eq!(cb.tabs_y, 0);
        assert_eq!(cb.list_rect.y, 46);
        assert_eq!(cb.list_rect.h, 602 - 46);
    }

    #[test]
    fn test_dark_mode_box_bg_contrast() {
        let th_dark = ThemeSnapshot {
            apps_mode: ThemeMode::Dark,
            shell_mode: ThemeMode::Dark,
            accent: "#0078d7".into(),
            font_smoothing: theme::FontSmoothing::Off,
        };
        let pal = Palette::from_snapshot(&th_dark, None);
        assert_eq!(pal.box_bg, (0x23, 0x27, 0x33));
        assert_eq!(pal.box_text, (0xff, 0xff, 0xff));
        // Crisp text & hint contrast against dark box_bg (WCAG AA >= 4.5)
        assert!(theme::contrast_ratio_rgb(pal.box_text, pal.box_bg) >= 12.0);
        assert!(theme::contrast_ratio_rgb(pal.box_hint, pal.box_bg) >= 4.5);
        assert!(theme::contrast_ratio_rgb(pal.box_glyph, pal.box_bg) >= 7.0);
        let focus_acc = theme::ensure_visible_on_bg(pal.accent, pal.box_bg, 3.5);
        assert!(theme::contrast_ratio_rgb(focus_acc, pal.box_bg) >= 3.5);

        // Light mode preserves crisp white box_bg & black text
        let pal_light = Palette::from_snapshot(&th_dark, Some(true));
        assert_eq!(pal_light.box_bg, (0xff, 0xff, 0xff));
        assert_eq!(pal_light.box_text, (0x00, 0x00, 0x00));
        assert!(theme::contrast_ratio_rgb(pal_light.box_text, pal_light.box_bg) >= 15.0);
    }

    fn flyout_pixels(style: UiStyle, light: bool) -> Option<(ShmSurface, Palette, ModernTokens)> {
        let mut text = TextEngine::new(None)?;
        let mut icons = IconLoader::new();
        let mut thumbs = crate::glyphs::ThumbCache::new(4);
        let th = ThemeSnapshot {
            apps_mode: if light { ThemeMode::Light } else { ThemeMode::Dark },
            shell_mode: if light { ThemeMode::Light } else { ThemeMode::Dark },
            accent: "#0078d7".into(),
            font_smoothing: theme::FontSmoothing::Off,
        };
        let status = crate::model::DaemonStatus::default();
        let snippets = HashMap::new();
        let (w, h, lw) = (760, 560, 380);
        let ctx = RenderCtx {
            w,
            h,
            lw,
            scale: 1.0,
            mode: LayoutMode::Full,
            expanded: true,
            box_top: true,
            has_box: true,
            metrics: FULL_METRICS,
            query: "",
            cur: 0,
            anchor: None,
            blink: false,
            cat: 0,
            rows: &[],
            sel: -1,
            tile: 0,
            scroll: 0,
            content_h: 0,
            dragging_scrollbar: false,
            selected_item: None,
            actions: &[],
            pane_focus: false,
            act_sel: 0,
            hover: None,
            home: None,
            status: &status,
            cfg_cap_on: false,
            snippets: &snippets,
            light_override: Some(light),
            ui_style: style,
            theme: &th,
            custom_colors: None,
        };
        let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
        let pal = Palette::from_snapshot(&th, Some(light));
        let tok = nfua_ui::palette::tokens_for(
            nfua_common_rs::modern_ui::ModernPaletteId::TitaniumNeon,
            light,
            "#0078d7",
        );
        render_flyout_with_tokens(&mut surf, &mut text, &mut icons, &mut thumbs, &ctx, &pal, &tok);
        Some((surf, pal, tok))
    }

    fn count_px(surf: &ShmSurface, col: (u8, u8, u8)) -> usize {
        surf.pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| (p[2], p[1], p[0]) == col)
            .count()
    }

    #[test]
    fn test_modern_flyout_has_no_classic_grey_and_titanium_neon_surfaces() {
        for light in [false, true] {
            let Some((surf, pal, tok)) = flyout_pixels(UiStyle::Modern, light) else {
                return;
            };
            // Classic flat surfaces never leak into Modern.
            for c in [pal.bg, pal.pane, pal.hover, pal.sel, pal.tile, pal.edge, pal.line] {
                if c == tok.card || c == tok.canvas {
                    continue; // Light white card can coincide with a Classic white.
                }
                assert!(count_px(&surf, c) < 40, "Classic grey {c:?} in Modern flyout (light={light})");
            }
            // Titanium Neon canvas fills the body; rounded corner is not the canvas.
            assert!(count_px(&surf, tok.canvas) > 10_000, "canvas missing (light={light})");
            let p = surf.pixels();
            assert_ne!((p[2], p[1], p[0]), tok.canvas, "flyout corner must be rounded off");
        }
    }

    #[test]
    fn test_classic_flyout_unchanged_surfaces() {
        let Some((surf, pal, tok)) = flyout_pixels(UiStyle::Classic, false) else {
            return;
        };
        assert!(count_px(&surf, pal.bg) > 1_000, "Classic background must stay flat {:?}", pal.bg);
        assert_eq!(count_px(&surf, tok.canvas), 0, "no Titanium Neon in Classic");
        // Square bottom-right corner carries the 1 px Classic edge (no rounding, no mask).
        let (w, h) = (surf.width() as usize, surf.height() as usize);
        let i = ((h - 1) * w + (w - 1)) * 4;
        let p = surf.pixels();
        assert_eq!((p[i + 2], p[i + 1], p[i]), pal.edge, "Classic corner stays square");
    }

    #[test]
    fn test_render_pill_overlay_offscreen_dark_and_light() {
        let mut surf = ShmSurface::new_offscreen(592, 68);
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let th_dark = ThemeSnapshot {
            apps_mode: ThemeMode::Dark,
            shell_mode: ThemeMode::Dark,
            accent: "#38bdf8".into(),
            font_smoothing: theme::FontSmoothing::Off,
        };
        let ctx_dark = PillRenderCtx {
            scale: 2.0,
            query: "terminal",
            cur: 8,
            anchor: Some(0),
            blink: true,
            pane_focus: false,
            light_override: Some(false),
            ui_style: UiStyle::Modern,
            theme: &th_dark,
            taskbar_bg_override: None,
            placeholder: "Type here to search",
            custom_colors: None,
        };
        render_pill_overlay(&mut surf, &mut text, &mut icons, &ctx_dark);
        // Corner pixel (0, 0) matches Modern Dark taskbar bar_bg (0x1c, 0x1c, 0x1c) in BGRA
        let px = surf.pixels();
        assert_eq!((px[2], px[1], px[0]), (0x1c, 0x1c, 0x1c));
        // Interior pixel near right edge inside the pill has dark pill surface (0x23, 0x27, 0x33)
        let idx = ((34usize * 592usize) + 520usize) * 4;
        assert_eq!((px[idx + 2], px[idx + 1], px[idx]), (0x23, 0x27, 0x33));

        // Light mode empty placeholder renders cleanly without panic
        let ctx_light = PillRenderCtx {
            query: "",
            cur: 0,
            anchor: None,
            light_override: Some(true),
            ..ctx_dark
        };
        render_pill_overlay(&mut surf, &mut text, &mut icons, &ctx_light);
        let px_l = surf.pixels();
        assert_eq!((px_l[2], px_l[1], px_l[0]), (0xee, 0xee, 0xee));
        assert_eq!((px_l[idx + 2], px_l[idx + 1], px_l[idx]), (0xff, 0xff, 0xff));
    }

    #[test]
    fn test_classic_palette_secondary_text_contrast_dark_and_light() {
        // Secondary (dim) and tertiary (faint) row text stay legible on every row state.
        for light in [false, true] {
            let th = ThemeSnapshot {
                apps_mode: if light { ThemeMode::Light } else { ThemeMode::Dark },
                shell_mode: if light { ThemeMode::Light } else { ThemeMode::Dark },
                accent: "#38bdf8".into(),
                font_smoothing: theme::FontSmoothing::Off,
            };
            let pal = Palette::from_snapshot(&th, Some(light));
            for bg in [pal.bg, pal.pane, pal.hover, pal.sel, pal.tile] {
                assert!(theme::contrast_ratio_rgb(pal.dim, bg) >= 4.0, "dim on {bg:?} light={light}");
                assert!(theme::contrast_ratio_rgb(pal.faint, bg) >= 3.0, "faint on {bg:?} light={light}");
            }
            assert!(theme::contrast_ratio_rgb(pal.box_hint, pal.box_bg) >= 4.5);
        }
    }

    #[test]
    fn test_render_pill_overlay_tiny_pill_never_panics() {
        // A short `--pill-rect` (h < 28 at 200 %) used to panic in the caret / selection clamp.
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let th = ThemeSnapshot {
            apps_mode: ThemeMode::Dark,
            shell_mode: ThemeMode::Dark,
            accent: "#38bdf8".into(),
            font_smoothing: theme::FontSmoothing::Off,
        };
        for (w, h) in [(1u32, 1u32), (8, 3), (200, 10), (200, 27), (40, 68)] {
            for style in [UiStyle::Modern, UiStyle::Classic] {
                let mut surf = ShmSurface::new_offscreen(w, h);
                let ctx = PillRenderCtx {
                    scale: 2.0,
                    query: "звіт budget",
                    cur: 4,
                    anchor: Some(0),
                    blink: true,
                    pane_focus: false,
                    light_override: Some(false),
                    ui_style: style,
                    theme: &th,
                    taskbar_bg_override: None,
                    placeholder: "",
                    custom_colors: None,
                };
                render_pill_overlay(&mut surf, &mut text, &mut icons, &ctx);
            }
        }
    }

    #[test]
    fn test_warm_cream_and_pastel_modern_colors_harmony_flyout_and_pill() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let mut thumbs = crate::glyphs::ThumbCache::new(4);

        for preset_id in ["warm-cream", "latte-linen", "sakura-pastel", "sky-pastel"] {
            let preset = nfua_common_rs::themes_gallery::find_theme(preset_id).unwrap();
            let overrides = preset.modern_colors_map();
            let tok = resolve_modern_tokens(true, preset.accent_hex, Some(&overrides));
            assert_eq!(tok.canvas, preset.surface_bg, "{preset_id} canvas");
            assert_eq!(tok.card, preset.card_bg, "{preset_id} card");
            assert_eq!(tok.text, preset.text_fg, "{preset_id} text");
            assert!(
                theme::contrast_ratio_rgb(tok.text, tok.card) >= 4.5,
                "{preset_id} text contrast"
            );
            assert!(
                theme::contrast_ratio_rgb(tok.accent, tok.card) >= 3.5,
                "{preset_id} accent contrast"
            );

            // Full flyout renders with Warm Cream / Pastel canvas & card pixels!
            let th = ThemeSnapshot {
                apps_mode: ThemeMode::Light,
                shell_mode: ThemeMode::Light,
                accent: preset.accent_hex.into(),
                font_smoothing: theme::FontSmoothing::Off,
            };
            let status = DaemonStatus::default();
            let snippets = HashMap::new();
            let (w, h, lw) = (760, 560, 380);
            let ctx = RenderCtx {
                w,
                h,
                lw,
                scale: 1.0,
                mode: LayoutMode::Full,
                expanded: true,
                box_top: true,
                has_box: true,
                metrics: FULL_METRICS,
                query: "",
                cur: 0,
                anchor: None,
                blink: false,
                cat: 0,
                rows: &[],
                sel: -1,
                tile: 0,
                scroll: 0,
                content_h: 0,
                dragging_scrollbar: false,
                selected_item: None,
                actions: &[],
                pane_focus: false,
                act_sel: 0,
                hover: None,
                home: None,
                status: &status,
                cfg_cap_on: false,
                snippets: &snippets,
                light_override: Some(true),
                ui_style: UiStyle::Modern,
                theme: &th,
                custom_colors: Some(&overrides),
            };
            let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
            render_flyout(&mut surf, &mut text, &mut icons, &mut thumbs, &ctx);
            assert!(
                count_px(&surf, preset.surface_bg) > 10_000,
                "{preset_id}: canvas pixels missing"
            );
            assert!(
                count_px(&surf, preset.card_bg) > 10_000,
                "{preset_id}: card pixels missing"
            );

            // Pill overlay renders using harmonized Warm Cream / Pastel surfaces
            let tb_bg = preset.taskbar_tint_hex.and_then(theme::hex_to_rgb);
            let mut pill_surf = ShmSurface::new_offscreen(592, 68);
            let pctx = PillRenderCtx {
                scale: 2.0,
                query: preset.name,
                cur: 0,
                anchor: None,
                blink: false,
                pane_focus: false,
                light_override: Some(true),
                ui_style: UiStyle::Modern,
                theme: &th,
                taskbar_bg_override: tb_bg,
                placeholder: "Type here to search",
                custom_colors: Some(&overrides),
            };
            render_pill_overlay(&mut pill_surf, &mut text, &mut icons, &pctx);
            if let Some(bg) = tb_bg {
                let px = pill_surf.pixels();
                assert_eq!((px[2], px[1], px[0]), bg, "{preset_id} pill corner bar bg");
            }
            let idx = ((34usize * 592usize) + 520usize) * 4;
            let px = pill_surf.pixels();
            assert_eq!(
                (px[idx + 2], px[idx + 1], px[idx]),
                preset.card_bg,
                "{preset_id} pill surface"
            );
        }
    }

    #[test]
    fn test_color_swatch_unit_card_and_command_swatch_rendering() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let mut thumbs = crate::glyphs::ThumbCache::new(4);
        let preset = nfua_common_rs::themes_gallery::find_theme("warm-cream").unwrap();
        let overrides = preset.modern_colors_map();
        let th = ThemeSnapshot {
            apps_mode: ThemeMode::Light,
            shell_mode: ThemeMode::Light,
            accent: preset.accent_hex.into(),
            font_smoothing: theme::FontSmoothing::Off,
        };
        let status = DaemonStatus::default();
        let snippets = HashMap::new();
        let (w, h, lw) = (790, 646, 371);

        // 1. Color swatch renders prominent #0078D7 square + metadata table cleanly
        let col_item = crate::model::SearchItem::from_palette(
            &crate::power_cmd::evaluate_color_inspector("#0078D7").unwrap(),
        );
        let acts = crate::model::build_actions(Some(&col_item), None);
        let resp = crate::model::SearchResponse {
            best: Some(col_item.clone()),
            ..Default::default()
        };
        let (rows, content_h) = crate::model::build_rows(
            "#0078D7",
            0,
            LayoutMode::Full,
            FULL_METRICS,
            lw,
            None,
            Some(&resp),
            "",
        );
        let mut surf = ShmSurface::new_offscreen((w * 2) as u32, (h * 2) as u32);
        let ctx = RenderCtx {
            w,
            h,
            lw,
            scale: 2.0,
            mode: LayoutMode::Full,
            expanded: true,
            box_top: true,
            has_box: true,
            metrics: FULL_METRICS,
            query: "#0078D7",
            cur: 7,
            anchor: None,
            blink: false,
            cat: 0,
            rows: &rows,
            sel: 1,
            tile: 0,
            scroll: 0,
            content_h,
            dragging_scrollbar: false,
            selected_item: Some(&col_item),
            actions: &acts,
            pane_focus: false,
            act_sel: 0,
            hover: None,
            home: None,
            status: &status,
            cfg_cap_on: false,
            snippets: &snippets,
            light_override: Some(true),
            ui_style: UiStyle::Modern,
            theme: &th,
            custom_colors: Some(&overrides),
        };
        let (hits, _) = render_flyout(&mut surf, &mut text, &mut icons, &mut thumbs, &ctx);
        assert!(
            count_px(&surf, (0, 120, 215)) > 15_000,
            "color preview square must draw crisp #0078D7 pixels in both list & inspector"
        );
        assert!(hits.iter().any(|hz| hz.kind == HitKind::Act(0)));
        assert!(hits.iter().any(|hz| hz.kind == HitKind::Act(2)));

        // 2. Unit conversion card + 3. Theme command 4-swatch strip render without panics and show swatches
        for item in [
            crate::model::SearchItem::from_palette(
                &crate::power_cmd::evaluate_unit_conversion("1000 mbps to mb/s").unwrap(),
            ),
            crate::model::SearchItem::from_palette(
                &crate::power_cmd::evaluate_os_commands("theme sakura")[0],
            ),
        ] {
            let acts = crate::model::build_actions(Some(&item), None);
            let resp = crate::model::SearchResponse {
                best: Some(item.clone()),
                ..Default::default()
            };
            let (rows, content_h) = crate::model::build_rows(
                &item.name,
                0,
                LayoutMode::Full,
                FULL_METRICS,
                lw,
                None,
                Some(&resp),
                "",
            );
            let ctx2 = RenderCtx {
                query: &item.name,
                rows: &rows,
                sel: 1,
                content_h,
                selected_item: Some(&item),
                actions: &acts,
                ..ctx
            };
            render_flyout(&mut surf, &mut text, &mut icons, &mut thumbs, &ctx2);
            for &[r, g, b] in &item.swatch_colors {
                assert!(
                    count_px(&surf, (r, g, b)) > 500,
                    "swatch color {:?} missing for {}",
                    (r, g, b),
                    item.name
                );
            }
        }
    }

    #[test]
    fn test_search_box_optical_centering_and_caret_200_percent() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let mut thumbs = crate::glyphs::ThumbCache::new(8);
        let (w, h, lw) = (790, 646, 371);
        let sc = 2.0f32;
        let regions = compute_panel_regions(
            w,
            h,
            lw,
            LayoutMode::Full,
            FULL_METRICS,
            true,
            true,
            UiStyle::Modern,
        );
        let br = regions.box_rect;
        let bx = (br.x as f32 * sc).round() as i32;
        let by = (br.y as f32 * sc).round() as i32;
        let _bw = (br.w as f32 * sc).round() as i32;
        let bh = (br.h as f32 * sc).round() as i32;

        let mut surf = ShmSurface::new_offscreen((w as f32 * sc) as u32, (h as f32 * sc) as u32);
        let th = ThemeSnapshot {
            apps_mode: ThemeMode::Dark,
            shell_mode: ThemeMode::Dark,
            accent: "#0078D7".into(),
            font_smoothing: theme::FontSmoothing::Off,
        };
        let status = DaemonStatus::default();
        let snippets = HashMap::new();
        let ctx = RenderCtx {
            w,
            h,
            lw,
            scale: sc,
            mode: LayoutMode::Full,
            expanded: true,
            box_top: true,
            has_box: true,
            metrics: FULL_METRICS,
            query: "",
            cur: 0,
            anchor: None,
            blink: true,
            cat: 0,
            rows: &[],
            sel: 0,
            tile: 0,
            scroll: 0,
            content_h: 0,
            dragging_scrollbar: false,
            selected_item: None,
            actions: &[],
            pane_focus: false,
            act_sel: 0,
            hover: None,
            home: None,
            status: &status,
            cfg_cap_on: false,
            snippets: &snippets,
            light_override: Some(false),
            ui_style: UiStyle::Modern,
            theme: &th,
            custom_colors: None,
        };
        render_flyout(&mut surf, &mut text, &mut icons, &mut thumbs, &ctx);

        let fbw = (1.5 * sc).round().max(2.0) as i32;
        let int_y0 = by + fbw;
        let int_y1 = by + bh - fbw;
        let stride = surf.width() as usize;
        let px = surf.pixels();
        let tx_px = (regions.box_text_x as f32 * sc).round() as i32;
        let bg_off = ((int_y0 + 2) as usize * stride + (tx_px + 12) as usize) * 4;
        let bg = (px[bg_off + 2], px[bg_off + 1], px[bg_off]);

        let mut mag_min_y = i32::MAX;
        let mut mag_max_y = i32::MIN;
        for y in int_y0..int_y1 {
            for x in (bx + fbw + 2)..(bx + 70) {
                let off = (y as usize * stride + x as usize) * 4;
                if (px[off + 2], px[off + 1], px[off]) != bg {
                    mag_min_y = mag_min_y.min(y);
                    mag_max_y = mag_max_y.max(y);
                }
            }
        }
        assert!(mag_min_y <= mag_max_y, "magnifier must render ink");
        let mag_top_gap = mag_min_y - int_y0;
        let mag_bot_gap = (int_y1 - 1) - mag_max_y;
        assert!(
            (mag_top_gap - mag_bot_gap).abs() <= 1,
            "magnifier top_gap={mag_top_gap} bot_gap={mag_bot_gap}"
        );

        // Caret & placeholder separation + caret height <= 1.4 * cap_h
        let mut caret_min_x = i32::MAX;
        let mut caret_max_x = i32::MIN;
        let mut caret_min_y = i32::MAX;
        let mut caret_max_y = i32::MIN;
        for y in int_y0..int_y1 {
            for x in tx_px..(tx_px + 6) {
                let off = (y as usize * stride + x as usize) * 4;
                if (px[off + 2], px[off + 1], px[off]) != bg {
                    caret_min_x = caret_min_x.min(x);
                    caret_max_x = caret_max_x.max(x);
                    caret_min_y = caret_min_y.min(y);
                    caret_max_y = caret_max_y.max(y);
                }
            }
        }
        assert!(caret_min_x <= caret_max_x, "caret must render");
        let caret_h = caret_max_y - caret_min_y + 1;
        let cap_h = text.cap_height_phys(15.0, sc, FontRole::UiRegular);
        assert!(
            (caret_h as f32) <= (cap_h as f32) * 1.4,
            "caret_h={caret_h} exceeds 1.4*cap_h ({cap_h})"
        );

        let mut text_min_x = i32::MAX;
        for y in int_y0..int_y1 {
            for x in (caret_max_x + 1)..(tx_px + 40) {
                let off = (y as usize * stride + x as usize) * 4;
                if (px[off + 2], px[off + 1], px[off]) != bg {
                    text_min_x = text_min_x.min(x);
                }
            }
        }
        assert!(
            caret_max_x + 1 + 2 <= text_min_x,
            "caret_max_x={caret_max_x} collides with text_min_x={text_min_x}"
        );
    }
}
