//! Exact 1:1 Classic 2-Column Start Menu renderer (Dark + Light + Black left-pane modes).

use std::borrow::Cow;

use nfua_common_rs::glass::{self, PopupGlassCache};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, UiStyle};

use crate::catalog::{
    app_has_sub, ordered_all_categories, ordered_folder_apps, DesktopApp, IconCache, NfuaOsLink,
    Rgb, SearchHit, NFUA_OS_LINKS,
};
use crate::flyout::FlyoutKind;
use crate::gfx::{
    blend_rgb, draw_app_icon, draw_category_icon, draw_classic_magnifier, draw_link_icon,
    draw_rgb_stops_vgradient, draw_rounded_border_only, draw_rounded_rect, draw_search_input_text,
    draw_stops_vgradient, draw_text_centered_hv, draw_text_centered_v, draw_triangle,
    draw_vertical_gradient, SearchTextMetrics,
};
use crate::settings::{display_user_raw, MenuSettings};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageMode {
    Home,
    AllPrograms,
    Search,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitCursor {
    Arrow,
    Pointer,
    Text,
}

#[derive(Debug, Clone)]
pub enum HitAction {
    LaunchApp(String),
    LaunchSearch(SearchHit),
    OpenRecentFile(String),
    ToggleAllPrograms,
    ToggleFullGrid,
    ToggleCategory(String),
    OpenLink(&'static str),
    OpenFolder(String),
    CloseFolder,
    UngroupFolder(String),
    FocusFolderRename,
    RightItem(String),
    RecentItemsMenu,
    ControlPanelMenu,
    PowerMain,
    PowerMenu,
    FocusSearch,
    AccountButton,
    Scrollbar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListRowKind {
    /// Classic Home pinned app row (0-based index among visible pinned apps)
    PinnedApp(usize),
    /// Classic Home recent (unpinned) app row
    RecentApp,
    /// Classic All Programs movable category row (0-based index in ordered categories)
    AllCategory(usize),
}

#[derive(Debug, Clone, Default)]
pub struct ClassicDragVisual {
    /// App id currently being dragged on Classic Home
    pub dragging_app_id: Option<String>,
    /// Category name currently being dragged on Classic All Programs
    pub dragging_category: Option<String>,
    /// Visible pinned insertion slot `0..=visible_pinned_count` on Classic Home
    pub pin_insert_before: Option<usize>,
    /// Ordered category insertion slot `0..=ordered_cats.len()` on Classic All Programs
    pub cat_insert_before: Option<usize>,
}

impl ClassicDragVisual {
    pub fn is_active(&self) -> bool {
        self.dragging_app_id.is_some() || self.dragging_category.is_some()
    }
}

#[derive(Debug, Clone)]
pub struct HitBox {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub action: HitAction,
    pub cursor: HitCursor,
    /// Optional tile index on Modern Pinned Grid for drag-reorder/group
    pub tile_idx: Option<usize>,
    /// Optional Classic list row classification for drag-reorder / drag-to-pin
    pub list_row: Option<ListRowKind>,
    /// Optional folder id when inside FolderOverlay
    pub folder_id: Option<String>,
    /// Optional hover tooltip text (Modern tiles, footer icons, recent files)
    pub tooltip: Option<String>,
}

impl HitBox {
    pub fn new(x: i32, y: i32, w: i32, h: i32, action: HitAction, cursor: HitCursor) -> Self {
        Self {
            x,
            y,
            w,
            h,
            action,
            cursor,
            tile_idx: None,
            list_row: None,
            folder_id: None,
            tooltip: None,
        }
    }

    pub fn with_tooltip(mut self, tip: impl Into<String>) -> Self {
        let s = tip.into();
        if !s.is_empty() {
            self.tooltip = Some(s);
        }
        self
    }

    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Clone, Copy)]
pub struct ClassicPalette {
    pub is_light_left: bool,
    pub accent: Rgb,
    pub left_bg: Rgb,
    pub left_text: Rgb,
    pub left_dim: Rgb,
    pub left_arrow: Rgb,
    pub left_line: Rgb,
    pub left_border: Rgb,
    pub left_sel: Rgb,
    pub left_sel_border: Rgb,
    pub dragline: Rgb,
    pub hl_top: Rgb,
    pub hl_bottom: Rgb,
    pub hl_border: Rgb,
    pub field_bg: Rgb,
    pub field_text: Rgb,
    pub field_dk: Rgb,
    pub field_lt: Rgb,
    pub field_focus: Option<Rgb>,
    pub field_placeholder: Rgb,
    pub ring: Rgb,
    pub glyph_handle: Rgb,
    pub band: Option<(Rgb, Rgb)>,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hot: Rgb,
    pub search_hdr: Rgb,
    pub right_bg: Rgb,
    pub right_text: Rgb,
    pub right_hot: Rgb,
    pub right_hot_border: Rgb,
    pub right_sep: Rgb,
    pub small_arrow: Rgb,
    pub frame_out: Rgb,
    pub frame_in: Rgb,
    pub pane_rim: Rgb,
    pub btn_stops: [(f32, u8); 4],
    pub btn_hot_stops: [(f32, u8); 4],
    pub btn_rgb_stops: Option<[(f32, Rgb); 4]>,
    pub btn_hot_rgb_stops: Option<[(f32, Rgb); 4]>,
    pub btn_side: Rgb,
    pub btn_side_hot: Rgb,
    pub btn_top: Rgb,
    pub btn_top_hot: Rgb,
    pub btn_bottom: Rgb,
    pub btn_box: Rgb,
    pub flyout_right_bg: Rgb,
    pub flyout_right_border: Rgb,
    pub flyout_right_fg: Rgb,
    pub flyout_right_dis: Rgb,
    pub flyout_right_sep: Rgb,
    pub flyout_right_sel: Rgb,
    pub flyout_right_sel_border: Rgb,
    pub flyout_left_border: Rgb,
    pub flyout_left_dis: Rgb,
}

#[cfg(test)]
pub fn build_classic_palette(mode: ThemeMode, left_setting: &str, accent: Rgb) -> ClassicPalette {
    build_classic_palette_with_tokens(mode, left_setting, accent, None)
}

pub fn build_classic_palette_with_tokens(
    mode: ThemeMode,
    left_setting: &str,
    accent: Rgb,
    tokens: Option<&ModernTokens>,
) -> ClassicPalette {
    let dark_shell = mode == ThemeMode::Dark;
    let left_mode = match left_setting {
        "light" => "light",
        "dark" => "dark",
        "black" => "black",
        _ => {
            if dark_shell {
                "dark"
            } else {
                "light"
            }
        }
    };

    let (
        is_light_left,
        left_bg,
        left_text,
        left_dim,
        left_arrow,
        left_line,
        left_border,
        left_sel,
        left_sel_border,
        dragline,
        field_bg,
        field_text,
        field_dk,
        field_lt,
        field_focus,
        field_placeholder,
        ring,
        glyph_handle,
        band,
    ) = match left_mode {
        "light" => (
            true,
            (0xff, 0xff, 0xff),
            (0x14, 0x14, 0x14),
            (0x60, 0x60, 0x60),
            (0x46, 0x46, 0x46),
            (0xc3, 0xdc, 0xf6),
            (0x3a, 0x3a, 0x3a),
            (0xd3, 0xe5, 0xfa),
            (0x7d, 0xa2, 0xce),
            (0x3a, 0x7b, 0xd5),
            (0xff, 0xff, 0xff),
            (0x14, 0x14, 0x14),
            (0x64, 0x64, 0x64),
            (0x93, 0x93, 0x93),
            None,
            (0x6d, 0x6d, 0x6d),
            (0x1c, 0x83, 0xc9),
            (0x21, 0x4c, 0x8d),
            Some(((0xcc, 0xd9, 0xea), (0xf1, 0xf5, 0xfb))),
        ),
        "black" => (
            false,
            (0x00, 0x00, 0x00),
            (0xff, 0xff, 0xff),
            (0xc8, 0xc8, 0xc8),
            (0xff, 0xff, 0xff),
            (0x3a, 0x3a, 0x3a),
            (0x4a, 0x4a, 0x4a),
            (0x2b, 0x2b, 0x2b),
            (0x6a, 0x6a, 0x6a),
            (0xff, 0xff, 0xff),
            (0x00, 0x00, 0x00),
            (0xff, 0xff, 0xff),
            (0x6a, 0x6a, 0x6a),
            (0x6a, 0x6a, 0x6a),
            None,
            (0xcd, 0xcd, 0xcd),
            (0xff, 0xff, 0xff),
            (0xff, 0xff, 0xff),
            None,
        ),
        _ => {
            let safe_accent = theme::ensure_visible_on_bg(accent, (0x2b, 0x2b, 0x2b), 3.5);
            (
                false,
                (0x2b, 0x2b, 0x2b),
                (0xff, 0xff, 0xff),
                (0xb9, 0xb9, 0xb9),
                (0xd6, 0xd6, 0xd6),
                (0x3d, 0x3d, 0x3d),
                (0x46, 0x46, 0x46),
                blend_rgb(safe_accent, (0x2b, 0x2b, 0x2b), 0.25),
                blend_rgb(safe_accent, (0x2b, 0x2b, 0x2b), 0.75),
                blend_rgb((0xff, 0xff, 0xff), safe_accent, 0.30),
                (0x1f, 0x1f, 0x1f),
                (0xff, 0xff, 0xff),
                (0x6b, 0x6b, 0x6b),
                (0x6b, 0x6b, 0x6b),
                Some(blend_rgb((0xff, 0xff, 0xff), safe_accent, 0.15)),
                (0xa9, 0xa9, 0xa9),
                (0xd6, 0xd6, 0xd6),
                (0xd6, 0xd6, 0xd6),
                None,
            )
        }
    };

    let mut pal = if dark_shell {
        ClassicPalette {
            is_light_left,
            accent,
            left_bg,
            left_text,
            left_dim,
            left_arrow,
            left_line,
            left_border,
            left_sel,
            left_sel_border,
            dragline,
            hl_top: (0xec, 0xf4, 0xfd),
            hl_bottom: (0xd3, 0xe5, 0xfa),
            hl_border: (0x7d, 0xa2, 0xce),
            field_bg,
            field_text,
            field_dk,
            field_lt,
            field_focus,
            field_placeholder,
            ring,
            glyph_handle,
            band,
            scroll_track: if is_light_left { (0xf0, 0xf0, 0xf0) } else { left_bg },
            scroll_handle: if is_light_left { (0xcd, 0xcd, 0xcd) } else { (0x4f, 0x4f, 0x4f) },
            scroll_handle_hot: if is_light_left { (0x98, 0x98, 0x98) } else { (0x7a, 0x7a, 0x7a) },
            search_hdr: if is_light_left { (0x1e, 0x32, 0x87) } else { left_dim },
            right_bg: (0x22, 0x22, 0x22),
            right_text: (0xff, 0xff, 0xff),
            right_hot: (0x11, 0x11, 0x11),
            right_hot_border: (0x96, 0x96, 0x96),
            right_sep: (0x70, 0x70, 0x70),
            small_arrow: (0xe6, 0xe6, 0xe6),
            frame_out: (0x12, 0x12, 0x12),
            frame_in: (0x61, 0x61, 0x61),
            pane_rim: (0x7c, 0x7c, 0x7c),
            btn_stops: [(0.0, 80), (0.06, 63), (0.55, 24), (1.0, 27)],
            btn_hot_stops: [(0.0, 120), (0.06, 96), (0.55, 52), (1.0, 58)],
            btn_rgb_stops: None,
            btn_hot_rgb_stops: None,
            btn_side: (0x57, 0x57, 0x57),
            btn_side_hot: (0x96, 0x96, 0x96),
            btn_top: (0x8a, 0x8a, 0x8a),
            btn_top_hot: (0xbe, 0xbe, 0xbe),
            btn_bottom: (0x3c, 0x3c, 0x3c),
            btn_box: (0x14, 0x14, 0x14),
            flyout_right_bg: (0x23, 0x23, 0x23),
            flyout_right_border: (0x5a, 0x5a, 0x5a),
            flyout_right_fg: (0xff, 0xff, 0xff),
            flyout_right_dis: (0x8a, 0x8a, 0x8a),
            flyout_right_sep: (0x3c, 0x3c, 0x3c),
            flyout_right_sel: (0x38, 0x38, 0x38),
            flyout_right_sel_border: (0x7a, 0x7a, 0x7a),
            flyout_left_border: if is_light_left {
                (0x97, 0x97, 0x97)
            } else if left_mode == "black" {
                (0xa0, 0xa0, 0xa0)
            } else {
                (0x4a, 0x4a, 0x4a)
            },
            flyout_left_dis: if is_light_left { (0x8a, 0x8a, 0x8a) } else { (0x9a, 0x9a, 0x9a) },
        }
    } else {
        ClassicPalette {
            is_light_left,
            accent,
            left_bg,
            left_text,
            left_dim,
            left_arrow,
            left_line,
            left_border,
            left_sel,
            left_sel_border,
            dragline,
            hl_top: (0xec, 0xf4, 0xfd),
            hl_bottom: (0xd3, 0xe5, 0xfa),
            hl_border: (0x7d, 0xa2, 0xce),
            field_bg,
            field_text,
            field_dk,
            field_lt,
            field_focus,
            field_placeholder,
            ring,
            glyph_handle,
            band,
            scroll_track: if is_light_left { (0xf0, 0xf0, 0xf0) } else { left_bg },
            scroll_handle: if is_light_left { (0xcd, 0xcd, 0xcd) } else { (0x4f, 0x4f, 0x4f) },
            scroll_handle_hot: if is_light_left { (0x98, 0x98, 0x98) } else { (0x7a, 0x7a, 0x7a) },
            search_hdr: if is_light_left { (0x1e, 0x32, 0x87) } else { left_dim },
            right_bg: (0xe6, 0xe6, 0xe6),
            right_text: (0x00, 0x00, 0x00),
            right_hot: (0xcc, 0xe8, 0xff),
            right_hot_border: (0x99, 0xd1, 0xff),
            right_sep: (0xb4, 0xb4, 0xb4),
            small_arrow: (0x30, 0x30, 0x30),
            frame_out: (0x8a, 0x8a, 0x8a),
            frame_in: (0xff, 0xff, 0xff),
            pane_rim: (0xc0, 0xc0, 0xc0),
            btn_stops: [(0.0, 252), (0.06, 245), (0.55, 230), (1.0, 224)],
            btn_hot_stops: [(0.0, 236), (0.06, 228), (0.55, 208), (1.0, 212)],
            btn_rgb_stops: None,
            btn_hot_rgb_stops: None,
            btn_side: (0xad, 0xad, 0xad),
            btn_side_hot: (0x7a, 0x7a, 0x7a),
            btn_top: (0xff, 0xff, 0xff),
            btn_top_hot: (0xf0, 0xf0, 0xf0),
            btn_bottom: (0xbc, 0xbc, 0xbc),
            btn_box: (0x7a, 0x7a, 0x7a),
            flyout_right_bg: (0xff, 0xff, 0xff),
            flyout_right_border: (0x97, 0x97, 0x97),
            flyout_right_fg: (0x00, 0x00, 0x00),
            flyout_right_dis: (0x6d, 0x6d, 0x6d),
            flyout_right_sep: (0xd0, 0xd0, 0xd0),
            flyout_right_sel: (0xcc, 0xe8, 0xff),
            flyout_right_sel_border: (0x99, 0xd1, 0xff),
            flyout_left_border: if is_light_left {
                (0x97, 0x97, 0x97)
            } else if left_mode == "black" {
                (0xa0, 0xa0, 0xa0)
            } else {
                (0x4a, 0x4a, 0x4a)
            },
            flyout_left_dis: if is_light_left { (0x8a, 0x8a, 0x8a) } else { (0x9a, 0x9a, 0x9a) },
        }
    };

    if let Some(tok) = tokens {
        // Right pane, power button, outer chrome, and flyouts always adopt the 1-click theme.
        let r_bg = if tok.is_light { tok.sidebar } else { tok.canvas };
        let (btn_norm, btn_hot) = if tok.is_light {
            (
                [
                    (0.0, mix_rgb(tok.card, (0xff, 0xff, 0xff), 0.35)),
                    (0.06, tok.card),
                    (0.55, tok.card2),
                    (1.0, mix_rgb(tok.card2, tok.sidebar, 0.45)),
                ],
                [
                    (0.0, mix_rgb(tok.card, tok.accent, 0.12)),
                    (0.06, mix_rgb(tok.card2, tok.accent, 0.18)),
                    (0.55, mix_rgb(tok.hover, tok.accent, 0.22)),
                    (1.0, mix_rgb(tok.hover, tok.accent, 0.16)),
                ],
            )
        } else {
            (
                [
                    (0.0, tok.card2),
                    (0.06, mix_rgb(tok.card2, tok.card, 0.40)),
                    (0.55, tok.canvas),
                    (1.0, mix_rgb(tok.canvas, tok.card, 0.35)),
                ],
                [
                    (0.0, mix_rgb(tok.hover, tok.accent, 0.18)),
                    (0.06, tok.hover),
                    (0.55, tok.card2),
                    (1.0, mix_rgb(tok.card2, tok.accent, 0.12)),
                ],
            )
        };
        let mut r_text = theme::ensure_visible_on_bg(tok.text, r_bg, 4.5);
        for (_, btn_col) in [&btn_norm[1], &btn_norm[2], &btn_hot[2]] {
            if theme::contrast_ratio_rgb(r_text, *btn_col) < 4.5 {
                r_text = theme::ensure_visible_on_bg(r_text, *btn_col, 4.5);
            }
        }
        pal.right_bg = r_bg;
        pal.right_text = r_text;
        pal.right_hot = if tok.is_light {
            mix_rgb(r_bg, tok.accent, 0.16)
        } else {
            tok.hover
        };
        pal.right_hot_border = mix_rgb(r_bg, tok.accent, 0.55);
        pal.right_sep = tok.border;
        pal.small_arrow = r_text;
        pal.frame_out = tok.border_strong;
        pal.frame_in = if tok.is_light {
            mix_rgb(r_bg, (0xff, 0xff, 0xff), 0.60)
        } else {
            tok.border
        };
        pal.pane_rim = tok.border;
        pal.btn_rgb_stops = Some(btn_norm);
        pal.btn_hot_rgb_stops = Some(btn_hot);
        pal.btn_side = tok.border;
        pal.btn_side_hot = mix_rgb(tok.border_strong, tok.accent, 0.45);
        pal.btn_top = if tok.is_light {
            mix_rgb(tok.card, (0xff, 0xff, 0xff), 0.70)
        } else {
            tok.border_strong
        };
        pal.btn_top_hot = mix_rgb(pal.btn_top, tok.accent, 0.35);
        pal.btn_bottom = tok.border;
        pal.btn_box = tok.border_strong;

        pal.flyout_right_bg = tok.card;
        pal.flyout_right_border = tok.border_strong;
        pal.flyout_right_fg = theme::ensure_visible_on_bg(tok.text, tok.card, 4.5);
        pal.flyout_right_dis = theme::ensure_visible_on_bg(tok.muted, tok.card, 4.5);
        pal.flyout_right_sep = tok.border;
        pal.flyout_right_sel = if tok.is_light {
            mix_rgb(tok.card, tok.accent, 0.14)
        } else {
            tok.accent_soft
        };
        pal.flyout_right_sel_border = mix_rgb(tok.card, tok.accent, 0.55);

        // Left pane adopts the 1-click theme whenever left_theme follows shell polarity
        // (or matches the active theme's light/dark polarity).
        let follow_or_matching =
            left_mode != "black" && (left_setting == "follow" || is_light_left == tok.is_light);
        if follow_or_matching {
            let l_bg = if is_light_left { tok.canvas } else { tok.card };
            let f_bg = if is_light_left { tok.card } else { tok.sidebar };
            let l_text = theme::ensure_visible_on_bg(tok.text, l_bg, 4.5);
            let l_dim = theme::ensure_visible_on_bg(tok.muted, l_bg, 4.5);
            let hl_top = mix_rgb(l_bg, tok.accent, 0.10);
            let hl_bottom = mix_rgb(l_bg, tok.accent, 0.20);
            let hl_border = mix_rgb(l_bg, tok.accent, 0.50);
            let l_sel = if is_light_left {
                hl_bottom
            } else {
                mix_rgb(l_bg, tok.accent, 0.24)
            };
            let mut eff_text = l_text;
            if theme::contrast_ratio_rgb(eff_text, l_sel) < 4.5 {
                eff_text = theme::ensure_visible_on_bg(eff_text, l_sel, 4.5);
            }
            pal.accent = theme::ensure_visible_on_bg(tok.accent, l_bg, 3.5);
            pal.left_bg = l_bg;
            pal.left_text = eff_text;
            pal.left_dim = l_dim;
            pal.left_arrow =
                theme::ensure_visible_on_bg(mix_rgb(eff_text, l_dim, 0.35), l_bg, 3.5);
            pal.left_line = tok.border;
            pal.left_border = tok.border_strong;
            pal.hl_top = hl_top;
            pal.hl_bottom = hl_bottom;
            pal.hl_border = hl_border;
            pal.left_sel = l_sel;
            pal.left_sel_border = mix_rgb(l_bg, tok.accent, 0.72);
            pal.dragline = theme::ensure_visible_on_bg(tok.accent, l_bg, 3.0);
            pal.field_bg = f_bg;
            pal.field_text = theme::ensure_visible_on_bg(tok.text, f_bg, 4.5);
            pal.field_placeholder = theme::ensure_visible_on_bg(tok.muted, f_bg, 4.5);
            pal.field_dk = tok.border_strong;
            pal.field_lt = tok.border;
            pal.field_focus = Some(theme::ensure_visible_on_bg(tok.accent, l_bg, 3.0));
            pal.ring = theme::ensure_visible_on_bg(tok.accent, f_bg, 3.0);
            pal.glyph_handle = theme::ensure_visible_on_bg(tok.muted, f_bg, 3.0);
            pal.band = if is_light_left {
                Some((mix_rgb(l_bg, r_bg, 0.5), r_bg))
            } else {
                None
            };
            pal.scroll_track = l_bg;
            pal.scroll_handle = tok.border;
            pal.scroll_handle_hot = tok.border_strong;
            pal.search_hdr = theme::ensure_visible_on_bg(tok.accent, l_bg, 4.5);
            pal.flyout_left_border = tok.border_strong;
            pal.flyout_left_dis = l_dim;
        }
    }

    pal
}

fn cap_center_y(
    engine: &mut Option<TextEngine>,
    box_y: i32,
    box_h: i32,
    logical_px: f32,
    scale: f32,
) -> f32 {
    if let Some(ref mut e) = *engine {
        let baseline = e.optical_baseline_y(box_y, box_h, logical_px, scale, FontRole::UiRegular);
        let cap_h = e.cap_height_phys(logical_px, scale, FontRole::UiRegular);
        baseline as f32 - cap_h as f32 * 0.5
    } else {
        box_y as f32 + box_h as f32 * 0.5
    }
}

/// Pixel-snapped layout geometry for the Classic / Modern-Soft 2-column Start Menu left pane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClassicLeftLayout {
    pub modern_soft: bool,
    pub col_div_x: i32,
    pub left_w_log: i32,
    pub right_w_log: i32,
    pub rx_log: i32,
    pub bottom_y_log: i32,
    pub lp_x: i32,
    pub lp_y: i32,
    pub lp_w: i32,
    pub lp_h: i32,
    pub rail_x0: i32,
    pub rail_x1: i32,
    pub rail_w: i32,
    pub list_x: i32,
    pub list_y: i32,
    pub list_w: i32,
    pub list_bottom: i32,
    pub icon_inset_from_pill: i32,
    pub child_icon_inset_from_pill: i32,
    pub sep_above_y: i32,
    pub allp_y: i32,
    pub allp_h: i32,
    pub sep_below_y: i32,
    pub allp_tri_x: i32,
    pub allp_tri_size: f32,
    pub allp_text_x: i32,
    pub sb_x0: i32,
    pub sb_y0: i32,
    pub sb_w: i32,
    pub sb_h: i32,
    pub pwr_y: i32,
}

pub fn compute_classic_left_layout(
    h: i32,
    cfg: &MenuSettings,
    scale: f32,
    ui_style: UiStyle,
) -> ClassicLeftLayout {
    let modern_soft = ui_style.is_modern();
    let p = |v: i32| (v as f32 * scale).round() as i32;
    let h_log = (h as f32 / scale).round() as i32;
    let dh_log = h_log - 443;
    let right_w_log = cfg.right_width;
    let left_w_log = (cfg.width - right_w_log - 6).max(200);
    let rx_log = 4 + left_w_log + 1;
    let col_div_x = p(rx_log - 1);

    let lp_x = p(4);
    let lp_y = p(4);
    let lp_w = p(left_w_log);
    let lp_h = p(436 + dh_log).min(h - p(7));
    let allp_h_log = cfg.row_height;
    let allp_h = p(allp_h_log);

    if modern_soft {
        let rail_x0 = p(12);
        let rail_x1 = col_div_x - p(12);
        let rail_w = (rail_x1 - rail_x0).max(40);
        let sb_h = p(28).max(20);
        let bottom_y_log = h_log - 40;
        let sb_y0 = p(bottom_y_log);
        let sep_below_y = sb_y0 - p(8);
        let allp_y = sep_below_y - p(3) - allp_h;
        let sep_above_y = allp_y - p(3);
        let list_bottom = sep_above_y - p(4);
        let allp_tri_size = 4.5 * scale;
        let allp_tri_x = rail_x0 + p(14);
        let allp_text_x = allp_tri_x + allp_tri_size.round() as i32 + p(10);
        ClassicLeftLayout {
            modern_soft,
            col_div_x,
            left_w_log,
            right_w_log,
            rx_log,
            bottom_y_log,
            lp_x,
            lp_y,
            lp_w,
            lp_h,
            rail_x0,
            rail_x1,
            rail_w,
            list_x: rail_x0,
            list_y: p(14),
            list_w: rail_w,
            list_bottom,
            icon_inset_from_pill: p(10),
            child_icon_inset_from_pill: p(24),
            sep_above_y,
            allp_y,
            allp_h,
            sep_below_y,
            allp_tri_x,
            allp_tri_size,
            allp_text_x,
            sb_x0: rail_x0,
            sb_y0,
            sb_w: rail_w,
            sb_h,
            pwr_y: sb_y0,
        }
    } else {
        let list_x = p(5);
        let list_y = p(5);
        let list_w = p(left_w_log - 2);
        let list_h_log = (356 + dh_log - (allp_h_log - 30)).max(120);
        let allp_y_log = 5 + list_h_log + 1;
        let allp_y = p(allp_y_log);
        let sep_above_y = allp_y - 1;
        let sep_below_y = p(allp_y_log + allp_h_log);
        let list_bottom = allp_y - 2;
        let bottom_y_log = 405 + dh_log;
        let rail_x0 = list_x + p(4);
        let rail_w = (list_w - p(9)).max(40);
        let rail_x1 = rail_x0 + rail_w;
        let allp_tri_size = 4.5 * scale;
        let allp_tri_x = list_x + p(11);
        let allp_text_x = allp_tri_x + allp_tri_size.round() as i32 + p(9);
        let sb_x0 = p(10) + 1;
        let sb_y0 = p(bottom_y_log) + 1;
        let sb_w = (p(left_w_log - 2) + 1 - sb_x0).max(40);
        let sb_h = (p(bottom_y_log + 28) - sb_y0).max(20);
        ClassicLeftLayout {
            modern_soft,
            col_div_x,
            left_w_log,
            right_w_log,
            rx_log,
            bottom_y_log,
            lp_x,
            lp_y,
            lp_w,
            lp_h,
            rail_x0,
            rail_x1,
            rail_w,
            list_x,
            list_y,
            list_w,
            list_bottom,
            icon_inset_from_pill: p(4),
            child_icon_inset_from_pill: p(20),
            sep_above_y,
            allp_y,
            allp_h,
            sep_below_y,
            allp_tri_x,
            allp_tri_size,
            allp_text_x,
            sb_x0,
            sb_y0,
            sb_w,
            sb_h,
            pwr_y: p(bottom_y_log + 1),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_left_row_state(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    pal: &ClassicPalette,
    scale: f32,
    pressed: bool,
    modern_soft: bool,
    use_glass: bool,
) {
    if !modern_soft {
        if pressed {
            draw_left_pressed(surface, x, y, w, h, pal, scale);
        } else {
            draw_left_highlight(surface, x, y, w, h, pal, scale);
        }
        return;
    }
    let p = |v: i32| (v as f32 * scale).round() as i32;
    let hx = x;
    let hw = w.max(4);
    let hy = y + p(1);
    let hh = (h - p(2)).max(4);
    let r = ModernTokens::radius_px(7, hw, hh, scale);
    if use_glass {
        let col = if pressed {
            glass::glass_pressed_pill_rgba(pal.is_light_left, pal.accent)
        } else {
            glass::glass_hover_pill_rgba(pal.is_light_left, pal.accent)
        };
        glass::blend_rounded_rect_rgba(surface, hx, hy, hw, hh, r, col);
    } else {
        let fill = if pressed {
            blend_rgb(pal.left_sel, pal.left_sel_border, 0.30)
        } else {
            pal.left_sel
        };
        draw_rounded_rect(surface, hx, hy, hw, hh, r as f32, fill, None);
    }
}

fn draw_left_highlight(surface: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, pal: &ClassicPalette, scale: f32) {
    if pal.is_light_left {
        draw_vertical_gradient(surface, x + 1, y + 1, (w - 2).max(1), (h - 2).max(1), pal.hl_top, pal.hl_bottom);
        draw_rounded_rect(surface, x, y, w, h, 3.0 * scale, pal.hl_bottom, Some((pal.hl_border, 1.0)));
        // Overpaint smooth vertical gradient inside the rounded highlight
        draw_vertical_gradient(surface, x + 2, y + 2, (w - 4).max(1), (h - 4).max(1), pal.hl_top, pal.hl_bottom);
    } else {
        surface.fill_rect(x, y, w, h, pal.left_sel);
        surface.stroke_rect(x, y, w, h, 1, pal.left_sel_border);
    }
}

fn draw_left_pressed(surface: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, pal: &ClassicPalette, scale: f32) {
    if pal.is_light_left {
        let p_top = blend_rgb(pal.hl_top, pal.hl_border, 0.28);
        let p_bot = blend_rgb(pal.hl_bottom, pal.hl_border, 0.34);
        let p_bdr = blend_rgb(pal.hl_border, pal.left_text, 0.30);
        draw_rounded_rect(surface, x, y, w, h, 3.0 * scale, p_bot, Some((p_bdr, 1.0)));
        draw_vertical_gradient(surface, x + 2, y + 2, (w - 4).max(1), (h - 4).max(1), p_top, p_bot);
    } else {
        let fill = blend_rgb(pal.left_sel, pal.left_sel_border, 0.32);
        surface.fill_rect(x, y, w, h, fill);
        surface.stroke_rect(x, y, w, h, 1, pal.left_sel_border);
    }
}

fn draw_left_drag_source(
    surface: &mut ShmSurface,
    rect: [i32; 4],
    pal: &ClassicPalette,
    scale: f32,
    modern_soft: bool,
) {
    let [x, y, w, h] = rect;
    let fill = blend_rgb(pal.left_bg, pal.left_sel, 0.55);
    let bdr = blend_rgb(pal.left_bg, pal.dragline, 0.65);
    if modern_soft {
        let p = |v: i32| (v as f32 * scale).round() as i32;
        let hy = y + p(1);
        let hh = (h - p(2)).max(4);
        let r = ModernTokens::radius_px(7, w.max(4), hh, scale);
        draw_rounded_rect(surface, x, hy, w.max(4), hh, r as f32, fill, Some((bdr, 1.0)));
    } else {
        surface.fill_rect(x, y, w, h, fill);
        surface.stroke_rect(x, y, w, h, 1, bdr);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_drop_insertion_line(
    surface: &mut ShmSurface,
    x: i32,
    w: i32,
    y: i32,
    y_min: i32,
    y_max: i32,
    col: Rgb,
    scale: f32,
) {
    let thick = (2.0 * scale).round().max(2.0) as i32;
    let cy = (y - thick / 2).clamp(y_min, (y_max - thick).max(y_min));
    let pad = (4.0 * scale).round() as i32;
    let lx = x + pad;
    let lw = (w - pad * 2).max(8);
    surface.fill_rect(lx, cy, lw, thick, col);
    // Crisp 90-degree vertical end-caps so the insertion slot is unmistakable at 200% HiDPI
    let cap_h = (thick + (2.0 * scale).round().max(2.0) as i32).min((y_max - y_min).max(thick));
    let cap_w = (2.0 * scale).round().max(2.0) as i32;
    let cap_y = (cy - (cap_h - thick) / 2).clamp(y_min, (y_max - cap_h).max(y_min));
    surface.fill_rect(lx, cap_y, cap_w, cap_h, col);
    surface.fill_rect(lx + lw - cap_w, cap_y, cap_w, cap_h, col);
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn paint_classic(
    surface: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    icons: &mut IconCache,
    cfg: &MenuSettings,
    theme_mode: ThemeMode,
    accent: Rgb,
    scale: f32,
    page: PageMode,
    search_query: &str,
    search_cursor: usize,
    search_sel: Option<(usize, usize)>,
    search_hits: &[SearchHit],
    pinned_apps: &[DesktopApp],
    recent_apps: &[DesktopApp],
    all_apps: &[DesktopApp],
    expanded_category: Option<&str>,
    scroll_offset: usize,
    selected_idx: Option<usize>,
    hover_idx: Option<usize>,
    pressed_idx: Option<usize>,
    drag_vis: &ClassicDragVisual,
    active_flyout: Option<&FlyoutKind>,
    dragging_scrollbar: bool,
    hit_boxes: &mut Vec<HitBox>,
    search_metrics: &mut SearchTextMetrics,
    out_scrollbar: &mut Option<VScrollbar>,
) {
    paint_classic_with_tokens(
        surface,
        engine,
        icons,
        cfg,
        theme_mode,
        accent,
        None,
        scale,
        page,
        search_query,
        search_cursor,
        search_sel,
        search_hits,
        pinned_apps,
        recent_apps,
        all_apps,
        expanded_category,
        scroll_offset,
        selected_idx,
        hover_idx,
        pressed_idx,
        drag_vis,
        active_flyout,
        dragging_scrollbar,
        false,
        hit_boxes,
        search_metrics,
        out_scrollbar,
    );
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn paint_classic_with_tokens(
    surface: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    icons: &mut IconCache,
    cfg: &MenuSettings,
    theme_mode: ThemeMode,
    accent: Rgb,
    tokens: Option<&ModernTokens>,
    scale: f32,
    page: PageMode,
    search_query: &str,
    search_cursor: usize,
    search_sel: Option<(usize, usize)>,
    search_hits: &[SearchHit],
    pinned_apps: &[DesktopApp],
    recent_apps: &[DesktopApp],
    all_apps: &[DesktopApp],
    expanded_category: Option<&str>,
    scroll_offset: usize,
    selected_idx: Option<usize>,
    hover_idx: Option<usize>,
    pressed_idx: Option<usize>,
    drag_vis: &ClassicDragVisual,
    active_flyout: Option<&FlyoutKind>,
    dragging_scrollbar: bool,
    power_confirm_armed: bool,
    hit_boxes: &mut Vec<HitBox>,
    search_metrics: &mut SearchTextMetrics,
    out_scrollbar: &mut Option<VScrollbar>,
) {
    paint_classic_with_glass(
        surface,
        engine,
        icons,
        cfg,
        theme_mode,
        UiStyle::Classic,
        accent,
        tokens,
        scale,
        page,
        search_query,
        search_cursor,
        search_sel,
        search_hits,
        pinned_apps,
        recent_apps,
        all_apps,
        expanded_category,
        scroll_offset,
        selected_idx,
        hover_idx,
        pressed_idx,
        drag_vis,
        active_flyout,
        dragging_scrollbar,
        power_confirm_armed,
        hit_boxes,
        search_metrics,
        out_scrollbar,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn paint_classic_with_glass(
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
    pinned_apps: &[DesktopApp],
    recent_apps: &[DesktopApp],
    all_apps: &[DesktopApp],
    expanded_category: Option<&str>,
    scroll_offset: usize,
    selected_idx: Option<usize>,
    hover_idx: Option<usize>,
    pressed_idx: Option<usize>,
    drag_vis: &ClassicDragVisual,
    active_flyout: Option<&FlyoutKind>,
    dragging_scrollbar: bool,
    power_confirm_armed: bool,
    hit_boxes: &mut Vec<HitBox>,
    search_metrics: &mut SearchTextMetrics,
    out_scrollbar: &mut Option<VScrollbar>,
    glass_bg: Option<&PopupGlassCache>,
) {
    let w = surface.width() as i32;
    let h = surface.height() as i32;
    let lay = compute_classic_left_layout(h, cfg, scale, ui_style);
    let modern_soft = lay.modern_soft;
    let is_light_shell = theme_mode == ThemeMode::Light;
    let pal = build_classic_palette_with_tokens(theme_mode, &cfg.left_theme, accent, tokens);
    let p = |v: i32| (v as f32 * scale).round() as i32;

    let right_w_log = lay.right_w_log;
    let rx_log = lay.rx_log;
    let lp_x = lay.lp_x;
    let lp_y = lay.lp_y;
    let lp_w = lay.lp_w;
    let lp_h = lay.lp_h;
    let list_x = lay.list_x;
    let list_y = lay.list_y;
    let list_w = lay.list_w;
    let allp_y = lay.allp_y;
    let allp_h = lay.allp_h;
    let band_y = lay.sep_below_y;
    let bottom_y_log = lay.bottom_y_log;
    let col_div_x = lay.col_div_x;
    let soft_sep_left = if pal.is_light_left {
        (20, 28, 40, 30)
    } else {
        (255, 255, 255, 30)
    };
    let soft_sep_right = if is_light_shell {
        (20, 28, 40, 30)
    } else {
        (255, 255, 255, 30)
    };
    let soft_col_div = if is_light_shell {
        (20, 28, 40, 28)
    } else {
        (255, 255, 255, 28)
    };

    // 1. Right pane & outer frame (Tier 1 blurred glass when enabled, else classic/modern solid)
    let use_glass = glass_bg.is_some_and(|g| g.blit_into(surface));
    if use_glass {
        if modern_soft {
            // Modern (Soft) Glass: ZERO second inset box! Subtle full-bleed left-pane veil
            // (clipped cleanly by PopupGlassCache's exact G2 outer mask) + softly inset vertical
            // column divider so nothing ever crashes into the outer glass rim.
            let lp_tint = if pal.is_light_left {
                (255, 255, 255, 112)
            } else {
                (8, 12, 20, 48)
            };
            glass::blend_rect_rgba(surface, 0, 0, col_div_x, h, lp_tint);
            let div_ins = p(12);
            glass::blend_rect_rgba(
                surface,
                col_div_x,
                div_ins,
                1,
                (h - div_ins * 2).max(8),
                soft_col_div,
            );
        } else {
            // Classic 90° Glass: sharp classic left-pane sheet & 1px hairline border
            let lp_tint = if pal.is_light_left {
                (255, 255, 255, 138)
            } else {
                (10, 14, 22, 86)
            };
            let lp_bdr = if pal.is_light_left {
                (30, 38, 52, 52)
            } else {
                (255, 255, 255, 34)
            };
            glass::blend_rect_rgba(surface, lp_x, lp_y, lp_w, lp_h, lp_tint);
            glass::blend_rect_rgba(surface, lp_x, lp_y, lp_w, 1, lp_bdr);
            glass::blend_rect_rgba(surface, lp_x, lp_y + lp_h - 1, lp_w, 1, lp_bdr);
            glass::blend_rect_rgba(surface, lp_x, lp_y, 1, lp_h, lp_bdr);
            glass::blend_rect_rgba(surface, lp_x + lp_w - 1, lp_y, 1, lp_h, lp_bdr);
        }
    } else if modern_soft {
        // Modern (Soft) Solid: clean edge-to-edge two-column canvas (no double-walled inset box)
        surface.clear(pal.right_bg);
        surface.fill_rect(0, 0, col_div_x, h, pal.left_bg);
        let div_ins = p(12);
        surface.fill_rect(col_div_x, div_ins, 1, (h - div_ins * 2).max(8), pal.right_sep);
    } else {
        surface.clear(pal.right_bg);
        surface.stroke_rect(0, 0, w, h, 1, pal.frame_out);
        surface.stroke_rect(1, 1, w - 2, h - 2, 1, pal.frame_in);

        // 2. Left pane background + exact 1-device-px double border (`pane_rim` outside + `left_border` inside)
        surface.fill_rect(lp_x, lp_y, lp_w, lp_h, pal.left_bg);
        surface.stroke_rect(lp_x - 1, lp_y - 1, lp_w + 2, lp_h + 2, 1, pal.pane_rim);
        surface.stroke_rect(lp_x, lp_y, lp_w, lp_h, 1, pal.left_border);
    }

    // 3. Light theme bottom strip behind search box (5 device px fade + band), or inset hairline separator
    if modern_soft {
        let sep_x = lay.rail_x0;
        let sep_w = lay.rail_w;
        if use_glass {
            glass::blend_rect_rgba(surface, sep_x, band_y, sep_w, 1, soft_sep_left);
            glass::blend_rect_rgba(surface, sep_x, lay.sep_above_y, sep_w, 1, soft_sep_left);
        } else {
            surface.fill_rect(sep_x, band_y, sep_w, 1, pal.left_line);
            surface.fill_rect(sep_x, lay.sep_above_y, sep_w, 1, pal.left_line);
        }
    } else {
        if use_glass {
            let sep_col = glass::glass_separator_rgba(pal.is_light_left);
            glass::blend_rect_rgba(surface, lay.rail_x0, band_y, lay.rail_w, 1, sep_col);
        } else if let Some((b_top, b_col)) = pal.band {
            let fade_h = (2.5 * scale).round().max(3.0) as i32;
            draw_vertical_gradient(surface, lp_x + 1, band_y, lp_w - 2, fade_h, b_top, b_col);
            let rem_h = (lp_y + lp_h - 1 - (band_y + fade_h)).max(0);
            if rem_h > 0 {
                surface.fill_rect(lp_x + 1, band_y + fade_h, lp_w - 2, rem_h, b_col);
            }
        } else {
            surface.fill_rect(lay.rail_x0, band_y, lay.rail_w, 1, pal.left_line);
        }

        // Horizontal 1-device-px line above All Programs
        if use_glass {
            glass::blend_rect_rgba(
                surface,
                lay.rail_x0,
                lay.sep_above_y,
                lay.rail_w,
                1,
                glass::glass_separator_rgba(pal.is_light_left),
            );
        } else {
            surface.fill_rect(lay.rail_x0, lay.sep_above_y, lay.rail_w, 1, pal.left_line);
        }
    }

    let f_lpx = cfg.font_px as f32;
    let sm_lpx = (cfg.font_px - 2).max(10) as f32;

    // 4. Left Pane List Content (Home / All Programs / Search)
    let list_bottom = lay.list_bottom;
    let is_dragging = drag_vis.is_active();
    let row_box_x = if modern_soft { list_x } else { list_x + 1 };
    let row_box_w = |avail_w: i32| if modern_soft { avail_w } else { avail_w - 2 };
    let label_gap = if modern_soft { p(8) } else { p(6) };
    let right_pad = if modern_soft { p(10) } else { p(6) };
    let sub_pad = if modern_soft { p(20) } else { p(18) };
    let sub_arrow_off = if modern_soft { p(14) } else { p(11) };

    match page {
        PageMode::Home => {
            let row_h = p(cfg.row_height);
            let ico = p(cfg.icon_size);
            let mut cy = list_y;
            let mut pinned_rects: Vec<(i32, i32)> = Vec::new();

            for (pin_vis_idx, app) in pinned_apps.iter().enumerate() {
                if cy + row_h > list_bottom {
                    break;
                }
                let idx = hit_boxes.len();
                let is_drag_src = drag_vis.dragging_app_id.as_deref() == Some(app.id.as_str());
                let is_pressed = !is_dragging && pressed_idx == Some(idx) && hover_idx == Some(idx);
                let is_fly_owner = active_flyout == Some(&FlyoutKind::AppJumpList(app.id.clone()));
                let hot = !is_dragging && (hover_idx == Some(idx) || selected_idx == Some(idx) || is_fly_owner);
                let rw = row_box_w(list_w);
                if is_drag_src {
                    draw_left_drag_source(surface, [row_box_x, cy, rw, row_h], &pal, scale, modern_soft);
                } else if is_pressed {
                    draw_left_row_state(surface, row_box_x, cy, rw, row_h, &pal, scale, true, modern_soft, use_glass);
                } else if hot {
                    draw_left_row_state(surface, row_box_x, cy, rw, row_h, &pal, scale, false, modern_soft, use_glass);
                }
                let ix = list_x + lay.icon_inset_from_pill;
                let iy = cy + (row_h - ico) / 2;
                draw_app_icon(surface, icons, engine, &app.icon, &app.name, ix, iy, ico, scale);
                let has_sub = app_has_sub(app, all_apps);
                let tx_max = list_x + list_w - if has_sub { sub_pad } else { right_pad };
                let text_col = if is_drag_src { pal.left_dim } else { pal.left_text };
                draw_text_centered_v(
                    surface,
                    engine,
                    ix + ico + label_gap,
                    cy,
                    row_h,
                    tx_max,
                    &app.name,
                    f_lpx,
                    scale,
                    FontRole::UiRegular,
                    text_col,
                );
                if has_sub {
                    let tri_cy = cap_center_y(engine, cy, row_h, f_lpx, scale);
                    draw_triangle(
                        surface,
                        (list_x + list_w - sub_arrow_off) as f32,
                        tri_cy,
                        true,
                        4.0 * scale,
                        pal.left_arrow,
                    );
                }
                let mut hb = HitBox::new(
                    list_x,
                    cy,
                    list_w,
                    row_h,
                    HitAction::LaunchApp(app.id.clone()),
                    HitCursor::Arrow,
                );
                hb.list_row = Some(ListRowKind::PinnedApp(pin_vis_idx));
                hit_boxes.push(hb);
                pinned_rects.push((cy, row_h));
                cy += row_h;
            }

            if !pinned_apps.is_empty() && !recent_apps.is_empty() && cy + p(3) < list_bottom {
                if modern_soft {
                    if use_glass {
                        glass::blend_rect_rgba(surface, lay.rail_x0, cy + p(1), lay.rail_w, 1, soft_sep_left);
                    } else {
                        surface.fill_rect(lay.rail_x0, cy + p(1), lay.rail_w, 1, pal.left_line);
                    }
                } else {
                    surface.fill_rect(lay.rail_x0, cy + p(1), lay.rail_w, 1, pal.left_line);
                }
                cy += p(3);
            }

            for app in recent_apps {
                if cy + row_h > list_bottom {
                    break;
                }
                let idx = hit_boxes.len();
                let is_drag_src = drag_vis.dragging_app_id.as_deref() == Some(app.id.as_str());
                let is_pressed = !is_dragging && pressed_idx == Some(idx) && hover_idx == Some(idx);
                let is_fly_owner = active_flyout == Some(&FlyoutKind::AppJumpList(app.id.clone()));
                let hot = !is_dragging && (hover_idx == Some(idx) || selected_idx == Some(idx) || is_fly_owner);
                let rw = row_box_w(list_w);
                if is_drag_src {
                    draw_left_drag_source(surface, [row_box_x, cy, rw, row_h], &pal, scale, modern_soft);
                } else if is_pressed {
                    draw_left_row_state(surface, row_box_x, cy, rw, row_h, &pal, scale, true, modern_soft, use_glass);
                } else if hot {
                    draw_left_row_state(surface, row_box_x, cy, rw, row_h, &pal, scale, false, modern_soft, use_glass);
                }
                let ix = list_x + lay.icon_inset_from_pill;
                let iy = cy + (row_h - ico) / 2;
                draw_app_icon(surface, icons, engine, &app.icon, &app.name, ix, iy, ico, scale);
                let has_sub = app_has_sub(app, all_apps);
                let tx_max = list_x + list_w - if has_sub { sub_pad } else { right_pad };
                let text_col = if is_drag_src { pal.left_dim } else { pal.left_text };
                draw_text_centered_v(
                    surface,
                    engine,
                    ix + ico + label_gap,
                    cy,
                    row_h,
                    tx_max,
                    &app.name,
                    f_lpx,
                    scale,
                    FontRole::UiRegular,
                    text_col,
                );
                if has_sub {
                    let tri_cy = cap_center_y(engine, cy, row_h, f_lpx, scale);
                    draw_triangle(
                        surface,
                        (list_x + list_w - sub_arrow_off) as f32,
                        tri_cy,
                        true,
                        4.0 * scale,
                        pal.left_arrow,
                    );
                }
                let mut hb = HitBox::new(
                    list_x,
                    cy,
                    list_w,
                    row_h,
                    HitAction::LaunchApp(app.id.clone()),
                    HitCursor::Arrow,
                );
                hb.list_row = Some(ListRowKind::RecentApp);
                hit_boxes.push(hb);
                cy += row_h;
            }

            if let Some(slot) = drag_vis.pin_insert_before {
                let line_y = if pinned_rects.is_empty() {
                    list_y + 1
                } else if slot < pinned_rects.len() {
                    pinned_rects[slot].0
                } else {
                    let (ly, lh) = *pinned_rects.last().unwrap();
                    ly + lh
                };
                draw_drop_insertion_line(
                    surface,
                    list_x,
                    list_w,
                    line_y,
                    list_y,
                    list_bottom,
                    pal.dragline,
                    scale,
                );
            }
        }
        PageMode::AllPrograms => {
            let row_h = p(cfg.row_list);
            let ico = p(cfg.icon_list);

            // Build flat rows list matching Python `startmenu.menu` + `all_order` + `folder_order`,
            // while ALWAYS keeping `NFUA OS Links` pinned at the very bottom above Back!
            let ordered_cats = ordered_all_categories(all_apps, &cfg.all_order);

            enum AllRow<'a> {
                Cat(usize, String),
                App(&'a DesktopApp),
                LinksHeader,
                Link(&'static NfuaOsLink),
            }

            let mut rows: Vec<AllRow<'_>> = Vec::new();
            for (cat_abs_idx, cat) in ordered_cats.iter().enumerate() {
                rows.push(AllRow::Cat(cat_abs_idx, cat.clone()));
                if expanded_category == Some(cat.as_str()) {
                    for a in ordered_folder_apps(cat, all_apps, &cfg.folder_order) {
                        rows.push(AllRow::App(a));
                    }
                }
            }
            // NFUA OS Links ALWAYS pinned at bottom above Back
            rows.push(AllRow::LinksHeader);
            if expanded_category == Some("NFUA OS Links") {
                for lk in NFUA_OS_LINKS {
                    rows.push(AllRow::Link(lk));
                }
            }

            let max_vis = ((list_bottom - list_y) / row_h).max(1) as usize;
            let clamped_off = scroll_offset.min(rows.len().saturating_sub(max_vis));
            let need_sb = rows.len() > max_vis;
            let sb_w = p(8).max(6);
            let sb_x = list_x + list_w - sb_w;
            let eff_w = if need_sb {
                if modern_soft {
                    (sb_x - p(4) - list_x).max(40)
                } else {
                    list_w - p(10)
                }
            } else {
                list_w
            };
            let mut cat_rects: Vec<(usize, i32, i32)> = Vec::new();

            let mut cy = list_y;
            for row in rows.iter().skip(clamped_off).take(max_vis) {
                let idx = hit_boxes.len();
                let is_drag_src = match row {
                    AllRow::Cat(_, cat) => drag_vis.dragging_category.as_deref() == Some(cat.as_str()),
                    _ => false,
                };
                let is_pressed = !is_dragging && pressed_idx == Some(idx) && hover_idx == Some(idx);
                let is_fly_owner = match (row, active_flyout) {
                    (AllRow::Cat(_, cat), Some(FlyoutKind::AllProgramsFolder(fc))) => cat == fc,
                    (AllRow::LinksHeader, Some(FlyoutKind::AllProgramsFolder(fc))) => {
                        fc == "NFUA OS Links"
                    }
                    _ => false,
                };
                let hot = !is_dragging && (hover_idx == Some(idx) || selected_idx == Some(idx) || is_fly_owner);
                let rw = row_box_w(eff_w);
                if is_drag_src {
                    draw_left_drag_source(surface, [row_box_x, cy, rw, row_h], &pal, scale, modern_soft);
                } else if is_pressed {
                    draw_left_row_state(surface, row_box_x, cy, rw, row_h, &pal, scale, true, modern_soft, use_glass);
                } else if hot {
                    draw_left_row_state(surface, row_box_x, cy, rw, row_h, &pal, scale, false, modern_soft, use_glass);
                }
                match row {
                    AllRow::Cat(cat_abs_idx, cat) => {
                        let ix = list_x + lay.icon_inset_from_pill;
                        let iy = cy + (row_h - ico) / 2;
                        draw_category_icon(surface, icons, cat, &cfg.category_icons, ix, iy, ico);
                        let cat_label = i18n::tr_dyn(cat);
                        draw_text_centered_v(
                            surface,
                            engine,
                            ix + ico + label_gap,
                            cy,
                            row_h,
                            list_x + eff_w - sub_pad,
                            cat_label.as_ref(),
                            f_lpx,
                            scale,
                            FontRole::UiRegular,
                            if is_drag_src { pal.left_dim } else { pal.left_text },
                        );
                        let tri_cy = cap_center_y(engine, cy, row_h, f_lpx, scale);
                        draw_triangle(
                            surface,
                            (list_x + eff_w - sub_arrow_off) as f32,
                            tri_cy,
                            true,
                            3.5 * scale,
                            pal.left_arrow,
                        );
                        let mut hb = HitBox::new(
                            list_x,
                            cy,
                            eff_w,
                            row_h,
                            HitAction::ToggleCategory(cat.clone()),
                            HitCursor::Arrow,
                        );
                        hb.list_row = Some(ListRowKind::AllCategory(*cat_abs_idx));
                        hit_boxes.push(hb);
                        cat_rects.push((*cat_abs_idx, cy, row_h));
                    }
                    AllRow::App(app) => {
                        let ix = list_x + lay.child_icon_inset_from_pill;
                        let iy = cy + (row_h - ico) / 2;
                        draw_app_icon(surface, icons, engine, &app.icon, &app.name, ix, iy, ico, scale);
                        draw_text_centered_v(
                            surface,
                            engine,
                            ix + ico + label_gap,
                            cy,
                            row_h,
                            list_x + eff_w - right_pad,
                            &app.name,
                            f_lpx,
                            scale,
                            FontRole::UiRegular,
                            pal.left_text,
                        );
                        hit_boxes.push(HitBox::new(
                            list_x,
                            cy,
                            eff_w,
                            row_h,
                            HitAction::LaunchApp(app.id.clone()),
                            HitCursor::Arrow,
                        ));
                    }
                    AllRow::LinksHeader => {
                        let ix = list_x + lay.icon_inset_from_pill;
                        let iy = cy + (row_h - ico) / 2;
                        // Strict 90-degree sharp NFUA 3x3 emblem!
                        surface.draw_nfua_logo_3x3(ix, iy, ico);
                        draw_text_centered_v(
                            surface,
                            engine,
                            ix + ico + label_gap,
                            cy,
                            row_h,
                            list_x + eff_w - sub_pad,
                            i18n::tr("NFUA OS Links"),
                            f_lpx,
                            scale,
                            FontRole::UiRegular,
                            pal.left_text,
                        );
                        let tri_cy = cap_center_y(engine, cy, row_h, f_lpx, scale);
                        draw_triangle(
                            surface,
                            (list_x + eff_w - sub_arrow_off) as f32,
                            tri_cy,
                            true,
                            3.5 * scale,
                            pal.left_arrow,
                        );
                        hit_boxes.push(HitBox::new(
                            list_x,
                            cy,
                            eff_w,
                            row_h,
                            HitAction::ToggleCategory("NFUA OS Links".into()),
                            HitCursor::Arrow,
                        ));
                    }
                    AllRow::Link(link) => {
                        let ix = list_x + lay.child_icon_inset_from_pill;
                        let iy = cy + (row_h - ico) / 2;
                        draw_link_icon(surface, icons, engine, link, ix, iy, ico, scale);
                        draw_text_centered_v(
                            surface,
                            engine,
                            ix + ico + label_gap,
                            cy,
                            row_h,
                            list_x + eff_w - right_pad,
                            i18n::tr(link.label),
                            f_lpx,
                            scale,
                            FontRole::UiRegular,
                            pal.left_text,
                        );
                        hit_boxes.push(HitBox::new(
                            list_x,
                            cy,
                            eff_w,
                            row_h,
                            HitAction::OpenLink(link.url),
                            HitCursor::Arrow,
                        ));
                    }
                }
                cy += row_h;
            }

            if let Some(slot) = drag_vis.cat_insert_before {
                let line_y = cat_rects
                    .iter()
                    .find(|(abs_i, _, _)| *abs_i == slot)
                    .map(|(_, y, _)| *y)
                    .or_else(|| {
                        cat_rects
                            .iter()
                            .find(|(abs_i, _, _)| *abs_i + 1 == slot)
                            .map(|(_, y, rh)| *y + *rh)
                    });
                if let Some(ly) = line_y {
                    draw_drop_insertion_line(
                        surface,
                        list_x,
                        eff_w,
                        ly,
                        list_y,
                        list_bottom,
                        pal.dragline,
                        scale,
                    );
                }
            }

            if need_sb {
                let track_h = (list_bottom - list_y).max(20);
                let min_hit_w = p(16).max(16);
                if let Some(sb) = VScrollbar::from_counts(
                    sb_x,
                    list_y,
                    sb_w,
                    track_h,
                    max_vis as i32,
                    rows.len() as i32,
                    clamped_off as i32,
                    VScrollbar::min_thumb_px(sb_w, track_h).max(p(24)),
                    min_hit_w,
                ) {
                    let sb_idx = hit_boxes.len();
                    let active = dragging_scrollbar || hover_idx == Some(sb_idx);
                    let track_col = pal.scroll_track;
                    let handle_col = if active {
                        pal.scroll_handle_hot
                    } else {
                        pal.scroll_handle
                    };
                    surface.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, track_col);
                    surface.fill_rect(sb.track_x + 1, sb.thumb_y, sb.track_w - 2, sb.thumb_h, handle_col);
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
            let row_h = p(cfg.row_list.max(26));
            let hdr_h = p(22);
            let ico = p(cfg.icon_list);
            let hdr_col = pal.search_hdr;
            let hdr_x = list_x + if modern_soft { lay.icon_inset_from_pill } else { p(6) };

            if search_hits.is_empty() {
                let no_matches = if i18n::active_locale() == "en" {
                    format!("No matches for \"{search_query}\"")
                } else {
                    format!("{}: \"{search_query}\"", i18n::tr("No matches"))
                };
                draw_text_centered_v(
                    surface,
                    engine,
                    hdr_x,
                    list_y,
                    hdr_h,
                    list_x + list_w - right_pad,
                    &no_matches,
                    sm_lpx,
                    scale,
                    FontRole::UiBold,
                    hdr_col,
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

                let max_vis = ((list_bottom - list_y) / row_h).max(1) as usize;
                let clamped_off = scroll_offset.min(rows.len().saturating_sub(max_vis));
                let need_sb = rows.len() > max_vis;
                let sb_w = p(8).max(6);
                let sb_x = list_x + list_w - sb_w;
                let eff_w = if need_sb {
                    if modern_soft {
                        (sb_x - p(4) - list_x).max(40)
                    } else {
                        list_w - p(10)
                    }
                } else {
                    list_w
                };
                let mut cy = list_y;

                for row in rows.iter().skip(clamped_off) {
                    match row {
                        SearchRow::Header(label) => {
                            if cy + hdr_h + row_h > list_bottom {
                                break;
                            }
                            draw_text_centered_v(
                                surface,
                                engine,
                                hdr_x,
                                cy,
                                hdr_h,
                                list_x + eff_w - right_pad,
                                label,
                                sm_lpx,
                                scale,
                                FontRole::UiBold,
                                hdr_col,
                            );
                            surface.fill_rect(
                                hdr_x,
                                cy + hdr_h - 1,
                                (list_x + eff_w - right_pad - hdr_x).max(8),
                                1,
                                pal.left_line,
                            );
                            cy += hdr_h;
                        }
                        SearchRow::Hit(hit) => {
                            if cy + row_h > list_bottom {
                                break;
                            }
                            let idx = hit_boxes.len();
                            let is_pressed = !is_dragging && pressed_idx == Some(idx) && hover_idx == Some(idx);
                            let hot = !is_dragging && (hover_idx == Some(idx) || selected_idx == Some(idx));
                            let rw = row_box_w(eff_w);
                            if is_pressed {
                                draw_left_row_state(
                                    surface,
                                    row_box_x,
                                    cy,
                                    rw,
                                    row_h,
                                    &pal,
                                    scale,
                                    true,
                                    modern_soft,
                                    use_glass,
                                );
                            } else if hot {
                                draw_left_row_state(
                                    surface,
                                    row_box_x,
                                    cy,
                                    rw,
                                    row_h,
                                    &pal,
                                    scale,
                                    false,
                                    modern_soft,
                                    use_glass,
                                );
                            }
                            let ix = list_x + if modern_soft { lay.icon_inset_from_pill } else { p(6) };
                            let iy = cy + (row_h - ico) / 2;
                            draw_app_icon(
                                surface,
                                icons,
                                engine,
                                hit.fallback_icon(),
                                &hit.title,
                                ix,
                                iy,
                                ico,
                                scale,
                            );
                            draw_text_centered_v(
                                surface,
                                engine,
                                ix + ico + label_gap,
                                cy,
                                row_h,
                                list_x + eff_w - right_pad,
                                &hit.title,
                                f_lpx,
                                scale,
                                FontRole::UiRegular,
                                pal.left_text,
                            );
                            let tip = if !hit.subtitle.is_empty() {
                                format!("{} — {}", hit.title, hit.subtitle)
                            } else {
                                hit.title.clone()
                            };
                            hit_boxes.push(
                                HitBox::new(
                                    list_x,
                                    cy,
                                    eff_w,
                                    row_h,
                                    HitAction::LaunchSearch((*hit).clone()),
                                    HitCursor::Arrow,
                                )
                                .with_tooltip(tip),
                            );
                            cy += row_h;
                        }
                    }
                }

                if need_sb {
                    let track_h = (list_bottom - list_y).max(20);
                    let min_hit_w = p(16).max(16);
                    if let Some(sb) = VScrollbar::from_counts(
                        sb_x,
                        list_y,
                        sb_w,
                        track_h,
                        max_vis as i32,
                        rows.len() as i32,
                        clamped_off as i32,
                        VScrollbar::min_thumb_px(sb_w, track_h).max(p(24)),
                        min_hit_w,
                    ) {
                        let sb_idx = hit_boxes.len();
                        let active = dragging_scrollbar || hover_idx == Some(sb_idx);
                        let track_col = pal.scroll_track;
                        let handle_col = if active {
                            pal.scroll_handle_hot
                        } else {
                            pal.scroll_handle
                        };
                        surface.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, track_col);
                        surface.fill_rect(sb.track_x + 1, sb.thumb_y, sb.track_w - 2, sb.thumb_h, handle_col);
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

    // 5. `▸ All Programs` / `◂ Back` row: inset arrow inside pill + balanced label gap + optical cap-center
    let all_idx = hit_boxes.len();
    let all_pressed = !is_dragging && pressed_idx == Some(all_idx) && hover_idx == Some(all_idx);
    let all_hot = !is_dragging && (hover_idx == Some(all_idx) || selected_idx == Some(all_idx));
    let all_rw = row_box_w(list_w);
    if all_pressed {
        draw_left_row_state(surface, row_box_x, allp_y, all_rw, allp_h, &pal, scale, true, modern_soft, use_glass);
    } else if all_hot {
        draw_left_row_state(surface, row_box_x, allp_y, all_rw, allp_h, &pal, scale, false, modern_soft, use_glass);
    }
    let is_home = page == PageMode::Home;
    let allp_tri_cy = cap_center_y(engine, allp_y, allp_h, f_lpx, scale);
    draw_triangle(
        surface,
        lay.allp_tri_x as f32,
        allp_tri_cy,
        is_home,
        lay.allp_tri_size,
        pal.left_text,
    );
    let toggle_lbl = if is_home {
        i18n::tr("All Programs")
    } else {
        i18n::t(MsgKey::Back)
    };
    draw_text_centered_v(
        surface,
        engine,
        lay.allp_text_x,
        allp_y,
        allp_h,
        list_x + list_w - right_pad,
        toggle_lbl,
        f_lpx,
        scale,
        FontRole::UiRegular,
        pal.left_text,
    );
    hit_boxes.push(HitBox::new(
        list_x,
        allp_y,
        list_w,
        allp_h,
        HitAction::ToggleAllPrograms,
        HitCursor::Arrow,
    ));

    // 6. Search Box inside left pane: sleek rounded translucent glass pill in Modern (Soft),
    //    exact 90° bevel box in Classic mode.
    let (sb_x0, sb_y0, sb_w, sb_h, stx, st_max_x, mag_x) = if modern_soft {
        let x0 = lay.sb_x0;
        let y0 = lay.sb_y0;
        let bw = lay.sb_w;
        let bh = lay.sb_h;
        let r = ModernTokens::radius_px(9, bw, bh, scale);
        if use_glass {
            let fill = if pal.is_light_left {
                (255, 255, 255, 168)
            } else {
                (6, 9, 15, 88)
            };
            let bdr = if !search_query.is_empty() {
                (pal.accent.0, pal.accent.1, pal.accent.2, 200)
            } else if pal.is_light_left {
                (20, 28, 40, 48)
            } else {
                (255, 255, 255, 44)
            };
            glass::blend_rounded_rect_rgba(surface, x0, y0, bw, bh, r, fill);
            glass::stroke_rounded_rect_rgba(surface, x0, y0, bw, bh, r, 1.0, bdr);
        } else {
            let bdr = match (pal.field_focus, search_query.is_empty()) {
                (Some(fc), false) => fc,
                _ => pal.field_dk,
            };
            draw_rounded_rect(surface, x0, y0, bw, bh, r as f32, pal.field_bg, Some((bdr, 1.0)));
        }
        (x0, y0, bw, bh, x0 + p(10), x0 + bw - p(24), x0 + bw - p(13))
    } else {
        let x0 = lay.sb_x0;
        let y0 = lay.sb_y0;
        let bw = lay.sb_w;
        let bh = lay.sb_h;
        surface.fill_rect(x0 + 1, y0 + 1, bw - 2, bh - 2, pal.field_bg);
        let (dk, lt) = match (pal.field_focus, search_query.is_empty()) {
            (Some(fc), false) => (fc, fc),
            _ => (pal.field_dk, pal.field_lt),
        };
        // Exact 1-device-px bevel border: dark top/left, lighter bottom/right
        surface.fill_rect(x0, y0, bw, 1, dk);
        surface.fill_rect(x0, y0, 1, bh, dk);
        surface.fill_rect(x0, y0 + bh - 1, bw, 1, lt);
        surface.fill_rect(x0 + bw - 1, y0, 1, bh, lt);
        (x0, y0, bw, bh, x0 + p(6), x0 + bw - p(22), x0 + bw - p(12))
    };

    let search_ph = i18n::tr("Search programs and files");
    let scroll_x = draw_search_input_text(
        surface,
        engine,
        stx,
        sb_y0,
        sb_h,
        st_max_x,
        search_query,
        search_ph,
        search_cursor,
        search_sel,
        f_lpx,
        scale,
        pal.field_text,
        pal.field_placeholder,
        pal.accent,
        true,
        5,
    );
    *search_metrics = SearchTextMetrics {
        text_x: stx,
        scroll_x,
        logical_px: f_lpx,
    };
    draw_classic_magnifier(
        surface,
        mag_x,
        sb_y0 + sb_h / 2,
        scale,
        pal.ring,
        pal.glyph_handle,
    );
    hit_boxes.push(HitBox::new(
        sb_x0,
        sb_y0,
        sb_w,
        sb_h,
        HitAction::FocusSearch,
        HitCursor::Text,
    ));

    // 7. Right Pane (11 rows + 2 separators matching `StartMenu.__init__`)
    let rx = p(rx_log);
    let rw = p(right_w_log).min(w - rx - 1);
    let user_raw = display_user_raw();
    let entries: Vec<Option<(&str, bool, HitAction)>> = vec![
        Some((user_raw.as_str(), false, HitAction::RightItem("user".into()))),
        Some((right_item_display_label("Documents"), false, HitAction::RightItem("Documents".into()))),
        Some((right_item_display_label("Pictures"), false, HitAction::RightItem("Pictures".into()))),
        Some((right_item_display_label("Videos"), false, HitAction::RightItem("Videos".into()))),
        Some((right_item_display_label("Downloads"), false, HitAction::RightItem("Downloads".into()))),
        None,
        Some((right_item_display_label("Recent Items"), true, HitAction::RecentItemsMenu)),
        Some((right_item_display_label("My PC"), false, HitAction::RightItem("My PC".into()))),
        None,
        Some((right_item_display_label("Control Panel"), true, HitAction::ControlPanelMenu)),
        Some((right_item_display_label("Settings"), false, HitAction::RightItem("Settings".into()))),
        Some((right_item_display_label("Uninstall a program"), false, HitAction::RightItem("Uninstall a program".into()))),
        Some((right_item_display_label("Run..."), false, HitAction::RightItem("Run...".into()))),
    ];

    let n_rows = entries.iter().filter(|e| e.is_some()).count() as i32;
    let n_seps = entries.iter().filter(|e| e.is_none()).count() as i32;
    let avail_right_log = (bottom_y_log - 6 - n_seps * 4 - 2).max(n_rows * 20);
    let r_row_log = cfg.row_height.clamp(32, 36)
        .min(avail_right_log / n_rows)
        .max(20);
    let mut ry_log = 6i32;

    for entry in entries {
        match entry {
            None => {
                let sy = p(ry_log + 1);
                if modern_soft {
                    let ins = p(12);
                    let sw = (rw - ins * 2).max(8);
                    if use_glass {
                        glass::blend_rect_rgba(surface, rx + ins, sy, sw, 1, soft_sep_right);
                    } else {
                        surface.fill_rect(rx + ins, sy, sw, 1, pal.right_sep);
                    }
                } else {
                    surface.fill_rect(rx, sy, rw, 1, pal.right_sep);
                }
                ry_log += 4;
            }
            Some((label, has_sub, act)) => {
                let ry = p(ry_log);
                let rh = p(r_row_log);
                let idx = hit_boxes.len();
                let is_pressed = !is_dragging && pressed_idx == Some(idx) && hover_idx == Some(idx);
                let is_fly_owner = active_flyout
                    .map(|fk| fk.matches_hit_action(&act, page))
                    .unwrap_or(false);
                let hot = !is_dragging && (hover_idx == Some(idx) || selected_idx == Some(idx) || is_fly_owner);
                if modern_soft {
                    if is_pressed || hot {
                        let hx = rx + p(6);
                        let hw = (rw - p(12)).max(4);
                        let hy = ry + p(1);
                        let hh = (rh - p(2)).max(4);
                        let hr = ModernTokens::radius_px(7, hw, hh, scale);
                        if use_glass {
                            let col = if is_pressed {
                                glass::glass_pressed_pill_rgba(is_light_shell, pal.accent)
                            } else {
                                glass::glass_hover_pill_rgba(is_light_shell, pal.accent)
                            };
                            glass::blend_rounded_rect_rgba(surface, hx, hy, hw, hh, hr, col);
                        } else {
                            let fill = if is_pressed {
                                blend_rgb(pal.right_hot, pal.right_hot_border, 0.30)
                            } else {
                                pal.right_hot
                            };
                            draw_rounded_rect(surface, hx, hy, hw, hh, hr as f32, fill, None);
                        }
                    }
                } else if is_pressed {
                    let p_fill = blend_rgb(pal.right_hot, pal.right_hot_border, 0.30);
                    surface.fill_rect(rx, ry, rw - 1, rh - 1, p_fill);
                    surface.stroke_rect(rx, ry, rw - 1, rh - 1, 1, pal.right_hot_border);
                } else if hot {
                    surface.fill_rect(rx, ry, rw - 1, rh - 1, pal.right_hot);
                    surface.stroke_rect(rx, ry, rw - 1, rh - 1, 1, pal.right_hot_border);
                }
                draw_text_centered_v(
                    surface,
                    engine,
                    rx + p(9),
                    ry,
                    rh,
                    rx + rw - p(if has_sub { 16 } else { 4 }),
                    label,
                    f_lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.right_text,
                );
                if has_sub {
                    draw_triangle(
                        surface,
                        (rx + rw - p(12)) as f32,
                        ry as f32 + rh as f32 * 0.5,
                        true,
                        4.0 * scale,
                        pal.right_text,
                    );
                }
                hit_boxes.push(HitBox::new(rx, ry, rw, rh, act, HitCursor::Arrow));
                ry_log += r_row_log;
            }
        }
    }

    // 8. Split Power Button (`Shut down | ▸`): sleek rounded translucent glass split-pill in
    //    Modern (Soft), exact framed classic beveled rectangle in Classic mode.
    let p_base_label = match cfg.power_button.as_str() {
        "restart" => i18n::t(MsgKey::Restart),
        "sleep" => i18n::t(MsgKey::Sleep),
        "lock" => i18n::t(MsgKey::Lock),
        "logoff" => i18n::t(MsgKey::SignOut),
        _ => i18n::t(MsgKey::ShutDown),
    };
    let p_label_owned;
    let p_label: &str = if power_confirm_armed {
        p_label_owned = format!("{p_base_label}?");
        &p_label_owned
    } else {
        p_base_label
    };
    let base_shut_w_log = (right_w_log - 66).max(85);
    let max_shut_w_log = (right_w_log - 27).max(base_shut_w_log);
    let needed_shut_w_log = engine
        .as_mut()
        .map(|e| {
            let tw = e.measure_width(p_label, f_lpx, scale, FontRole::UiRegular);
            ((tw as f32 / scale).ceil() as i32) + 17
        })
        .unwrap_or(base_shut_w_log);
    let shut_w_log = needed_shut_w_log.clamp(base_shut_w_log, max_shut_w_log);
    let p_text_col = if power_confirm_armed {
        (0xff, 0xff, 0xff)
    } else {
        pal.right_text
    };
    let p_role = if power_confirm_armed {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };

    if modern_soft {
        let p_x = rx + p(10);
        let p_y = lay.pwr_y;
        let p_h = lay.sb_h;
        let arr_w = p(24);
        let max_total = (rw - p(20)).max(arr_w + p(56));
        let main_w = (p(shut_w_log)).min(max_total - arr_w).max(p(56));
        let total_w = main_w + arr_w;
        let arr_x = p_x + main_w;
        let pill_r = ModernTokens::radius_px(8, total_w, p_h, scale);

        let main_idx = hit_boxes.len();
        let main_pressed = !is_dragging && pressed_idx == Some(main_idx) && hover_idx == Some(main_idx);
        let main_hot = !is_dragging && (hover_idx == Some(main_idx) || selected_idx == Some(main_idx));

        let arr_idx = main_idx + 1;
        let arr_pressed = !is_dragging && pressed_idx == Some(arr_idx) && hover_idx == Some(arr_idx);
        let arr_fly_owner = matches!(active_flyout, Some(FlyoutKind::Power { .. }));
        let arr_hot = !is_dragging && (hover_idx == Some(arr_idx) || selected_idx == Some(arr_idx) || arr_fly_owner);

        if use_glass {
            let base_fill = if is_light_shell {
                (255, 255, 255, 148)
            } else {
                (255, 255, 255, 22)
            };
            let main_fill = if power_confirm_armed {
                if main_pressed {
                    (0x9b, 0x1d, 0x12, 240)
                } else if main_hot {
                    (0xd4, 0x35, 0x26, 240)
                } else {
                    (0xbd, 0x28, 0x1a, 232)
                }
            } else if main_pressed {
                glass::glass_pressed_pill_rgba(is_light_shell, pal.accent)
            } else if main_hot {
                glass::glass_hover_pill_rgba(is_light_shell, pal.accent)
            } else {
                base_fill
            };
            let arr_fill = if arr_pressed {
                glass::glass_pressed_pill_rgba(is_light_shell, pal.accent)
            } else if arr_hot {
                glass::glass_hover_pill_rgba(is_light_shell, pal.accent)
            } else {
                base_fill
            };
            let bdr = if is_light_shell {
                (20, 28, 40, 48)
            } else {
                (255, 255, 255, 46)
            };
            let div = if is_light_shell {
                (20, 28, 40, 40)
            } else {
                (255, 255, 255, 42)
            };
            glass::blend_rounded_rect_corners_rgba(surface, p_x, p_y, main_w, p_h, pill_r, true, false, main_fill);
            glass::blend_rounded_rect_corners_rgba(surface, arr_x, p_y, arr_w, p_h, pill_r, false, true, arr_fill);
            glass::blend_rect_rgba(surface, arr_x, p_y + p(5), 1, (p_h - p(10)).max(6), div);
            glass::stroke_rounded_rect_rgba(surface, p_x, p_y, total_w, p_h, pill_r, 1.0, bdr);
        } else {
            let base_rgb = if is_light_shell {
                blend_rgb((0xff, 0xff, 0xff), pal.right_bg, 0.72)
            } else {
                blend_rgb((0xff, 0xff, 0xff), pal.right_bg, 0.08)
            };
            let main_rgb = if power_confirm_armed {
                if main_pressed {
                    (0x9b, 0x1d, 0x12)
                } else if main_hot {
                    (0xd4, 0x35, 0x26)
                } else {
                    (0xbd, 0x28, 0x1a)
                }
            } else if main_pressed {
                blend_rgb(pal.right_hot, pal.right_hot_border, 0.30)
            } else if main_hot {
                pal.right_hot
            } else {
                base_rgb
            };
            let arr_rgb = if arr_pressed {
                blend_rgb(pal.right_hot, pal.right_hot_border, 0.30)
            } else if arr_hot {
                pal.right_hot
            } else {
                base_rgb
            };
            draw_rounded_rect(surface, p_x, p_y, total_w, p_h, pill_r as f32, base_rgb, None);
            glass::blend_rounded_rect_corners_rgba(surface, p_x, p_y, main_w, p_h, pill_r, true, false, (main_rgb.0, main_rgb.1, main_rgb.2, 255));
            glass::blend_rounded_rect_corners_rgba(surface, arr_x, p_y, arr_w, p_h, pill_r, false, true, (arr_rgb.0, arr_rgb.1, arr_rgb.2, 255));
            surface.fill_rect(arr_x, p_y + p(5), 1, (p_h - p(10)).max(6), pal.right_sep);
            draw_rounded_border_only(surface, p_x, p_y, total_w, p_h, pill_r as f32, pal.btn_side, 1.0);
        }

        draw_text_centered_hv(
            surface,
            engine,
            p_x + p(4),
            p_y,
            (main_w - p(8)).max(16),
            p_h,
            p_label,
            f_lpx,
            scale,
            p_role,
            p_text_col,
        );
        hit_boxes.push(HitBox::new(
            p_x,
            p_y,
            main_w,
            p_h,
            HitAction::PowerMain,
            HitCursor::Arrow,
        ));

        draw_triangle(
            surface,
            (arr_x + arr_w / 2 - p(1)) as f32,
            p_y as f32 + p_h as f32 * 0.5,
            true,
            2.5 * scale,
            pal.small_arrow,
        );
        hit_boxes.push(HitBox::new(
            arr_x,
            p_y,
            arr_w,
            p_h,
            HitAction::PowerMenu,
            HitCursor::Arrow,
        ));

        // In Modern (Soft) solid mode, stroke a single clean rounded outer border matching SHAPE.
        if !use_glass {
            let win_r = glass::popup_corner_radius(true, w, h, scale) as f32;
            draw_rounded_border_only(surface, 0, 0, w, h, win_r, pal.frame_out, 1.0);
        }
    } else {
        let p_x = p(rx_log + 1);
        let p_y = p(bottom_y_log + 1);
        let main_w = p(shut_w_log);
        let arr_x = p(rx_log + shut_w_log);
        let arr_w = p(21);
        let p_h = p(29);

        let main_idx = hit_boxes.len();
        let main_pressed = !is_dragging && pressed_idx == Some(main_idx) && hover_idx == Some(main_idx);
        let main_hot = !is_dragging && (hover_idx == Some(main_idx) || selected_idx == Some(main_idx));
        if power_confirm_armed {
            let fill = if main_pressed {
                (0x9b, 0x1d, 0x12)
            } else if main_hot {
                (0xd4, 0x35, 0x26)
            } else {
                (0xbd, 0x28, 0x1a)
            };
            let x0 = p_x + 1;
            let y0 = p_y + 1;
            let bw = (main_w - 2).max(4);
            let bh = (p_h - 2).max(4);
            surface.fill_rect(x0, y0, bw, bh, fill);
            surface.stroke_rect(x0, y0, bw, bh, 1, (0x7f, 0x15, 0x0d));
        } else {
            draw_glass_button(surface, p_x, p_y, main_w, p_h, main_hot, main_pressed, &pal);
        }
        draw_text_centered_v(
            surface,
            engine,
            p_x + p(11),
            p_y,
            p_h,
            p_x + main_w - p(4),
            p_label,
            f_lpx,
            scale,
            p_role,
            p_text_col,
        );
        hit_boxes.push(HitBox::new(
            p_x,
            p_y,
            main_w,
            p_h,
            HitAction::PowerMain,
            HitCursor::Arrow,
        ));

        let arr_idx = hit_boxes.len();
        let arr_pressed = !is_dragging && pressed_idx == Some(arr_idx) && hover_idx == Some(arr_idx);
        let arr_fly_owner = matches!(active_flyout, Some(FlyoutKind::Power { .. }));
        let arr_hot = !is_dragging && (hover_idx == Some(arr_idx) || selected_idx == Some(arr_idx) || arr_fly_owner);
        draw_glass_button(surface, arr_x, p_y, arr_w, p_h, arr_hot, arr_pressed, &pal);
        draw_triangle(
            surface,
            (arr_x + p(9)) as f32,
            p_y as f32 + p_h as f32 * 0.5,
            true,
            2.25 * scale,
            pal.small_arrow,
        );
        hit_boxes.push(HitBox::new(
            arr_x,
            p_y,
            arr_w,
            p_h,
            HitAction::PowerMenu,
            HitCursor::Arrow,
        ));
    }
}

/// Localized display label for a Classic Start Menu right-column item key.
pub fn right_item_display_label(key: &str) -> &'static str {
    match key {
        "Documents" => i18n::t(MsgKey::Documents),
        "Pictures" => i18n::t(MsgKey::Pictures),
        "Videos" => i18n::t(MsgKey::Videos),
        "Downloads" => i18n::t(MsgKey::Downloads),
        "Recent Items" => i18n::tr("Recent Items"),
        "My PC" => i18n::tr("My PC"),
        "Control Panel" => i18n::tr("Control Panel"),
        "Settings" => i18n::t(MsgKey::Settings),
        "Uninstall a program" => i18n::tr("Uninstall a program"),
        "Run..." => i18n::tr("Run..."),
        _ => "",
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_glass_button(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hot: bool,
    pressed: bool,
    pal: &ClassicPalette,
) {
    let x0 = x + 1;
    let y0 = y + 1;
    let bw = (w - 2).max(4);
    let bh = (h - 2).max(4);
    if let (Some(rgb_norm), Some(rgb_hot)) = (pal.btn_rgb_stops, pal.btn_hot_rgb_stops) {
        let rgb_pressed: [(f32, Rgb); 4] = [
            (rgb_norm[0].0, blend_rgb((0, 0, 0), rgb_norm[0].1, 0.14)),
            (rgb_norm[1].0, blend_rgb((0, 0, 0), rgb_norm[1].1, 0.12)),
            (rgb_norm[2].0, blend_rgb((0, 0, 0), rgb_norm[2].1, 0.08)),
            (rgb_norm[3].0, blend_rgb((0, 0, 0), rgb_norm[3].1, 0.06)),
        ];
        let stops = if pressed {
            &rgb_pressed
        } else if hot {
            &rgb_hot
        } else {
            &rgb_norm
        };
        draw_rgb_stops_vgradient(surface, x0, y0, bw, bh, stops);
    } else {
        let pressed_stops: [(f32, u8); 4] = [
            (pal.btn_stops[0].0, pal.btn_stops[0].1.saturating_sub(18)),
            (pal.btn_stops[1].0, pal.btn_stops[1].1.saturating_sub(16)),
            (pal.btn_stops[2].0, pal.btn_stops[2].1.saturating_sub(10)),
            (pal.btn_stops[3].0, pal.btn_stops[3].1.saturating_sub(8)),
        ];
        let stops = if pressed {
            &pressed_stops
        } else if hot {
            &pal.btn_hot_stops
        } else {
            &pal.btn_stops
        };
        draw_stops_vgradient(surface, x0, y0, bw, bh, stops);
    }
    let side = if hot || pressed { pal.btn_side_hot } else { pal.btn_side };
    let top = if pressed {
        pal.btn_bottom
    } else if hot {
        pal.btn_top_hot
    } else {
        pal.btn_top
    };
    // Inner 1-device-px glass bevel rim
    surface.fill_rect(x0 + 1, y0, 1, bh, side);
    surface.fill_rect(x0 + bw - 2, y0, 1, bh, side);
    surface.fill_rect(x0, y0 + 1, bw, 1, top);
    surface.fill_rect(x0, y0 + bh - 2, bw, 1, pal.btn_bottom);
    // Outer 1-device-px box
    surface.stroke_rect(x0, y0, bw, bh, 1, pal.btn_box);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{key_table, MenuSettings};
    use nfua_common_rs::glass::{
        compute_padded_window_rect, shadow_pad_px, BackdropCapture, GlassConfig, GlassLiveMode,
        GlassStrength, PopupGlassCache,
    };
    use serde_json::{json, Map};
    use std::path::PathBuf;

    fn sample_cfg(preset: &str) -> MenuSettings {
        let mut raw = Map::new();
        raw.insert("layout".into(), json!("classic"));
        raw.insert("size".into(), json!(preset));
        MenuSettings::from_raw(&raw, &key_table())
    }

    fn sample_app(id: &str, name: &str, icon: &str, cat: &str) -> DesktopApp {
        DesktopApp {
            id: id.into(),
            name: name.into(),
            name_en: name.into(),
            generic: String::new(),
            exec: id.into(),
            icon: icon.into(),
            category: cat.into(),
            categories: vec![cat.into()],
            comment: String::new(),
            keywords: String::new(),
            search_alt: String::new(),
            path: PathBuf::from(format!("/usr/share/applications/{id}")),
            workdir: String::new(),
            terminal: false,
            actions: Vec::new(),
        }
    }

    fn sample_apps() -> Vec<DesktopApp> {
        vec![
            sample_app("steam.desktop", "Steam", "steam", "Games"),
            sample_app("nfua-commander.desktop", "NFUA Commander", "nfua-commander", "System"),
            sample_app("google-chrome.desktop", "Google Chrome", "google-chrome", "Internet"),
            sample_app("supermpv.desktop", "SuperMPV", "mpv", "Multimedia"),
            sample_app("discord.desktop", "Discord", "discord", "Internet"),
            sample_app("nfua-settings.desktop", "Settings", "preferences-system", "Settings"),
            sample_app("nfua-terminal.desktop", "Terminal", "utilities-terminal", "System"),
            sample_app("nfua-calc.desktop", "Calculator", "accessories-calculator", "Utilities"),
            sample_app("nfua-notepad.desktop", "Notepad", "accessories-text-editor", "Utilities"),
            sample_app("nfua-paint.desktop", "Paint", "applications-graphics", "Graphics"),
            sample_app("nfua-files.desktop", "Explorer", "system-file-manager", "System"),
        ]
    }

    fn write_bgra_png(path: &str, w: u32, h: u32, bgra: &[u8]) {
        let mut rgba = Vec::with_capacity(bgra.len());
        for px in bgra.as_chunks::<4>().0 {
            rgba.push(px[2]);
            rgba.push(px[1]);
            rgba.push(px[0]);
            rgba.push(255);
        }
        let file = std::fs::File::create(path).expect("create verification png");
        let bw = std::io::BufWriter::new(file);
        let mut enc = png::Encoder::new(bw, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().expect("png header");
        writer.write_image_data(&rgba).expect("png data");
    }

    #[test]
    fn test_classic_left_pane_clearance_and_rails_100_to_200_hidpi() {
        let mut eng = TextEngine::new(None).expect("TextEngine available");
        for preset in ["compact", "normal", "large"] {
            let cfg = sample_cfg(preset);
            for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
                let h = (cfg.height as f32 * scale).round() as i32;
                let lay = compute_classic_left_layout(h, &cfg, scale, UiStyle::Modern);

                // (a) First row comfortable top & left clearance from outer rounded corner
                let top_lpx = lay.list_y as f32 / scale;
                let icon_left_lpx = (lay.list_x + lay.icon_inset_from_pill) as f32 / scale;
                assert!(
                    top_lpx >= 10.0,
                    "{preset}@{scale}x top clearance {top_lpx:.2} lpx < 10 lpx"
                );
                assert!(
                    icon_left_lpx >= 18.0,
                    "{preset}@{scale}x icon left clearance {icon_left_lpx:.2} lpx < 18 lpx"
                );
                if preset == "normal" && (scale - 2.0).abs() < f32::EPSILON {
                    let top_icon_inset = lay.list_y + (30 * 2 - 24 * 2) / 2;
                    let left_icon_inset = lay.list_x + lay.icon_inset_from_pill - 10;
                    assert_eq!(
                        top_icon_inset, left_icon_inset,
                        "top_icon_inset ({top_icon_inset}) != left_icon_inset ({left_icon_inset})"
                    );
                }

                // (b) All Programs / Back arrow inset inside pill + balanced gap to text
                let tri_left_in_pill_lpx = (lay.allp_tri_x - lay.rail_x0) as f32 / scale;
                assert!(
                    tri_left_in_pill_lpx >= 10.0,
                    "{preset}@{scale}x tri left clearance {tri_left_in_pill_lpx:.2} lpx < 10 lpx"
                );
                let tri_right = lay.allp_tri_x + lay.allp_tri_size.round() as i32;
                let gap_lpx = (lay.allp_text_x - tri_right) as f32 / scale;
                assert!(
                    (8.0..=14.0).contains(&gap_lpx),
                    "{preset}@{scale}x arrow->label gap {gap_lpx:.2} lpx out of [8, 14]"
                );

                // (c) Program rows, All Programs/Back pill, dividers, and Search input share exact rails
                assert_eq!(lay.list_x, lay.rail_x0, "{preset}@{scale}x list_x == rail_x0");
                assert_eq!(lay.sb_x0, lay.rail_x0, "{preset}@{scale}x sb_x0 == rail_x0");
                assert_eq!(lay.list_w, lay.rail_w, "{preset}@{scale}x list_w == rail_w");
                assert_eq!(lay.sb_w, lay.rail_w, "{preset}@{scale}x sb_w == rail_w");

                // Dividers never collide with All Programs / Back hover pill
                let p1 = (1.0 * scale).round() as i32;
                let pill_top = lay.allp_y + p1;
                let pill_bot = lay.allp_y + lay.allp_h - p1;
                assert!(
                    pill_top - lay.sep_above_y >= (3.0 * scale).round() as i32,
                    "{preset}@{scale}x divider above collides with pill"
                );
                assert!(
                    lay.sep_below_y - pill_bot >= (3.0 * scale).round() as i32,
                    "{preset}@{scale}x divider below collides with pill"
                );

                // EN & UKR labels fit cleanly without ellipsis at 100%-200%
                let right_pad = (10.0 * scale).round() as i32;
                let avail = (lay.list_x + lay.list_w - right_pad - lay.allp_text_x).max(16);
                for lbl in ["All Programs", "Back", "Усі програми", "Назад"] {
                    let elided = eng.elide_right(
                        lbl,
                        avail,
                        cfg.font_px as f32,
                        scale,
                        FontRole::UiRegular,
                    );
                    assert_eq!(elided, lbl, "{preset}@{scale}x label {lbl:?} clipped: {elided:?}");
                }
            }
        }
    }

    #[test]
    fn test_classic_all_programs_and_back_arrow_cap_height_vertical_centering() {
        let cfg = sample_cfg("normal");
        let mut eng = Some(TextEngine::new(None).expect("TextEngine available"));
        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            let w = (cfg.width as f32 * scale).round() as i32;
            let h = (cfg.height as f32 * scale).round() as i32;
            let lay = compute_classic_left_layout(h, &cfg, scale, UiStyle::Modern);
            let f_lpx = cfg.font_px as f32;
            let (baseline, cap_h) = {
                let e = eng.as_mut().expect("engine");
                (
                    e.optical_baseline_y(lay.allp_y, lay.allp_h, f_lpx, scale, FontRole::UiRegular),
                    e.cap_height_phys(f_lpx, scale, FontRole::UiRegular),
                )
            };
            let cap_mid = baseline as f32 - cap_h as f32 * 0.5;

            for is_home in [true, false] {
                let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                surf.clear((16, 20, 28));
                let tri_cy = cap_center_y(&mut eng, lay.allp_y, lay.allp_h, f_lpx, scale);
                draw_triangle(
                    &mut surf,
                    lay.allp_tri_x as f32,
                    tri_cy,
                    is_home,
                    lay.allp_tri_size,
                    (255, 255, 255),
                );
                let mut min_x = i32::MAX;
                let mut min_y = i32::MAX;
                let mut max_y = i32::MIN;
                let px = surf.pixels();
                for py in lay.allp_y..(lay.allp_y + lay.allp_h) {
                    for x in lay.rail_x0..(lay.allp_text_x - 2) {
                        let o = ((py * w + x) * 4) as usize;
                        if px[o + 2] > 60 {
                            min_x = min_x.min(x);
                            min_y = min_y.min(py);
                            max_y = max_y.max(py);
                        }
                    }
                }
                assert!(min_y <= max_y, "triangle pixels not found at {scale}x home={is_home}");
                let ink_mid = (min_y + max_y) as f32 * 0.5;
                assert!(
                    (ink_mid - cap_mid).abs() <= 1.0,
                    "{scale}x home={is_home} arrow vertical skew {:.2} px > 1.0 (ink_mid={ink_mid:.2}, cap_mid={cap_mid:.2})",
                    (ink_mid - cap_mid).abs()
                );
                assert!(
                    min_x >= lay.rail_x0 + (10.0 * scale).floor() as i32,
                    "{scale}x home={is_home} arrow min_x={min_x} too close to pill edge {}",
                    lay.rail_x0
                );
            }
        }
    }

    #[test]
    fn test_classic_render_optics_verify_pngs() {
        let cfg = sample_cfg("normal");
        let apps = sample_apps();
        let pinned = apps[..6].to_vec();
        let recent = apps[6..10].to_vec();
        let scale = 2.0f32;
        let card_w = (cfg.width as f32 * scale).round() as u32;
        let card_h = (cfg.height as f32 * scale).round() as u32;
        let pad = shadow_pad_px(scale, true, true);
        let pr = compute_padded_window_rect(40, 40, card_w, card_h, 3840, 2160, pad);
        let corner_r = glass::popup_corner_radius(true, card_w as i32, card_h as i32, scale);

        // Rich subtle dark wallpaper backdrop so glass translucency, G2 corners, and shadow read clearly
        let mut bg_bgra = vec![0u8; (pr.win_w as usize) * (pr.win_h as usize) * 4];
        for y in 0..pr.win_h {
            for x in 0..pr.win_w {
                let u = x as f32 / pr.win_w as f32;
                let v = y as f32 / pr.win_h as f32;
                let r = (24.0 + 36.0 * u + 16.0 * (1.0 - v)).round() as u8;
                let g = (38.0 + 48.0 * v + 22.0 * u).round() as u8;
                let b = (68.0 + 70.0 * (1.0 - u * 0.5) + 25.0 * v).round() as u8;
                let o = ((y * pr.win_w + x) * 4) as usize;
                bg_bgra[o] = b;
                bg_bgra[o + 1] = g;
                bg_bgra[o + 2] = r;
                bg_bgra[o + 3] = 255;
            }
        }
        let cap = BackdropCapture {
            width: pr.win_w,
            height: pr.win_h,
            bgra: bg_bgra,
        };
        let glass_cfg = GlassConfig {
            glass_enabled: true,
            glass_strength: GlassStrength::Balanced,
            glass_live_wallpaper: GlassLiveMode::Live144Hz,
        };
        let mut glass_cache = PopupGlassCache::new();
        assert!(glass_cache.prepare_card_from_capture(
            &cap,
            pr.card_ox,
            pr.card_oy,
            card_w,
            card_h,
            corner_r,
            scale,
            false,
            glass_cfg,
        ));

        let mut eng = TextEngine::new(None);
        let mut icons = IconCache::new();
        let render_panel = |eng: &mut Option<TextEngine>,
                            icons: &mut IconCache,
                            page: PageMode,
                            hover_fn: &dyn Fn(&[HitBox]) -> Option<usize>|
         -> ShmSurface {
            let mut hbs = Vec::new();
            let mut metrics = SearchTextMetrics::default();
            let mut sb = None;
            let mut probe_card = ShmSurface::new_offscreen(card_w, card_h);
            paint_classic_with_glass(
                &mut probe_card,
                eng,
                icons,
                &cfg,
                ThemeMode::Dark,
                UiStyle::Modern,
                (0x3a, 0x8d, 0xf5),
                None,
                scale,
                page,
                "",
                0,
                None,
                &[],
                &pinned,
                &recent,
                &apps,
                None,
                0,
                None,
                None,
                None,
                &ClassicDragVisual::default(),
                None,
                false,
                false,
                &mut hbs,
                &mut metrics,
                &mut sb,
                Some(&glass_cache),
            );
            let h_idx = hover_fn(&hbs);
            hbs.clear();
            let mut card = ShmSurface::new_offscreen(card_w, card_h);
            paint_classic_with_glass(
                &mut card,
                eng,
                icons,
                &cfg,
                ThemeMode::Dark,
                UiStyle::Modern,
                (0x3a, 0x8d, 0xf5),
                None,
                scale,
                page,
                "",
                0,
                None,
                &[],
                &pinned,
                &recent,
                &apps,
                None,
                0,
                None,
                h_idx,
                None,
                &ClassicDragVisual::default(),
                None,
                false,
                false,
                &mut hbs,
                &mut metrics,
                &mut sb,
                Some(&glass_cache),
            );
            let mut win = ShmSurface::new_offscreen(pr.win_w, pr.win_h);
            win.pixels_mut().copy_from_slice(&cap.bgra);
            assert!(glass_cache.composite_card_into(&card, &mut win));
            win
        };

        let p_normal = render_panel(&mut eng, &mut icons, PageMode::Home, &|_| None);
        let p_hover_steam = render_panel(&mut eng, &mut icons, PageMode::Home, &|_| Some(0));
        let p_hover_allp = render_panel(&mut eng, &mut icons, PageMode::Home, &|hbs| {
            hbs.iter().position(|b| matches!(b.action, HitAction::ToggleAllPrograms))
        });

        // Composite 3 panels side-by-side at true 200% lossless pixels
        let gap = 24u32;
        let out_w = pr.win_w * 3 + gap * 2;
        let out_h = pr.win_h;
        let mut sheet = vec![20u8; (out_w as usize) * (out_h as usize) * 4];
        for (idx, panel) in [&p_normal, &p_hover_steam, &p_hover_allp].iter().enumerate() {
            let ox = idx as u32 * (pr.win_w + gap);
            let src = panel.pixels();
            for y in 0..pr.win_h {
                let s0 = (y * pr.win_w * 4) as usize;
                let d0 = ((y * out_w + ox) * 4) as usize;
                sheet[d0..d0 + (pr.win_w * 4) as usize]
                    .copy_from_slice(&src[s0..s0 + (pr.win_w * 4) as usize]);
            }
        }
        write_bgra_png("/tmp/startmenu_optics_verify.png", out_w, out_h, &sheet);

        let p_back = render_panel(&mut eng, &mut icons, PageMode::AllPrograms, &|hbs| {
            hbs.iter().position(|b| matches!(b.action, HitAction::ToggleAllPrograms))
        });
        write_bgra_png(
            "/tmp/startmenu_back_verify.png",
            pr.win_w,
            pr.win_h,
            p_back.pixels(),
        );

        assert!(std::path::Path::new("/tmp/startmenu_optics_verify.png").exists());
        assert!(std::path::Path::new("/tmp/startmenu_back_verify.png").exists());
    }
}
