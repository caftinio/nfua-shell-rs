//! Exact 1:1 Beta 1.3 R36 Modern Grid Start Menu renderer (Dark + Light, 2x2 Pinned Folders,
//! inline Folder Popover, Full-grid toggle, collapsible Recent row, All apps, and 5-button Footer).

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;

use nfua_common_rs::config;
use nfua_common_rs::glass::{self, PopupGlassCache};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::modern_ui::{mix_rgb, ModernPaletteId, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, UiStyle};
use serde_json::{Map, Value};

use crate::catalog::{
    ordered_all_categories, ordered_folder_apps, DesktopApp, IconCache, NfuaOsLink, RecentFile,
    Rgb, SearchHit, NFUA_OS_LINKS,
};
use crate::gfx::{
    blend_rgb, draw_app_icon, draw_category_icon, draw_folder_preview_2x2, draw_link_icon,
    draw_modern_glyph, draw_rounded_border_only, draw_rounded_rect, draw_search_input_text,
    draw_text_centered_hv, draw_text_centered_v, draw_triangle, draw_triangle_down, draw_user_avatar, elide_two_lines,
    ModernGlyph, SearchTextMetrics,
};
use crate::render_classic::{HitAction, HitBox, HitCursor, PageMode};
use crate::settings::{display_user_raw, MenuSettings, ModernTileEntry};

#[derive(Clone, Copy)]
pub struct ModernPalette {
    pub dark: bool,
    pub accent: Rgb,
    pub bg: Rgb,
    pub border: Rgb,
    pub footer_bg: Rgb,
    pub sep: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub search_bg: Rgb,
    pub search_border: Rgb,
    pub search_focus: Rgb,
    pub placeholder: Rgb,
    pub tile_hover: Rgb,
    pub tile_sel: Rgb,
    pub tile_sel_border: Rgb,
    pub folder_box_bg: Rgb,
    pub folder_box_border: Rgb,
    pub btn_bg: Rgb,
    pub btn_hover: Rgb,
    pub btn_border: Rgb,
    pub overlay_scrim_alpha: u8,
    pub overlay_bg: Rgb,
    pub overlay_border: Rgb,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub dragline: Rgb,
    pub top_specular: Option<Rgb>,
    pub tip_bg: Rgb,
    pub tip_border: Rgb,
}

#[inline]
pub(crate) fn rgb_to_hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

fn color_is_light(rgb: Rgb) -> bool {
    (u32::from(rgb.0) * 299 + u32::from(rgb.1) * 587 + u32::from(rgb.2) * 114) >= 128_000
}

/// Resolve Code C `ModernTokens` honoring BOTH dark and Cozy Warm / Pastel light
/// `modern_colors` overrides while preventing dark/light cross-bleed and preserving
/// default Light / Dark / NFUA Obsidian palettes identically.
pub fn resolve_modern_tokens_with(
    palette: ModernPaletteId,
    is_light: bool,
    accent_hex: &str,
    overrides: &Map<String, Value>,
) -> ModernTokens {
    let mut tok = ModernTokens::for_palette(palette, is_light, accent_hex);
    if !overrides.is_empty() {
        tok.apply_overrides(overrides);
    }
    tok
}

/// Resolve shell `ModernTokens` from an explicit `shell/theme.json` path.
pub fn resolve_shell_modern_tokens_from(
    theme_path: &Path,
    is_light: bool,
    accent_hex: &str,
) -> ModernTokens {
    let map = config::read(theme_path);
    let palette = map
        .get("modern_palette")
        .and_then(Value::as_str)
        .and_then(ModernPaletteId::from_str_opt)
        .unwrap_or(ModernPaletteId::TitaniumNeon);
    let overrides = map
        .get("modern_colors")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    resolve_modern_tokens_with(palette, is_light, accent_hex, &overrides)
}

/// Resolve live shell `ModernTokens` from the active `shell/theme.json`.
pub fn resolve_shell_modern_tokens(is_light: bool, accent_hex: &str) -> ModernTokens {
    resolve_shell_modern_tokens_from(&theme::theme_file(), is_light, accent_hex)
}

/// Resolve optional 1-click theme / custom `modern_colors` overrides from `theme_path`.
///
/// Returns `None` when `modern_colors` is absent or empty, or when its brightness (`canvas`/`card`)
/// disagrees with `is_light`, so default Classic 2-pane (`#ffffff`/`#1f1f1f`) and Classic-style
/// Modern (`#202020`/`#f3f3f3`) stay pixel-faithful when no 1-click theme overrides are active.
pub fn resolve_shell_theme_tokens_from(
    theme_path: &Path,
    is_light: bool,
    accent_hex: &str,
) -> Option<ModernTokens> {
    let map = config::read(theme_path);
    let overrides = map
        .get("modern_colors")
        .and_then(Value::as_object)
        .filter(|o| !o.is_empty())?;
    let override_light = overrides
        .get("canvas")
        .or_else(|| overrides.get("card"))
        .and_then(Value::as_str)
        .and_then(theme::hex_to_rgb)
        .map(color_is_light);
    if override_light.is_some() && override_light != Some(is_light) {
        return None;
    }
    let palette = map
        .get("modern_palette")
        .and_then(Value::as_str)
        .and_then(ModernPaletteId::from_str_opt)
        .unwrap_or(ModernPaletteId::TitaniumNeon);
    Some(resolve_modern_tokens_with(palette, is_light, accent_hex, overrides))
}

/// Resolve optional 1-click theme / custom `modern_colors` overrides from active `shell/theme.json`.
pub fn resolve_shell_theme_tokens(is_light: bool, accent_hex: &str) -> Option<ModernTokens> {
    resolve_shell_theme_tokens_from(&theme::theme_file(), is_light, accent_hex)
}

/// Build palette from Code C (`C6 — Titanium Neon` / `C1–C6` + Light) `ModernTokens`.
pub fn build_modern_palette_c6(tok: &ModernTokens) -> ModernPalette {
    let dark = !tok.is_light;
    let top_spec = if dark {
        mix_rgb(tok.border_strong, (0xff, 0xff, 0xff), 0.16)
    } else {
        mix_rgb(tok.canvas, (0xff, 0xff, 0xff), 0.72)
    };
    ModernPalette {
        dark,
        accent: tok.accent,
        bg: tok.canvas,
        border: tok.border,
        footer_bg: tok.sidebar,
        sep: tok.border,
        text: tok.text,
        dim: tok.muted,
        search_bg: tok.card,
        search_border: tok.border,
        search_focus: tok.accent,
        placeholder: tok.muted,
        tile_hover: tok.hover,
        tile_sel: tok.accent_soft,
        tile_sel_border: tok.accent,
        folder_box_bg: tok.card,
        folder_box_border: tok.border,
        btn_bg: tok.card2,
        btn_hover: tok.hover,
        btn_border: tok.border,
        overlay_scrim_alpha: if dark { 145 } else { 65 },
        overlay_bg: tok.card,
        overlay_border: tok.border_strong,
        scroll_track: tok.canvas,
        scroll_handle: tok.border_strong,
        dragline: tok.accent,
        top_specular: Some(top_spec),
        tip_bg: tok.card2,
        tip_border: tok.border_strong,
    }
}

pub fn build_modern_palette(mode: ThemeMode, accent: Rgb) -> ModernPalette {
    if mode == ThemeMode::Light {
        let accent = theme::ensure_visible_on_bg(accent, (0xf3, 0xf3, 0xf3), 3.5);
        ModernPalette {
            dark: false,
            accent,
            bg: (0xf3, 0xf3, 0xf3),
            border: (0xc6, 0xc6, 0xc6),
            footer_bg: (0xe8, 0xe8, 0xe8),
            sep: (0xd2, 0xd2, 0xd2),
            text: (0x14, 0x14, 0x14),
            dim: (0x52, 0x52, 0x52),
            search_bg: (0xff, 0xff, 0xff),
            search_border: (0xc2, 0xc2, 0xc2),
            search_focus: accent,
            placeholder: (0x66, 0x66, 0x66),
            tile_hover: (0xe3, 0xe3, 0xe3),
            tile_sel: blend_rgb(accent, (0xff, 0xff, 0xff), 0.16),
            tile_sel_border: blend_rgb(accent, (0xff, 0xff, 0xff), 0.72),
            folder_box_bg: (0xe2, 0xe2, 0xe2),
            folder_box_border: (0xc4, 0xc4, 0xc4),
            btn_bg: (0xff, 0xff, 0xff),
            btn_hover: (0xe6, 0xe6, 0xe6),
            btn_border: (0xc4, 0xc4, 0xc4),
            overlay_scrim_alpha: 55,
            overlay_bg: (0xfa, 0xfa, 0xfa),
            overlay_border: (0xbd, 0xbd, 0xbd),
            scroll_track: (0xf3, 0xf3, 0xf3),
            scroll_handle: (0xc0, 0xc0, 0xc0),
            dragline: accent,
            top_specular: None,
            tip_bg: (0xff, 0xff, 0xff),
            tip_border: (0x97, 0x97, 0x97),
        }
    } else {
        let accent = theme::ensure_visible_on_bg(accent, (0x20, 0x20, 0x20), 3.5);
        ModernPalette {
            dark: true,
            accent,
            bg: (0x20, 0x20, 0x20),
            border: (0x3e, 0x3e, 0x3e),
            footer_bg: (0x19, 0x19, 0x19),
            sep: (0x32, 0x32, 0x32),
            text: (0xff, 0xff, 0xff),
            dim: (0xb8, 0xb8, 0xb8),
            search_bg: (0x2b, 0x2b, 0x2b),
            search_border: (0x48, 0x48, 0x48),
            search_focus: blend_rgb((0xff, 0xff, 0xff), accent, 0.18),
            placeholder: (0xa8, 0xa8, 0xa8),
            tile_hover: (0x2e, 0x2e, 0x2e),
            tile_sel: blend_rgb(accent, (0x20, 0x20, 0x20), 0.28),
            tile_sel_border: blend_rgb(accent, (0x20, 0x20, 0x20), 0.78),
            folder_box_bg: (0x2b, 0x2b, 0x2b),
            folder_box_border: (0x46, 0x46, 0x46),
            btn_bg: (0x2c, 0x2c, 0x2c),
            btn_hover: (0x3a, 0x3a, 0x3a),
            btn_border: (0x48, 0x48, 0x48),
            overlay_scrim_alpha: 120,
            overlay_bg: (0x26, 0x26, 0x26),
            overlay_border: (0x4e, 0x4e, 0x4e),
            scroll_track: (0x20, 0x20, 0x20),
            scroll_handle: (0x4a, 0x4a, 0x4a),
            dragline: blend_rgb((0xff, 0xff, 0xff), accent, 0.25),
            top_specular: None,
            tip_bg: (0x2b, 0x2b, 0x2b),
            tip_border: (0x66, 0x66, 0x66),
        }
    }
}

#[derive(Default)]
pub struct ModernDragVisual {
    pub dragging_tile: Option<usize>,
    pub group_target_tile: Option<usize>,
    pub insert_before_tile: Option<usize>,
}

/// Y of the footer separator line (top of the footer bar) inside a Modern menu of height `h`.
pub fn modern_footer_top(h: i32, cfg: &MenuSettings, scale: f32) -> i32 {
    let footer_h = (cfg.modern_spec().footer_h as f32 * scale).round() as i32;
    h - footer_h - 1
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn paint_modern(
    surface: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    icons: &mut IconCache,
    cfg: &MenuSettings,
    theme_mode: ThemeMode,
    ui_style: UiStyle,
    accent: Rgb,
    scale: f32,
    page: PageMode,
    search_query: &str,
    search_cursor: usize,
    search_sel: Option<(usize, usize)>,
    search_hits: &[SearchHit],
    tiles: &[ModernTileEntry],
    recent_files: &[RecentFile],
    recent_apps: &[DesktopApp],
    all_apps: &[DesktopApp],
    expanded_category: Option<&str>,
    open_folder_id: Option<&str>,
    renaming_folder: bool,
    folder_rename_buf: &str,
    scroll_offset: usize,
    selected_idx: Option<usize>,
    hover_idx: Option<usize>,
    pressed_idx: Option<usize>,
    power_flyout_open: bool,
    active_tooltip: Option<(usize, &str)>,
    drag_vis: &ModernDragVisual,
    dragging_scrollbar: bool,
    hit_boxes: &mut Vec<HitBox>,
    search_metrics: &mut SearchTextMetrics,
    out_scrollbar: &mut Option<VScrollbar>,
) {
    paint_modern_with_tokens(
        surface,
        engine,
        icons,
        cfg,
        theme_mode,
        ui_style,
        accent,
        None,
        scale,
        page,
        search_query,
        search_cursor,
        search_sel,
        search_hits,
        tiles,
        recent_files,
        recent_apps,
        all_apps,
        expanded_category,
        open_folder_id,
        renaming_folder,
        folder_rename_buf,
        scroll_offset,
        selected_idx,
        hover_idx,
        pressed_idx,
        power_flyout_open,
        active_tooltip,
        drag_vis,
        dragging_scrollbar,
        hit_boxes,
        search_metrics,
        out_scrollbar,
    );
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn paint_modern_with_tokens(
    surface: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    icons: &mut IconCache,
    cfg: &MenuSettings,
    theme_mode: ThemeMode,
    ui_style: UiStyle,
    accent: Rgb,
    tokens: Option<&ModernTokens>,
    scale: f32,
    page: PageMode,
    search_query: &str,
    search_cursor: usize,
    search_sel: Option<(usize, usize)>,
    search_hits: &[SearchHit],
    tiles: &[ModernTileEntry],
    recent_files: &[RecentFile],
    recent_apps: &[DesktopApp],
    all_apps: &[DesktopApp],
    expanded_category: Option<&str>,
    open_folder_id: Option<&str>,
    renaming_folder: bool,
    folder_rename_buf: &str,
    scroll_offset: usize,
    selected_idx: Option<usize>,
    hover_idx: Option<usize>,
    pressed_idx: Option<usize>,
    power_flyout_open: bool,
    active_tooltip: Option<(usize, &str)>,
    drag_vis: &ModernDragVisual,
    dragging_scrollbar: bool,
    hit_boxes: &mut Vec<HitBox>,
    search_metrics: &mut SearchTextMetrics,
    out_scrollbar: &mut Option<VScrollbar>,
) {
    paint_modern_with_glass(
        surface,
        engine,
        icons,
        cfg,
        theme_mode,
        ui_style,
        accent,
        tokens,
        scale,
        page,
        search_query,
        search_cursor,
        search_sel,
        search_hits,
        tiles,
        recent_files,
        recent_apps,
        all_apps,
        expanded_category,
        open_folder_id,
        renaming_folder,
        folder_rename_buf,
        scroll_offset,
        selected_idx,
        hover_idx,
        pressed_idx,
        power_flyout_open,
        active_tooltip,
        drag_vis,
        dragging_scrollbar,
        hit_boxes,
        search_metrics,
        out_scrollbar,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn paint_modern_with_glass(
    surface: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    icons: &mut IconCache,
    cfg: &MenuSettings,
    theme_mode: ThemeMode,
    ui_style: UiStyle,
    accent: Rgb,
    tokens: Option<&ModernTokens>,
    scale: f32,
    page: PageMode,
    search_query: &str,
    search_cursor: usize,
    search_sel: Option<(usize, usize)>,
    search_hits: &[SearchHit],
    tiles: &[ModernTileEntry],
    recent_files: &[RecentFile],
    recent_apps: &[DesktopApp],
    all_apps: &[DesktopApp],
    expanded_category: Option<&str>,
    open_folder_id: Option<&str>,
    renaming_folder: bool,
    folder_rename_buf: &str,
    scroll_offset: usize,
    selected_idx: Option<usize>,
    hover_idx: Option<usize>,
    pressed_idx: Option<usize>,
    power_flyout_open: bool,
    active_tooltip: Option<(usize, &str)>,
    drag_vis: &ModernDragVisual,
    dragging_scrollbar: bool,
    hit_boxes: &mut Vec<HitBox>,
    search_metrics: &mut SearchTextMetrics,
    out_scrollbar: &mut Option<VScrollbar>,
    glass_bg: Option<&PopupGlassCache>,
) {
    let is_c6 = ui_style.is_modern();
    let owned_tok;
    let tok: Option<&ModernTokens> = if let Some(t) = tokens {
        Some(t)
    } else if is_c6 {
        owned_tok = resolve_shell_modern_tokens(
            theme_mode == ThemeMode::Light,
            &rgb_to_hex(accent),
        );
        Some(&owned_tok)
    } else {
        None
    };
    let c6_tok = if is_c6 { tok } else { None };
    let pal = match tok {
        Some(t) => {
            let mut p = build_modern_palette_c6(t);
            if !is_c6 {
                p.top_specular = None;
            }
            p
        }
        None => build_modern_palette(theme_mode, accent),
    };
    let eff_accent = pal.accent;
    let spec = cfg.modern_spec();
    let w = surface.width() as i32;
    let h = surface.height() as i32;
    let p = |v: i32| (v as f32 * scale).round() as i32;
    let cr = if let Some(t) = c6_tok {
        t.r_window
    } else {
        cfg.corner_radius
    };
    let cr_px = if let Some(t) = c6_tok {
        ModernTokens::radius_px(t.r_window, w, h, scale) as f32
    } else {
        cr as f32 * scale
    };
    let bw = scale.max(1.0);

    let apps_by_id: HashMap<&str, &DesktopApp> =
        all_apps.iter().map(|a| (a.id.as_str(), a)).collect();

    // 1. Card background (Tier 1 blurred glass when enabled, else solid)
    let use_glass = glass_bg.is_some_and(|g| g.blit_into(surface));
    if !use_glass {
        surface.clear(pal.bg);
    }

    let pad = p(spec.pad);
    let footer_h = p(spec.footer_h);
    let body_bottom = modern_footer_top(h, cfg, scale);

    // 2. Top Rounded Search Bar (`10 lpx` rounded card in C6 Modern; classic pill fallback otherwise)
    let sb_x = pad;
    let sb_y = p(spec.pad - 4);
    let sb_w = w - pad * 2;
    let sb_h = p(spec.search_h);
    let search_r_px = if let Some(t) = c6_tok {
        ModernTokens::radius_px(t.r_input, sb_w, sb_h, scale) as f32
    } else if cr > 0 {
        ((cr + 6).min(spec.search_h / 2).max(6)) as f32 * scale
    } else {
        0.0
    };
    let sb_border = if !search_query.is_empty() {
        pal.search_focus
    } else {
        pal.search_border
    };
    draw_rounded_rect(
        surface,
        sb_x,
        sb_y,
        sb_w,
        sb_h,
        search_r_px,
        pal.search_bg,
        Some((sb_border, bw)),
    );
    let s_ico = p(16);
    draw_modern_glyph(
        surface,
        sb_x + p(12),
        sb_y + (sb_h - s_ico) / 2,
        s_ico,
        ModernGlyph::Search,
        pal.dim,
    );
    let stx = sb_x + p(12) + s_ico + p(8);
    let st_max_x = sb_x + sb_w - p(12);
    let search_ph = i18n::tr("Search apps, settings, and files\u{2026}");
    let scroll_x = draw_search_input_text(
        surface,
        engine,
        stx,
        sb_y,
        sb_h,
        st_max_x,
        search_query,
        search_ph,
        search_cursor,
        search_sel,
        spec.font_px as f32,
        scale,
        pal.text,
        pal.placeholder,
        eff_accent,
        open_folder_id.is_none(),
        10,
    );
    *search_metrics = SearchTextMetrics {
        text_x: stx,
        scroll_x,
        logical_px: spec.font_px as f32,
    };
    hit_boxes.push(HitBox::new(
        sb_x,
        sb_y,
        sb_w,
        sb_h,
        HitAction::FocusSearch,
        HitCursor::Text,
    ));

    // 3. Middle Host Region
    let mid_top = sb_y + sb_h + p(12);
    let mid_bottom = body_bottom - p(10);
    let hdr_h = p(26);
    // In C6 Modern: full-pill (`999 lpx`) header buttons & `10 lpx` rounded tiles/rows/footer hovers!
    let pill_r_px = if let Some(t) = c6_tok {
        ModernTokens::radius_px(t.r_pill, hdr_h * 3, hdr_h, scale) as f32
    } else if cr > 0 {
        cr.min(6) as f32 * scale
    } else {
        0.0
    };
    let btn_r_px = if let Some(t) = c6_tok {
        ModernTokens::radius_px(t.r_tile, p(36), p(36), scale) as f32
    } else if cr > 0 {
        cr.min(6) as f32 * scale
    } else {
        0.0
    };

    match page {
        PageMode::Home => {
            let all_lbl = i18n::t(MsgKey::AllApps);
            let all_tw = engine
                .as_mut()
                .map(|e| e.measure_width(all_lbl, spec.font_px as f32, scale, FontRole::UiRegular))
                .unwrap_or(p(52));
            let all_w = all_tw + p(28);
            let all_x = w - pad - all_w;

            let fg_lbl = if cfg.modern_show_recent {
                i18n::tr("Full grid")
            } else {
                i18n::tr("Show recent")
            };
            let fg_tw = engine
                .as_mut()
                .map(|e| e.measure_width(fg_lbl, spec.font_px as f32, scale, FontRole::UiRegular))
                .unwrap_or(p(60));
            let g_ico = p(14);
            let fg_w = fg_tw + g_ico + p(24);
            let fg_x = all_x - p(8) - fg_w;

            // Section header: `Pinned` + [⊞ Full grid / Show recent] + [All apps ▸]
            draw_text_centered_v(
                surface,
                engine,
                pad + p(2),
                mid_top,
                hdr_h,
                (fg_x - p(8)).max(pad + p(40)),
                i18n::t(MsgKey::Pinned),
                spec.header_px as f32,
                scale,
                FontRole::UiBold,
                pal.text,
            );

            // `All apps ▸` button (right-aligned, crisp vector triangle)
            let all_idx = hit_boxes.len();
            let all_bg = if pressed_idx == Some(all_idx) && hover_idx == Some(all_idx) {
                pal.tile_sel
            } else if hover_idx == Some(all_idx) {
                pal.btn_hover
            } else {
                pal.btn_bg
            };
            draw_rounded_rect(
                surface,
                all_x,
                mid_top,
                all_w,
                hdr_h,
                pill_r_px,
                all_bg,
                Some((pal.btn_border, bw)),
            );
            draw_text_centered_v(
                surface,
                engine,
                all_x + p(10),
                mid_top,
                hdr_h,
                all_x + all_w - p(14),
                all_lbl,
                spec.font_px as f32,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            draw_triangle(
                surface,
                (all_x + all_w - p(12)) as f32,
                mid_top as f32 + hdr_h as f32 * 0.5,
                true,
                3.0 * scale,
                pal.text,
            );
            hit_boxes.push(HitBox::new(
                all_x,
                mid_top,
                all_w,
                hdr_h,
                HitAction::ToggleAllPrograms,
                HitCursor::Pointer,
            ));

            // `⊞ Full grid` / `⊞ Show recent` button left of `All apps ▸`
            let fg_idx = hit_boxes.len();
            let fg_bg = if pressed_idx == Some(fg_idx) && hover_idx == Some(fg_idx) {
                pal.tile_sel
            } else if hover_idx == Some(fg_idx) {
                pal.btn_hover
            } else {
                pal.btn_bg
            };
            draw_rounded_rect(
                surface,
                fg_x,
                mid_top,
                fg_w,
                hdr_h,
                pill_r_px,
                fg_bg,
                Some((pal.btn_border, bw)),
            );
            draw_modern_glyph(
                surface,
                fg_x + p(9),
                mid_top + (hdr_h - g_ico) / 2,
                g_ico,
                ModernGlyph::Grid,
                pal.text,
            );
            draw_text_centered_v(
                surface,
                engine,
                fg_x + p(9) + g_ico + p(5),
                mid_top,
                hdr_h,
                fg_x + fg_w - p(6),
                fg_lbl,
                spec.font_px as f32,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            hit_boxes.push(HitBox::new(
                fg_x,
                mid_top,
                fg_w,
                hdr_h,
                HitAction::ToggleFullGrid,
                HitCursor::Pointer,
            ));

            // Compute Recent section height (if shown) so Pinned gets exact remaining height
            let recent_block_h = if cfg.modern_show_recent {
                let r_rows = spec.recent_rows as i32;
                let r_row_h = p(spec.recent_row_h);
                // sep(1) + top_pad(12) + header(22) + gap(6) + rows
                1 + p(12) + p(22) + p(6) + r_rows * r_row_h + (r_rows - 1).max(0) * p(2)
            } else {
                0
            };

            let grid_top = mid_top + hdr_h + p(8);
            let grid_bottom = (mid_bottom - recent_block_h - if cfg.modern_show_recent { p(8) } else { 0 })
                .max(grid_top + p(spec.tile_h));

            // Pinned Grid (Apps + 2x2 Pinned Folders)
            let cols = spec.cols;
            let gap = p(spec.grid_gap);
            let tile_h = p(spec.tile_h);
            let icon_px = p(spec.icon_px);
            let avail_w = (w - pad * 2 - p(10)).max(p(360));
            let tile_w = ((avail_w - (cols as i32 - 1) * gap) / cols as i32).max(p(74));
            let vis_rows = ((grid_bottom - grid_top + gap) / (tile_h + gap)).max(1) as usize;
            let total_rows = tiles.len().div_ceil(cols);
            let clamped_row_off = scroll_offset.min(total_rows.saturating_sub(vis_rows));

            let tile_rad = if let Some(t) = c6_tok {
                ModernTokens::radius_px(t.r_tile, tile_w, tile_h, scale) as f32
            } else if cr > 0 {
                cr.min(6) as f32 * scale
            } else {
                0.0
            };
            let start_idx = clamped_row_off * cols;
            let end_idx = ((clamped_row_off + vis_rows) * cols).min(tiles.len());

            for (vis_i, tile) in tiles[start_idx..end_idx].iter().enumerate() {
                let abs_idx = start_idx + vis_i;
                let r = vis_i / cols;
                let c = vis_i % cols;
                let tx = pad + (c as i32) * (tile_w + gap);
                let ty = grid_top + (r as i32) * (tile_h + gap);
                if ty + tile_h > grid_bottom + p(4) {
                    break;
                }

                let hb_idx = hit_boxes.len();
                let is_drag_src = drag_vis.dragging_tile == Some(abs_idx);
                let is_group_tgt = drag_vis.group_target_tile == Some(abs_idx);
                let is_pressed = drag_vis.dragging_tile.is_none()
                    && pressed_idx == Some(hb_idx)
                    && hover_idx == Some(hb_idx)
                    && open_folder_id.is_none();
                let is_sel = selected_idx == Some(hb_idx);
                let is_hov = drag_vis.dragging_tile.is_none()
                    && hover_idx == Some(hb_idx)
                    && open_folder_id.is_none();

                if is_group_tgt {
                    draw_rounded_rect(
                        surface,
                        tx + 2,
                        ty + 2,
                        tile_w - 4,
                        tile_h - 4,
                        tile_rad,
                        pal.tile_sel,
                        Some((pal.accent, 2.0 * scale)),
                    );
                } else if is_drag_src {
                    draw_rounded_rect(
                        surface,
                        tx + 2,
                        ty + 2,
                        tile_w - 4,
                        tile_h - 4,
                        tile_rad,
                        pal.tile_hover,
                        Some((pal.dragline, bw)),
                    );
                } else if is_pressed || is_sel {
                    draw_rounded_rect(
                        surface,
                        tx + 2,
                        ty + 2,
                        tile_w - 4,
                        tile_h - 4,
                        tile_rad,
                        pal.tile_sel,
                        Some((pal.tile_sel_border, bw)),
                    );
                } else if is_hov {
                    draw_rounded_rect(
                        surface,
                        tx + 2,
                        ty + 2,
                        tile_w - 4,
                        tile_h - 4,
                        tile_rad,
                        pal.tile_hover,
                        None,
                    );
                }

                let top_pad = ((tile_h - icon_px - p(spec.label_px * 2 + 10)) / 2).max(p(6));
                let ix = tx + (tile_w - icon_px) / 2;
                let iy = ty + top_pad;

                let (label, action, tip) = match tile {
                    ModernTileEntry::App(aid) => {
                        let (name, icon_name) = apps_by_id
                            .get(aid.as_str())
                            .map(|a| (a.name.as_str(), a.icon.as_str()))
                            .unwrap_or((aid.as_str(), ""));
                        draw_app_icon(surface, icons, engine, icon_name, name, ix, iy, icon_px, scale);
                        (name.to_string(), HitAction::LaunchApp(aid.clone()), name.to_string())
                    }
                    ModernTileEntry::Folder { id, name, app_ids } => {
                        let sub_info: Vec<(String, String)> = app_ids
                            .iter()
                            .take(4)
                            .map(|aid| {
                                apps_by_id
                                    .get(aid.as_str())
                                    .map(|a| (a.icon.clone(), a.name.clone()))
                                    .unwrap_or_else(|| (String::new(), aid.clone()))
                            })
                            .collect();
                        draw_folder_preview_2x2(
                            surface,
                            icons,
                            engine,
                            &sub_info,
                            ix,
                            iy,
                            icon_px,
                            scale,
                            pal.folder_box_bg,
                            pal.folder_box_border,
                            cr,
                        );
                        let cnt = app_ids.len();
                        let tip = if i18n::active_locale() == "en" {
                            format!(
                                "{} ({} {})",
                                name,
                                cnt,
                                if cnt == 1 { "app" } else { "apps" }
                            )
                        } else {
                            format!("{name} ({}: {cnt})", i18n::tr("Apps"))
                        };
                        (name.clone(), HitAction::OpenFolder(id.clone()), tip)
                    }
                };

                // Two-line centered label
                draw_two_line_tile_label(
                    surface,
                    engine,
                    tx,
                    iy + icon_px + p(5),
                    tile_w,
                    &label,
                    spec.label_px as f32,
                    scale,
                    pal.text,
                );

                // Drag reorder vertical bar
                if drag_vis.insert_before_tile == Some(abs_idx) {
                    let bx = (tx - gap / 2).max(pad);
                    surface.fill_rect(bx, ty + p(6), p(3).max(2), tile_h - p(12), pal.dragline);
                } else if abs_idx + 1 == tiles.len()
                    && drag_vis.insert_before_tile == Some(tiles.len())
                {
                    let bx = (tx + tile_w + gap / 2).min(w - pad - p(3));
                    surface.fill_rect(bx, ty + p(6), p(3).max(2), tile_h - p(12), pal.dragline);
                }

                let mut hb =
                    HitBox::new(tx, ty, tile_w, tile_h, action, HitCursor::Pointer).with_tooltip(tip);
                hb.tile_idx = Some(abs_idx);
                hit_boxes.push(hb);
            }

            // Thin scrollbar when pinned tiles exceed visible rows
            if total_rows > vis_rows {
                let sb_w = p(8).max(6);
                let sb_x = w - pad - sb_w;
                let track_h = (grid_bottom - grid_top).max(20);
                let min_hit_w = p(16).max(16);
                if let Some(sb) = VScrollbar::from_counts(
                    sb_x,
                    grid_top,
                    sb_w,
                    track_h,
                    vis_rows as i32,
                    total_rows as i32,
                    clamped_row_off as i32,
                    VScrollbar::min_thumb_px(sb_w, track_h).max(p(24)),
                    min_hit_w,
                ) {
                    let sb_idx = hit_boxes.len();
                    let active = dragging_scrollbar || hover_idx == Some(sb_idx);
                    let handle_col = if active {
                        mix_rgb(pal.scroll_handle, pal.text, 0.35)
                    } else {
                        pal.scroll_handle
                    };
                    surface.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
                    draw_rounded_rect(surface, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, p(4) as f32, handle_col, None);
                    hit_boxes.push(HitBox::new(
                        sb.hit_x,
                        sb.track_y,
                        sb.hit_w,
                        sb.track_h,
                        HitAction::Scrollbar,
                        HitCursor::Pointer,
                    ));
                    *out_scrollbar = Some(sb);
                }
            }

            // 4. Local Recent Section (when modern_show_recent == true)
            if cfg.modern_show_recent {
                let sep_y = grid_bottom + p(8);
                surface.fill_rect(pad, sep_y, w - pad * 2, 1, pal.sep);

                let rec_hdr_y = sep_y + p(10);
                draw_text_centered_v(
                    surface,
                    engine,
                    pad + p(2),
                    rec_hdr_y,
                    p(22),
                    w - pad,
                    i18n::t(MsgKey::Recent),
                    spec.header_px as f32,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );

                let rec_grid_y = rec_hdr_y + p(26);
                let r_cols = spec.recent_cols;
                let r_rows = spec.recent_rows;
                let limit = r_cols * r_rows;
                let r_gap_x = p(8);
                let r_gap_y = p(2);
                let r_col_w = (w - pad * 2 - r_gap_x * (r_cols as i32 - 1)) / r_cols as i32;
                let r_row_h = p(spec.recent_row_h);

                enum RecEntry<'a> {
                    File(&'a RecentFile),
                    App(&'a DesktopApp),
                }
                let mut entries: Vec<RecEntry<'_>> = Vec::with_capacity(limit);
                for f in recent_files.iter().take(limit) {
                    entries.push(RecEntry::File(f));
                }
                for a in recent_apps {
                    if entries.len() >= limit {
                        break;
                    }
                    entries.push(RecEntry::App(a));
                }

                if entries.is_empty() {
                    draw_text_centered_v(
                        surface,
                        engine,
                        pad + p(4),
                        rec_grid_y,
                        p(28),
                        w - pad,
                        i18n::tr("No recent local items yet"),
                        spec.font_px as f32,
                        scale,
                        FontRole::UiRegular,
                        pal.dim,
                    );
                } else {
                    let ic_sz = p(22).min(r_row_h - p(14)).max(p(16));
                    let f1 = (spec.font_px - 1).max(11) as f32;
                    let f2 = (spec.font_px - 2).max(10) as f32;

                    for (idx, ent) in entries.iter().enumerate() {
                        let r = idx / r_cols;
                        let c = idx % r_cols;
                        let rx = pad + (c as i32) * (r_col_w + r_gap_x);
                        let ry = rec_grid_y + (r as i32) * (r_row_h + r_gap_y);
                        if ry + r_row_h > body_bottom {
                            break;
                        }
                        let hb_idx = hit_boxes.len();
                        let is_rec_sel = selected_idx == Some(hb_idx) && open_folder_id.is_none();
                        if ((pressed_idx == Some(hb_idx) && hover_idx == Some(hb_idx)) || is_rec_sel)
                            && open_folder_id.is_none()
                        {
                            draw_rounded_rect(
                                surface,
                                rx + 1,
                                ry + 1,
                                r_col_w - 2,
                                r_row_h - 2,
                                btn_r_px,
                                pal.tile_sel,
                                Some((pal.tile_sel_border, bw)),
                            );
                        } else if hover_idx == Some(hb_idx) && open_folder_id.is_none() {
                            draw_rounded_rect(
                                surface,
                                rx + 1,
                                ry + 1,
                                r_col_w - 2,
                                r_row_h - 2,
                                btn_r_px,
                                pal.tile_hover,
                                None,
                            );
                        }
                        let (icon_name, title, subtitle, tip, action) = match ent {
                            RecEntry::File(f) => {
                                let p_str = f.path.to_string_lossy().to_string();
                                (
                                    f.kind.icon_name(),
                                    f.title.as_str(),
                                    f.subtitle.as_str(),
                                    p_str.clone(),
                                    HitAction::OpenRecentFile(p_str),
                                )
                            }
                            RecEntry::App(a) => (
                                a.icon.as_str(),
                                a.name.as_str(),
                                if a.generic.is_empty() {
                                    i18n::tr("Recently used")
                                } else {
                                    a.generic.as_str()
                                },
                                a.name.clone(),
                                HitAction::LaunchApp(a.id.clone()),
                            ),
                        };
                        let iy = ry + (r_row_h - ic_sz) / 2;
                        draw_app_icon(surface, icons, engine, icon_name, title, rx + p(8), iy, ic_sz, scale);
                        let tx = rx + p(8) + ic_sz + p(10);
                        let max_x = rx + r_col_w - p(8);
                        if subtitle.is_empty() {
                            draw_text_centered_v(
                                surface,
                                engine,
                                tx,
                                ry,
                                r_row_h,
                                max_x,
                                title,
                                f1,
                                scale,
                                FontRole::UiRegular,
                                pal.text,
                            );
                        } else {
                            let h1 = p(16);
                            let h2 = p(14);
                            let ty0 = ry + (r_row_h - (h1 + h2)) / 2;
                            draw_text_centered_v(
                                surface,
                                engine,
                                tx,
                                ty0,
                                h1,
                                max_x,
                                title,
                                f1,
                                scale,
                                FontRole::UiRegular,
                                pal.text,
                            );
                            draw_text_centered_v(
                                surface,
                                engine,
                                tx,
                                ty0 + h1,
                                h2,
                                max_x,
                                subtitle,
                                f2,
                                scale,
                                FontRole::UiRegular,
                                pal.dim,
                            );
                        }
                        hit_boxes.push(
                            HitBox::new(rx, ry, r_col_w, r_row_h, action, HitCursor::Pointer)
                                .with_tooltip(tip),
                        );
                    }
                }
            }
        }
        PageMode::AllPrograms => {
            // Header: `All apps` + [◂ Back]
            draw_text_centered_v(
                surface,
                engine,
                pad + p(2),
                mid_top,
                hdr_h,
                w - pad - p(100),
                i18n::t(MsgKey::AllApps),
                spec.header_px as f32,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            draw_back_button(
                surface,
                engine,
                w - pad,
                mid_top,
                hdr_h,
                pill_r_px,
                bw,
                &pal,
                spec.font_px as f32,
                scale,
                hover_idx,
                hit_boxes,
            );

            let list_top = mid_top + hdr_h + p(8);
            let ic = (spec.icon_px - 16).clamp(20, 28);
            let row_h = p((ic + 10).max(32));
            let ico_px = p(ic);

            let ordered_cats = ordered_all_categories(all_apps, &cfg.all_order);

            enum Row<'a> {
                Cat(String),
                App(&'a DesktopApp),
                LinksHeader,
                Link(&'static NfuaOsLink),
            }
            let mut rows = Vec::new();
            for cat in &ordered_cats {
                rows.push(Row::Cat(cat.clone()));
                if expanded_category == Some(cat.as_str()) {
                    for a in ordered_folder_apps(cat, all_apps, &cfg.folder_order) {
                        rows.push(Row::App(a));
                    }
                }
            }
            rows.push(Row::LinksHeader);
            if expanded_category == Some("NFUA OS Links") {
                for lk in NFUA_OS_LINKS {
                    rows.push(Row::Link(lk));
                }
            }

            let max_vis = ((mid_bottom - list_top) / row_h).max(1) as usize;
            let off = scroll_offset.min(rows.len().saturating_sub(max_vis));
            let row_w = w - pad * 2 - if rows.len() > max_vis { p(12) } else { 0 };
            let mut cy = list_top;

            for r in rows.iter().skip(off).take(max_vis) {
                let hb_idx = hit_boxes.len();
                let is_sel = selected_idx == Some(hb_idx)
                    || (pressed_idx == Some(hb_idx) && hover_idx == Some(hb_idx));
                let is_hov = hover_idx == Some(hb_idx);
                if is_sel {
                    draw_rounded_rect(
                        surface,
                        pad,
                        cy,
                        row_w,
                        row_h - 2,
                        btn_r_px,
                        pal.tile_sel,
                        Some((pal.tile_sel_border, bw)),
                    );
                } else if is_hov {
                    draw_rounded_rect(surface, pad, cy, row_w, row_h - 2, btn_r_px, pal.tile_hover, None);
                }
                match r {
                    Row::Cat(cat) => {
                        let exp = expanded_category == Some(cat.as_str());
                        draw_tree_chevron(surface, (pad + p(8)) as f32, cy, row_h, exp, scale, pal.dim);
                        let ix = pad + p(20);
                        draw_category_icon(
                            surface,
                            icons,
                            cat,
                            &cfg.category_icons,
                            ix,
                            cy + (row_h - ico_px) / 2,
                            ico_px,
                        );
                        let cat_label = i18n::tr_dyn(cat);
                        draw_text_centered_v(
                            surface,
                            engine,
                            ix + ico_px + p(10),
                            cy,
                            row_h,
                            pad + row_w - p(8),
                            cat_label.as_ref(),
                            spec.font_px as f32,
                            scale,
                            FontRole::UiBold,
                            pal.text,
                        );
                        hit_boxes.push(HitBox::new(
                            pad,
                            cy,
                            row_w,
                            row_h,
                            HitAction::ToggleCategory(cat.clone()),
                            HitCursor::Pointer,
                        ));
                    }
                    Row::App(app) => {
                        let ix = pad + p(34);
                        draw_app_icon(
                            surface,
                            icons,
                            engine,
                            &app.icon,
                            &app.name,
                            ix,
                            cy + (row_h - ico_px) / 2,
                            ico_px,
                            scale,
                        );
                        draw_text_centered_v(
                            surface,
                            engine,
                            ix + ico_px + p(10),
                            cy,
                            row_h,
                            pad + row_w - p(8),
                            &app.name,
                            spec.font_px as f32,
                            scale,
                            FontRole::UiRegular,
                            pal.text,
                        );
                        hit_boxes.push(HitBox::new(
                            pad,
                            cy,
                            row_w,
                            row_h,
                            HitAction::LaunchApp(app.id.clone()),
                            HitCursor::Pointer,
                        ));
                    }
                    Row::LinksHeader => {
                        let exp = expanded_category == Some("NFUA OS Links");
                        draw_tree_chevron(surface, (pad + p(8)) as f32, cy, row_h, exp, scale, pal.dim);
                        let ix = pad + p(20);
                        // Strict 90-degree sharp NFUA 3x3 emblem
                        surface.draw_nfua_logo_3x3(ix, cy + (row_h - ico_px) / 2, ico_px);
                        draw_text_centered_v(
                            surface,
                            engine,
                            ix + ico_px + p(10),
                            cy,
                            row_h,
                            pad + row_w - p(8),
                            i18n::tr("NFUA OS Links"),
                            spec.font_px as f32,
                            scale,
                            FontRole::UiBold,
                            pal.text,
                        );
                        hit_boxes.push(HitBox::new(
                            pad,
                            cy,
                            row_w,
                            row_h,
                            HitAction::ToggleCategory("NFUA OS Links".into()),
                            HitCursor::Pointer,
                        ));
                    }
                    Row::Link(link) => {
                        let ix = pad + p(34);
                        draw_link_icon(
                            surface,
                            icons,
                            engine,
                            link,
                            ix,
                            cy + (row_h - ico_px) / 2,
                            ico_px,
                            scale,
                        );
                        draw_text_centered_v(
                            surface,
                            engine,
                            ix + ico_px + p(10),
                            cy,
                            row_h,
                            pad + row_w - p(8),
                            i18n::tr(link.label),
                            spec.font_px as f32,
                            scale,
                            FontRole::UiRegular,
                            pal.text,
                        );
                        hit_boxes.push(HitBox::new(
                            pad,
                            cy,
                            row_w,
                            row_h,
                            HitAction::OpenLink(link.url),
                            HitCursor::Pointer,
                        ));
                    }
                }
                cy += row_h;
            }

            if rows.len() > max_vis {
                let sb_w = p(8).max(6);
                let sb_x = w - pad - sb_w;
                let track_h = (mid_bottom - list_top).max(20);
                let min_hit_w = p(16).max(16);
                if let Some(sb) = VScrollbar::from_counts(
                    sb_x,
                    list_top,
                    sb_w,
                    track_h,
                    max_vis as i32,
                    rows.len() as i32,
                    off as i32,
                    VScrollbar::min_thumb_px(sb_w, track_h).max(p(24)),
                    min_hit_w,
                ) {
                    let sb_idx = hit_boxes.len();
                    let active = dragging_scrollbar || hover_idx == Some(sb_idx);
                    let handle_col = if active {
                        mix_rgb(pal.scroll_handle, pal.text, 0.35)
                    } else {
                        pal.scroll_handle
                    };
                    surface.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
                    draw_rounded_rect(surface, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, p(4) as f32, handle_col, None);
                    hit_boxes.push(HitBox::new(
                        sb.hit_x,
                        sb.track_y,
                        sb.hit_w,
                        sb.track_h,
                        HitAction::Scrollbar,
                        HitCursor::Pointer,
                    ));
                    *out_scrollbar = Some(sb);
                }
            }
        }
        PageMode::Search => {
            let hdr_base = i18n::tr("Search results");
            let hdr_title = if search_hits.is_empty() {
                hdr_base.to_string()
            } else {
                format!("{hdr_base} ({})", search_hits.len())
            };
            draw_text_centered_v(
                surface,
                engine,
                pad + p(2),
                mid_top,
                hdr_h,
                w - pad - p(100),
                &hdr_title,
                spec.header_px as f32,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            draw_back_button(
                surface,
                engine,
                w - pad,
                mid_top,
                hdr_h,
                pill_r_px,
                bw,
                &pal,
                spec.font_px as f32,
                scale,
                hover_idx,
                hit_boxes,
            );

            let list_top = mid_top + hdr_h + p(8);
            let row_h = p(42);
            let grp_h = p(24);
            let ico = p(26);
            let mut cy = list_top;

            if search_hits.is_empty() {
                let no_matches = if i18n::active_locale() == "en" {
                    format!("No matches for \"{search_query}\"")
                } else {
                    format!("{}: \"{search_query}\"", i18n::tr("No matches"))
                };
                draw_text_centered_v(
                    surface,
                    engine,
                    pad + p(6),
                    cy,
                    p(28),
                    w - pad,
                    &no_matches,
                    spec.font_px as f32,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
            } else {
                enum SearchRow<'a> {
                    Header(String),
                    Hit(&'a SearchHit),
                }
                let mut rows: Vec<SearchRow<'_>> = Vec::new();
                let mut i = 0usize;
                while i < search_hits.len() {
                    let g = search_hits[i].group.as_str();
                    let mut end = i + 1;
                    while end < search_hits.len() && search_hits[end].group.as_str() == g {
                        end += 1;
                    }
                    let g_label: Cow<'_, str> = match g {
                        "" => Cow::Borrowed(i18n::tr("Results")),
                        "Settings" => Cow::Borrowed(i18n::t(MsgKey::Settings)),
                        "Files" => Cow::Borrowed(i18n::t(MsgKey::Files)),
                        other => i18n::tr_dyn(other),
                    };
                    rows.push(SearchRow::Header(format!("{g_label} ({})", end - i)));
                    for hit in &search_hits[i..end] {
                        rows.push(SearchRow::Hit(hit));
                    }
                    i = end;
                }

                let max_vis = ((mid_bottom - list_top) / row_h).max(1) as usize;
                let off = scroll_offset.min(rows.len().saturating_sub(max_vis));
                let need_sb = rows.len() > max_vis;
                let row_w = w - pad * 2 - if need_sb { p(12) } else { 0 };

                for row in rows.iter().skip(off) {
                    match row {
                        SearchRow::Header(label) => {
                            if cy + grp_h + row_h > mid_bottom {
                                break;
                            }
                            draw_text_centered_v(
                                surface,
                                engine,
                                pad + p(4),
                                cy,
                                grp_h,
                                pad + row_w - p(8),
                                label,
                                (spec.font_px - 1).max(11) as f32,
                                scale,
                                FontRole::UiBold,
                                pal.dim,
                            );
                            cy += grp_h;
                        }
                        SearchRow::Hit(hit) => {
                            if cy + row_h > mid_bottom {
                                break;
                            }
                            let hb_idx = hit_boxes.len();
                            let is_sel = selected_idx == Some(hb_idx)
                                || (pressed_idx == Some(hb_idx) && hover_idx == Some(hb_idx));
                            let is_hov = hover_idx == Some(hb_idx);
                            if is_sel {
                                draw_rounded_rect(
                                    surface,
                                    pad,
                                    cy,
                                    row_w,
                                    row_h - 2,
                                    btn_r_px,
                                    pal.tile_sel,
                                    Some((pal.tile_sel_border, bw)),
                                );
                            } else if is_hov {
                                draw_rounded_rect(
                                    surface,
                                    pad,
                                    cy,
                                    row_w,
                                    row_h - 2,
                                    btn_r_px,
                                    pal.tile_hover,
                                    None,
                                );
                            }
                            let ix = pad + p(8);
                            draw_app_icon(
                                surface,
                                icons,
                                engine,
                                hit.fallback_icon(),
                                &hit.title,
                                ix,
                                cy + (row_h - ico) / 2,
                                ico,
                                scale,
                            );
                            let tx = ix + ico + p(10);
                            let max_x = pad + row_w - p(8);
                            if hit.subtitle.is_empty() {
                                draw_text_centered_v(
                                    surface,
                                    engine,
                                    tx,
                                    cy,
                                    row_h,
                                    max_x,
                                    &hit.title,
                                    spec.font_px as f32,
                                    scale,
                                    FontRole::UiRegular,
                                    pal.text,
                                );
                            } else {
                                draw_text_centered_v(
                                    surface,
                                    engine,
                                    tx,
                                    cy + p(3),
                                    row_h / 2,
                                    max_x,
                                    &hit.title,
                                    spec.font_px as f32,
                                    scale,
                                    FontRole::UiBold,
                                    pal.text,
                                );
                                draw_text_centered_v(
                                    surface,
                                    engine,
                                    tx,
                                    cy + row_h / 2,
                                    row_h / 2 - p(2),
                                    max_x,
                                    &hit.subtitle,
                                    (spec.font_px - 2).max(10) as f32,
                                    scale,
                                    FontRole::UiRegular,
                                    pal.dim,
                                );
                            }
                            let tip = if !hit.subtitle.is_empty() {
                                format!("{} — {}", hit.title, hit.subtitle)
                            } else {
                                hit.title.clone()
                            };
                            hit_boxes.push(
                                HitBox::new(
                                    pad,
                                    cy,
                                    row_w,
                                    row_h,
                                    HitAction::LaunchSearch((*hit).clone()),
                                    HitCursor::Pointer,
                                )
                                .with_tooltip(tip),
                            );
                            cy += row_h;
                        }
                    }
                }

                if need_sb {
                    let sb_w = p(8).max(6);
                    let sb_x = w - pad - sb_w;
                    let track_h = (mid_bottom - list_top).max(20);
                    let min_hit_w = p(16).max(16);
                    if let Some(sb) = VScrollbar::from_counts(
                        sb_x,
                        list_top,
                        sb_w,
                        track_h,
                        max_vis as i32,
                        rows.len() as i32,
                        off as i32,
                        VScrollbar::min_thumb_px(sb_w, track_h).max(p(24)),
                        min_hit_w,
                    ) {
                        let sb_idx = hit_boxes.len();
                        let active = dragging_scrollbar || hover_idx == Some(sb_idx);
                        let handle_col = if active {
                            mix_rgb(pal.scroll_handle, pal.text, 0.35)
                        } else {
                            pal.scroll_handle
                        };
                        surface.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
                        draw_rounded_rect(
                            surface,
                            sb.track_x,
                            sb.thumb_y,
                            sb.track_w,
                            sb.thumb_h,
                            p(4) as f32,
                            handle_col,
                            None,
                        );
                        hit_boxes.push(HitBox::new(
                            sb.hit_x,
                            sb.track_y,
                            sb.hit_w,
                            sb.track_h,
                            HitAction::Scrollbar,
                            HitCursor::Pointer,
                        ));
                        *out_scrollbar = Some(sb);
                    }
                }
            }
        }
    }

    // 5. Footer Bar (exact `modern_view.py` footer: avatar + username left, 5 vector icon buttons right!)
    if use_glass {
        let sep_col = if pal.dark { (255, 255, 255, 36) } else { (20, 26, 36, 36) };
        let ft_tint = if pal.dark { (8, 12, 20, 74) } else { (255, 255, 255, 92) };
        glass::blend_rect_rgba(surface, 0, body_bottom, w, 1, sep_col);
        glass::blend_rect_rgba(surface, 0, body_bottom + 1, w, footer_h, ft_tint);
    } else {
        surface.fill_rect(0, body_bottom, w, 1, pal.sep);
        surface.fill_rect(0, body_bottom + 1, w, footer_h, pal.footer_bg);
    }

    // Precompute right-aligned footer buttons start X so long usernames NEVER overlap them!
    let btn_sz = p((spec.footer_h - 10).min(36));
    let btn_y = body_bottom + 1 + (footer_h - btn_sz) / 2;
    let btn_gap = p(6);
    let glyph_px = p(18);
    let footer_btns = [
        (ModernGlyph::Pc, i18n::tr("My PC"), HitAction::RightItem("My PC".into())),
        (ModernGlyph::Downloads, i18n::t(MsgKey::Downloads), HitAction::RightItem("Downloads".into())),
        (ModernGlyph::Documents, i18n::t(MsgKey::Documents), HitAction::RightItem("Documents".into())),
        (ModernGlyph::Settings, i18n::t(MsgKey::Settings), HitAction::RightItem("Settings".into())),
        (ModernGlyph::Power, i18n::t(MsgKey::Power), HitAction::PowerMenu),
    ];
    let total_btns_w = (footer_btns.len() as i32) * btn_sz + ((footer_btns.len() as i32 - 1) * btn_gap);
    let mut bx = w - pad - total_btns_w;

    let user_raw = display_user_raw();
    let av = p(28);
    let user_tw = engine
        .as_mut()
        .map(|e| e.measure_width(&user_raw, spec.font_px as f32, scale, FontRole::UiRegular))
        .unwrap_or(p(60));
    let acc_h = p(36).min(footer_h - p(8));
    let acc_x = pad;
    let max_acc_w = (bx - p(8) - acc_x).max(p(6) + av + p(6));
    let acc_w = (p(6) + av + p(8) + user_tw + p(10)).min(max_acc_w);
    let acc_y = body_bottom + 1 + (footer_h - acc_h) / 2;
    let acc_idx = hit_boxes.len();
    if pressed_idx == Some(acc_idx) && hover_idx == Some(acc_idx) && open_folder_id.is_none() {
        draw_rounded_rect(surface, acc_x, acc_y, acc_w, acc_h, btn_r_px, pal.tile_sel, Some((pal.tile_sel_border, bw)));
    } else if hover_idx == Some(acc_idx) && open_folder_id.is_none() {
        draw_rounded_rect(surface, acc_x, acc_y, acc_w, acc_h, btn_r_px, pal.tile_hover, None);
    }
    draw_user_avatar(
        surface,
        engine,
        &user_raw,
        acc_x + p(6),
        acc_y + (acc_h - av) / 2,
        av,
        scale,
        pal.accent,
        pal.dark,
    );
    draw_text_centered_v(
        surface,
        engine,
        acc_x + p(6) + av + p(8),
        acc_y,
        acc_h,
        acc_x + acc_w - p(6),
        &user_raw,
        spec.font_px as f32,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    hit_boxes.push(
        HitBox::new(
            acc_x,
            acc_y,
            acc_w,
            acc_h,
            HitAction::AccountButton,
            HitCursor::Pointer,
        )
        .with_tooltip(format!("{} ({})", i18n::tr("Open user folder"), user_raw)),
    );

    // Five footer shortcut buttons (right-aligned, transparent bg, tile_hover on hover)
    for (glyph, tip_label, act) in footer_btns {
        let hb_idx = hit_boxes.len();
        let is_power_hot = matches!(act, HitAction::PowerMenu) && power_flyout_open;
        if pressed_idx == Some(hb_idx) && hover_idx == Some(hb_idx) && open_folder_id.is_none() {
            draw_rounded_rect(surface, bx, btn_y, btn_sz, btn_sz, btn_r_px, pal.tile_sel, Some((pal.tile_sel_border, bw)));
        } else if (hover_idx == Some(hb_idx) || is_power_hot) && open_folder_id.is_none() {
            draw_rounded_rect(surface, bx, btn_y, btn_sz, btn_sz, btn_r_px, pal.tile_hover, None);
        }
        draw_modern_glyph(
            surface,
            bx + (btn_sz - glyph_px) / 2,
            btn_y + (btn_sz - glyph_px) / 2,
            glyph_px,
            glyph,
            pal.text,
        );
        hit_boxes.push(
            HitBox::new(bx, btn_y, btn_sz, btn_sz, act, HitCursor::Pointer).with_tooltip(tip_label),
        );
        bx += btn_sz + btn_gap;
    }

    // 6. Inline Folder Popover (`FolderOverlay`) when a pinned folder is open!
    if let Some(fid) = open_folder_id {
        if let Some(ModernTileEntry::Folder { id, name, app_ids }) = tiles
            .iter()
            .find(|t| matches!(t, ModernTileEntry::Folder { id, .. } if id == fid))
        {
            // Clear underlying hit boxes so only the overlay (and scrim close) receives clicks!
            hit_boxes.clear();

            // Scrim over middle host
            surface.blend_rect(
                pad,
                mid_top,
                w - pad * 2,
                (mid_bottom - mid_top).max(1),
                (0, 0, 0),
                pal.overlay_scrim_alpha,
            );

            let cols = if app_ids.len() > 6 { 4usize } else { 3usize };
            let rows = app_ids.len().div_ceil(cols).max(1);
            let f_tile_w = p((spec.icon_px + 48).max(84));
            let f_tile_h = p(spec.tile_h);
            let f_gap = p(6);
            let want_w = (cols as i32) * f_tile_w + ((cols as i32 - 1).max(0)) * f_gap + p(38);
            let vis_r = rows.min(3) as i32;
            let want_h = vis_r * f_tile_h + (vis_r - 1).max(0) * f_gap + p(76);
            let cw = want_w.max(p(300)).min((w - pad * 2 - p(16)).max(p(300)));
            let ch = want_h.max(p(180)).min((mid_bottom - mid_top - p(16)).max(p(180)));
            let cx = (w - cw) / 2;
            let cy = mid_top + ((mid_bottom - mid_top - ch) / 2).max(0);
            let card_r = if let Some(t) = c6_tok {
                ModernTokens::radius_px(t.r_card, cw, ch, scale) as f32
            } else if cr > 0 {
                cr.min(10) as f32 * scale
            } else {
                0.0
            };

            // Scrim click-outside close hit boxes (4 strips around card); folder overlay disables bg scrollbar
            *out_scrollbar = None;
            hit_boxes.push(HitBox::new(0, 0, w, cy, HitAction::CloseFolder, HitCursor::Arrow));
            hit_boxes.push(HitBox::new(0, cy + ch, w, h - (cy + ch), HitAction::CloseFolder, HitCursor::Arrow));
            hit_boxes.push(HitBox::new(0, cy, cx, ch, HitAction::CloseFolder, HitCursor::Arrow));
            hit_boxes.push(HitBox::new(cx + cw, cy, w - (cx + cw), ch, HitAction::CloseFolder, HitCursor::Arrow));

            draw_rounded_rect(
                surface,
                cx,
                cy,
                cw,
                ch,
                card_r,
                pal.overlay_bg,
                Some((pal.overlay_border, bw)),
            );

            // Overlay header: editable folder name + Ungroup + ×
            let hx = cx + p(16);
            let hy = cy + p(14);
            let hh = p(28);
            let close_w = p(28);
            let close_x = cx + cw - p(16) - close_w;
            let ung_lbl = i18n::tr("Ungroup");
            let ung_tw = engine
                .as_mut()
                .map(|e| e.measure_width(ung_lbl, spec.font_px as f32, scale, FontRole::UiRegular))
                .unwrap_or(p(56));
            let ung_w = (ung_tw + p(20)).max(p(76)).min((cw - p(96)).max(p(76)));
            let ung_x = close_x - p(8) - ung_w;
            let name_w = (ung_x - p(8) - hx).max(p(80));

            let name_bg = if renaming_folder { pal.search_bg } else { pal.overlay_bg };
            let name_bd = if renaming_folder { Some((pal.search_focus, bw)) } else { None };
            draw_rounded_rect(surface, hx, hy, name_w, hh, btn_r_px, name_bg, name_bd);
            let shown_name = if renaming_folder {
                format!("{folder_rename_buf}|")
            } else {
                name.clone()
            };
            draw_text_centered_v(
                surface,
                engine,
                hx + p(6),
                hy,
                hh,
                hx + name_w - p(6),
                &shown_name,
                spec.header_px as f32,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            hit_boxes.push(HitBox::new(
                hx,
                hy,
                name_w,
                hh,
                HitAction::FocusFolderRename,
                HitCursor::Text,
            ));

            let ung_idx = hit_boxes.len();
            let ung_bg = if pressed_idx == Some(ung_idx) && hover_idx == Some(ung_idx) {
                pal.tile_sel
            } else if hover_idx == Some(ung_idx) {
                pal.btn_hover
            } else {
                pal.btn_bg
            };
            draw_rounded_rect(surface, ung_x, hy, ung_w, hh, pill_r_px, ung_bg, Some((pal.btn_border, bw)));
            draw_text_centered_hv(
                surface,
                engine,
                ung_x,
                hy,
                ung_w,
                hh,
                ung_lbl,
                spec.font_px as f32,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            hit_boxes.push(HitBox::new(
                ung_x,
                hy,
                ung_w,
                hh,
                HitAction::UngroupFolder(id.clone()),
                HitCursor::Pointer,
            ));

            let cl_idx = hit_boxes.len();
            let cl_bg = if pressed_idx == Some(cl_idx) && hover_idx == Some(cl_idx) {
                pal.tile_sel
            } else if hover_idx == Some(cl_idx) {
                pal.btn_hover
            } else {
                pal.btn_bg
            };
            draw_rounded_rect(surface, close_x, hy, close_w, hh, pill_r_px, cl_bg, Some((pal.btn_border, bw)));
            draw_text_centered_hv(
                surface,
                engine,
                close_x,
                hy,
                close_w,
                hh,
                "\u{00d7}",
                (spec.font_px + 2) as f32,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            hit_boxes.push(HitBox::new(
                close_x,
                hy,
                close_w,
                hh,
                HitAction::CloseFolder,
                HitCursor::Pointer,
            ));

            // Folder app grid
            let fg_y = hy + hh + p(10);
            let icon_px = p(spec.icon_px);
            let tile_rad = if let Some(t) = c6_tok {
                ModernTokens::radius_px(t.r_tile, f_tile_w, f_tile_h, scale) as f32
            } else if cr > 0 {
                cr.min(6) as f32 * scale
            } else {
                0.0
            };
            for (idx, aid) in app_ids.iter().enumerate() {
                let r = idx / cols;
                let c = idx % cols;
                let tx = hx + (c as i32) * (f_tile_w + f_gap);
                let ty = fg_y + (r as i32) * (f_tile_h + f_gap);
                if ty + f_tile_h > cy + ch - p(8) {
                    break;
                }
                let hb_idx = hit_boxes.len();
                if selected_idx == Some(hb_idx)
                    || (pressed_idx == Some(hb_idx) && hover_idx == Some(hb_idx))
                {
                    draw_rounded_rect(
                        surface,
                        tx + 2,
                        ty + 2,
                        f_tile_w - 4,
                        f_tile_h - 4,
                        tile_rad,
                        pal.tile_sel,
                        Some((pal.tile_sel_border, bw)),
                    );
                } else if hover_idx == Some(hb_idx) {
                    draw_rounded_rect(
                        surface,
                        tx + 2,
                        ty + 2,
                        f_tile_w - 4,
                        f_tile_h - 4,
                        tile_rad,
                        pal.tile_hover,
                        None,
                    );
                }
                let (aname, aicon) = apps_by_id
                    .get(aid.as_str())
                    .map(|a| (a.name.as_str(), a.icon.as_str()))
                    .unwrap_or((aid.as_str(), ""));
                let top_pad = ((f_tile_h - icon_px - p(spec.label_px * 2 + 10)) / 2).max(p(6));
                let ix = tx + (f_tile_w - icon_px) / 2;
                let iy = ty + top_pad;
                draw_app_icon(surface, icons, engine, aicon, aname, ix, iy, icon_px, scale);
                draw_two_line_tile_label(
                    surface,
                    engine,
                    tx,
                    iy + icon_px + p(5),
                    f_tile_w,
                    aname,
                    spec.label_px as f32,
                    scale,
                    pal.text,
                );
                let mut hb = HitBox::new(
                    tx,
                    ty,
                    f_tile_w,
                    f_tile_h,
                    HitAction::LaunchApp(aid.clone()),
                    HitCursor::Pointer,
                );
                hb.folder_id = Some(id.clone());
                hit_boxes.push(hb);
            }
        }
    }

    // 6b. Crisp Hover Tooltip Pill for Modern tiles / footer buttons / recent items
    // Never draw a tooltip pill under an open Power popup (it peeked out past the popup edge).
    let active_tooltip = if power_flyout_open { None } else { active_tooltip };
    if let Some((tip_idx, tip_text)) = active_tooltip {
        if let Some(hb) = hit_boxes.get(tip_idx) {
            let tip_f = (spec.font_px as f32 - 1.0).max(10.0);
            let tw = engine
                .as_mut()
                .map(|e| e.measure_width(tip_text, tip_f, scale, FontRole::UiRegular))
                .unwrap_or_else(|| (tip_text.chars().count() as i32 * p(6)).max(p(40)));
            let tpad_x = p(8);
            let box_w = (tw + tpad_x * 2).min(w - p(16)).max(p(32));
            let box_h = p(24);
            let margin = p(8);
            let box_x = (hb.x + (hb.w - box_w) / 2).clamp(margin, (w - box_w - margin).max(margin));
            let box_y = if hb.y - box_h - p(4) >= margin {
                hb.y - box_h - p(4)
            } else {
                (hb.y + hb.h + p(4)).min((h - box_h - margin).max(margin))
            };
            let tip_bg = pal.tip_bg;
            let tip_bd = pal.tip_border;
            let tip_r = if is_c6 {
                ModernTokens::radius_px(8, box_w, box_h, scale) as f32
            } else if cr > 0 {
                p(4) as f32
            } else {
                0.0
            };
            draw_rounded_rect(surface, box_x, box_y, box_w, box_h, tip_r, tip_bg, Some((tip_bd, bw)));
            draw_text_centered_v(
                surface,
                engine,
                box_x + tpad_x,
                box_y,
                box_h,
                box_x + box_w - tpad_x,
                tip_text,
                tip_f,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }
    }

    // 7. Clean outer corner masking (matches X11 SHAPE 14 lpx corners in --shot PNGs too),
    // subtle top specular highlight, and crisp 1px rounded outer border (skipped when glass
    // is active so PopupGlassCache's single G2 Fresnel rim & smooth AA corners shine cleanly!).
    if !use_glass && is_c6 && cr_px > 0.5 {
        let outer = if pal.dark {
            mix_rgb(pal.bg, (0, 0, 0), 0.55)
        } else {
            mix_rgb(pal.bg, (0, 0, 0), 0.08)
        };
        let ri = cr_px.ceil() as i32;
        let sw = surface.width() as i32;
        let sh = surface.height() as i32;
        let dst = surface.pixels_mut();
        let corners = [
            (0, 0, cr_px, cr_px),
            (w - ri, 0, w as f32 - cr_px, cr_px),
            (0, h - ri, cr_px, h as f32 - cr_px),
            (w - ri, h - ri, w as f32 - cr_px, h as f32 - cr_px),
        ];
        for (bx, by, cx, cy) in corners {
            for py in by..(by + ri) {
                if py < 0 || py >= sh {
                    continue;
                }
                let dy = py as f32 + 0.5 - cy;
                for px in bx..(bx + ri) {
                    if px < 0 || px >= sw {
                        continue;
                    }
                    let dx = px as f32 + 0.5 - cx;
                    let dist = (dx * dx + dy * dy).sqrt();
                    if dist > cr_px {
                        let off = ((py * sw + px) as usize) * 4;
                        dst[off] = outer.2;
                        dst[off + 1] = outer.1;
                        dst[off + 2] = outer.0;
                        dst[off + 3] = 255;
                    }
                }
            }
        }
    }
    if !use_glass {
        if let Some(spec_col) = pal.top_specular {
            let inset = cr_px.ceil() as i32;
            let line_w = (w - inset * 2).max(0);
            let top_y = bw.round().max(1.0) as i32;
            if line_w > 0 {
                surface.fill_rect(inset, top_y, line_w, 1, spec_col);
            }
        }
        draw_rounded_border_only(surface, 0, 0, w, h, cr_px, pal.border, bw);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_back_button(
    surface: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    right_x: i32,
    y: i32,
    h: i32,
    rad: f32,
    bw: f32,
    pal: &ModernPalette,
    font_px: f32,
    scale: f32,
    hover_idx: Option<usize>,
    hit_boxes: &mut Vec<HitBox>,
) {
    let p = |v: i32| (v as f32 * scale).round() as i32;
    let lbl = i18n::t(MsgKey::Back);
    let tw = engine
        .as_mut()
        .map(|e| e.measure_width(lbl, font_px, scale, FontRole::UiRegular))
        .unwrap_or(p(36));
    let w = tw + p(28);
    let x = right_x - w;
    let idx = hit_boxes.len();
    let bg = if hover_idx == Some(idx) {
        pal.btn_hover
    } else {
        pal.btn_bg
    };
    draw_rounded_rect(surface, x, y, w, h, rad, bg, Some((pal.btn_border, bw)));
    draw_triangle(
        surface,
        (x + p(9)) as f32,
        y as f32 + h as f32 * 0.5,
        false,
        3.0 * scale,
        pal.text,
    );
    draw_text_centered_v(
        surface,
        engine,
        x + p(17),
        y,
        h,
        x + w - p(6),
        lbl,
        font_px,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    hit_boxes.push(HitBox::new(x, y, w, h, HitAction::ToggleAllPrograms, HitCursor::Pointer));
}

#[allow(clippy::too_many_arguments)]
fn draw_two_line_tile_label(
    surface: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    tx: i32,
    ty: i32,
    tile_w: i32,
    label: &str,
    label_px: f32,
    scale: f32,
    color: Rgb,
) {
    let Some(ref mut eng) = engine else {
        return;
    };
    let max_w = (tile_w - (8.0 * scale).round() as i32).max(24);
    let lines = elide_two_lines(eng, label, max_w, label_px, scale, FontRole::UiRegular);
    let (asc, _desc, lh) = eng.line_metrics(label_px, scale, FontRole::UiRegular);
    for (idx, line) in lines.iter().take(2).enumerate() {
        let tw = eng.measure_width(line, label_px, scale, FontRole::UiRegular);
        let lx = tx + (tile_w - tw) / 2;
        let baseline = ty + (idx as i32) * lh + asc;
        surface.draw_text(
            eng,
            lx,
            baseline,
            tx + tile_w - 4,
            line,
            label_px,
            scale,
            FontRole::UiRegular,
            color,
        );
    }
}

/// All apps tree node marker: right-pointing when collapsed, down-pointing when expanded.
fn draw_tree_chevron(
    surface: &mut ShmSurface,
    x: f32,
    row_y: i32,
    row_h: i32,
    expanded: bool,
    scale: f32,
    color: Rgb,
) {
    let cy = row_y as f32 + row_h as f32 * 0.5;
    if expanded {
        draw_triangle_down(surface, x, cy, 3.5 * scale, color);
    } else {
        draw_triangle(surface, x, cy, true, 3.5 * scale, color);
    }
}
