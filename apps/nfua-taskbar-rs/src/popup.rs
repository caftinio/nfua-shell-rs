//! Zero-flicker MIT-SHM override-redirect popups for `nfua-taskbar-rs`:
//! - `TooltipPopup`: crisp 200% HiDPI hover tooltips (including R25 `"Window hidden — process still running"`).
//! - `WindowPreviewPopup`: live hover window thumbnail strip with XComposite frame redirection,
//!   thumbnail caching (ZERO recursive self-capture!), paint-before-map, and stable hover.
//! - `TrayOverflowPopup`: 3-column grid of hidden SNI tray icons with interactive drag-to-hide /
//!   drag-to-show / reorder support and zero-flicker in-place updates.
//! - `ClockFlyoutPopup`: native Solar Clock details flyout & System Clock + Calendar grid.
//!
//! Every popup uses `BackPixmap::NONE`, paints into its offscreen `ShmSurface` BEFORE mapping,
//! never unmaps/remaps while visible, and releases SHM + trims heap on hide.

use std::collections::HashMap;

use x11rb::connection::Connection;
use x11rb::protocol::composite::{self, ConnectionExt as CompositeExt, Redirect};
use x11rb::protocol::shape::{ConnectionExt as ShapeExt, SK, SO};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ClipOrdering, ConfigureWindowAux, ConnectionExt, EventMask,
    ImageFormat, MapState, Rectangle, StackMode, Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

use nfua_common_rs::glass::{self, GlassConfig, PopupGlassCache, WallpaperBlurReader};
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, fill_rounded_rect_alpha, mix_rgb, stroke_rounded_rect,
    ModernTokens,
};
use nfua_common_rs::shm_surface::{self, create_popup_window, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, UiStyle};

use nfua_common_rs::pulse::{Snapshot, Vol};
use nfua_common_rs::snap;
use crate::battery::DeviceBattery;
use crate::bt_stereo;
use crate::calendar::{add_days_ymd, weekday_mon0, CalOccurrence, CalendarStore};
use crate::config::BarEdge;
use crate::glyphs::{
    blit_straight_rgba_alpha, draw_rounded_tile, draw_text_centered_hv, draw_text_centered_v,
    scale_rgba, IconRgba, Rgb,
};
use crate::micfx;
use crate::routing::{self, Routes};
use crate::solar::{draw_compact_solar_sky, format_hhmm, format_span, SolarState};

// ---------------------------------------------------------------------------
// Palette helper matching Python style.css / style-light.css + colors.flyout
// ---------------------------------------------------------------------------

pub(crate) struct PopupColors {
    pub(crate) bg: Rgb,
    pub(crate) border: Rgb,
    pub(crate) hover: Rgb,
    pub(crate) active: Rgb,
    pub(crate) text: Rgb,
    pub(crate) dim: Rgb,
    pub(crate) accent: Rgb,
    pub(crate) close_hover: Rgb,
    pub(crate) thumb_bg: Rgb,
}

/// Extra events of the click-opened flyouts (clock, volume, battery, drives, tray overflow): they
/// take the keyboard focus while open, so Escape reaches them and a click into another app
/// (focus moving away) closes them.
pub fn flyout_key_events() -> EventMask {
    EventMask::KEY_PRESS | EventMask::FOCUS_CHANGE
}

pub(crate) fn popup_colors(mode: ThemeMode, flyout_override: Option<Rgb>, accent: Rgb) -> PopupColors {
    if mode == ThemeMode::Dark {
        let bg = flyout_override.unwrap_or((0x2b, 0x2b, 0x2b));
        let safe_accent = theme::ensure_visible_on_bg(accent, bg, 3.5);
        PopupColors {
            bg,
            border: (0x5a, 0x5a, 0x5a),
            hover: (0x41, 0x41, 0x41),
            active: (0x3a, 0x3a, 0x3a),
            text: (0xff, 0xff, 0xff),
            dim: (0xa8, 0xa8, 0xa8),
            accent: safe_accent,
            close_hover: (0xc4, 0x2b, 0x1c),
            thumb_bg: (0x1a, 0x1a, 0x1a),
        }
    } else {
        let bg = flyout_override.unwrap_or((0xf2, 0xf2, 0xf2));
        let safe_accent = theme::ensure_visible_on_bg(accent, bg, 3.5);
        PopupColors {
            bg,
            border: (0x76, 0x76, 0x76),
            hover: (0xd0, 0xd0, 0xd0),
            active: (0xbc, 0xd9, 0xf1),
            text: (0x00, 0x00, 0x00),
            dim: (0x57, 0x57, 0x57),
            accent: safe_accent,
            close_hover: (0xc4, 0x2b, 0x1c),
            thumb_bg: (0xe2, 0xe2, 0xe2),
        }
    }
}

/// Resolve Code C — Soft Fluent `ModernTokens` for shell flyouts, honoring
/// dark & Cozy Warm / Pastel `modern_colors` from `shell/theme.json`.
pub(crate) fn modern_tokens_for(mode: ThemeMode, accent: Rgb) -> ModernTokens {
    let want_light = mode == ThemeMode::Light;
    let want_hex = crate::palette::rgb_to_hex(accent);
    crate::palette::resolve_shell_modern_tokens(want_light, &want_hex)
}

/// Apply or clear an X11 SHAPE rounded-corner bounding mask (works without a compositor).
pub(crate) fn apply_popup_shape(conn: &RustConnection, win: Window, w: i32, h: i32, radius_px: i32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius_px.clamp(0, (w / 2).min(h / 2));
    if r <= 0 {
        let full = [Rectangle {
            x: 0,
            y: 0,
            width: w as u16,
            height: h as u16,
        }];
        let _ = conn.shape_rectangles(
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::YX_BANDED,
            win,
            0,
            0,
            &full,
        );
        return;
    }
    let mut rects: Vec<Rectangle> = Vec::with_capacity((r as usize) * 2 + 1);
    let rf = r as f32;
    for row in 0..r {
        let dy = rf - (row as f32 + 0.5);
        let dx = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).floor().max(0.0) as i32;
        let x = dx.min(w - 1);
        let rw = (w - 2 * x).max(1);
        rects.push(Rectangle {
            x: x as i16,
            y: row as i16,
            width: rw as u16,
            height: 1,
        });
    }
    if h > 2 * r {
        rects.push(Rectangle {
            x: 0,
            y: r as i16,
            width: w as u16,
            height: (h - 2 * r) as u16,
        });
    }
    for i in 0..r {
        let row = h - r + i;
        let dy = i as f32 + 0.5;
        let dx = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).floor().max(0.0) as i32;
        let x = dx.min(w - 1);
        let rw = (w - 2 * x).max(1);
        rects.push(Rectangle {
            x: x as i16,
            y: row as i16,
            width: rw as u16,
            height: 1,
        });
    }
    let _ = conn.shape_rectangles(
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::YX_BANDED,
        win,
        0,
        0,
        &rects,
    );
}

/// Shared Uncomposited Liquid Glass state for taskbar flyout popups (`PopupGlassCache` +
/// padded outer shadow card + zero-XShape smooth G2 corners + live wallpaper SHM refresh).
#[derive(Default)]
pub(crate) struct PopupGlassHost {
    pub(crate) cache: PopupGlassCache,
    card_surf: Option<ShmSurface>,
    pub(crate) screen_num: usize,
    pub(crate) glass_cfg: GlassConfig,
    pub(crate) fullscreen_active: bool,
    cached_card_rect: Option<[i32; 4]>,
    cached_radius: i32,
    cached_light: bool,
    pub(crate) win_rect: [i32; 4],
}

impl PopupGlassHost {
    pub(crate) fn set_glass(&mut self, cfg: GlassConfig, fullscreen_active: bool) {
        self.glass_cfg = cfg;
        self.fullscreen_active = fullscreen_active;
    }

    pub(crate) fn to_card_xy(&self, wx: i32, wy: i32) -> (i32, i32) {
        let (ox, oy) = self.cache.card_offset();
        (wx - ox, wy - oy)
    }

    pub(crate) fn refresh_wallpaper_glass(
        &mut self,
        reader: &mut WallpaperBlurReader,
        card_rect: [i32; 4],
    ) -> bool {
        if self.cache.is_active() && self.glass_cfg.glass_enabled && !self.fullscreen_active {
            self.cache
                .refresh_from_wallpaper_shm(reader, card_rect[0], card_rect[1], self.glass_cfg)
        } else {
            false
        }
    }

    pub(crate) fn clear(&mut self, conn: &RustConnection) {
        self.cache.clear();
        if let Some(mut cs) = self.card_surf.take() {
            cs.release(conn);
        }
        self.cached_card_rect = None;
        self.cached_radius = 0;
        self.win_rect = [0; 4];
    }

    /// Capture backdrop if needed (unmapping briefly only when already mapped and card rect/radius
    /// changed so self-capture cannot occur), render card pixels, composite soft G2 shadow +
    /// Fresnel rim when glass is active, configure/shape window, map, and present.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn present_frame<F>(
        &mut self,
        conn: &RustConnection,
        win: Window,
        gc: u32,
        depth: u8,
        surf: &mut ShmSurface,
        shaped_radius: &mut i32,
        card_rect: [i32; 4],
        was_mapped: bool,
        ui_style: UiStyle,
        corner_r: i32,
        scale: f32,
        mode: ThemeMode,
        mut draw_card: F,
    ) where
        F: FnMut(&mut ShmSurface, Option<&PopupGlassCache>) -> i32,
    {
        let light = matches!(mode, ThemeMode::Light);
        let modern = ui_style.is_modern();
        let prev_win_rect = if was_mapped { self.win_rect } else { [0; 4] };
        let use_glass = modern && self.glass_cfg.glass_enabled && !self.fullscreen_active;
        let mut did_unmap = false;

        if use_glass {
            let need_recapture = !self.cache.is_active()
                || self.cached_card_rect != Some(card_rect)
                || self.cached_radius != corner_r
                || self.cached_light != light;
            if need_recapture {
                if was_mapped {
                    let _ = conn.unmap_window(win);
                    let _ = conn.sync();
                    did_unmap = true;
                }
                self.cache.capture_card_with_pad(
                    conn,
                    self.screen_num,
                    card_rect[0],
                    card_rect[1],
                    card_rect[2].max(1) as u32,
                    card_rect[3].max(1) as u32,
                    modern,
                    corner_r,
                    scale,
                    light,
                    self.glass_cfg,
                );
                if self.cache.is_active() {
                    let (ox, oy) = self.cache.card_offset();
                    let (ww, wh) = self.cache.window_size();
                    self.win_rect = [card_rect[0] - ox, card_rect[1] - oy, ww as i32, wh as i32];
                    self.cached_card_rect = Some(card_rect);
                    self.cached_radius = corner_r;
                    self.cached_light = light;
                } else {
                    self.cached_card_rect = None;
                    self.win_rect = card_rect;
                }
            }
        } else {
            self.cache.clear();
            self.cached_card_rect = None;
            self.win_rect = card_rect;
        }

        let target_shape_r = if self.cache.is_active() {
            let cs = self.card_surf.get_or_insert_with(|| ShmSurface::new(conn));
            cs.ensure_size(conn, card_rect[2].max(1) as u32, card_rect[3].max(1) as u32);
            self.cache.blit_card_into(cs);
            let _ = draw_card(cs, Some(&self.cache));
            surf.ensure_size(
                conn,
                self.win_rect[2].max(1) as u32,
                self.win_rect[3].max(1) as u32,
            );
            self.cache.composite_card_into(cs, surf);
            0
        } else {
            surf.ensure_size(conn, card_rect[2].max(1) as u32, card_rect[3].max(1) as u32);
            let r = draw_card(surf, None);
            if modern { r } else { 0 }
        };

        let size_changed =
            prev_win_rect[2] != self.win_rect[2] || prev_win_rect[3] != self.win_rect[3];
        if !was_mapped || did_unmap || prev_win_rect != self.win_rect {
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(self.win_rect[0])
                    .y(self.win_rect[1])
                    .width(self.win_rect[2].max(1) as u32)
                    .height(self.win_rect[3].max(1) as u32)
                    .stack_mode(StackMode::ABOVE),
            );
        }
        if (target_shape_r > 0 || *shaped_radius > 0)
            && (!was_mapped || size_changed || *shaped_radius != target_shape_r)
        {
            apply_popup_shape(
                conn,
                win,
                self.win_rect[2],
                self.win_rect[3],
                target_shape_r,
            );
            *shaped_radius = target_shape_r;
        }
        if !was_mapped || did_unmap {
            let _ = conn.map_window(win);
        }
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    }
}

/// Draw a Code C — Soft Fluent floating flyout outer card (`tok.r_window` = 14 lpx)
/// with `tok.card` surface and `tok.border_strong` border.
/// Returns the resolved physical corner radius in pixels (for X11 SHAPE sync).
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_modern_flyout_frame(
    surf: &mut ShmSurface,
    w: i32,
    h: i32,
    scale: f32,
    tok: &ModernTokens,
    bg_override: Option<Rgb>,
    border_override: Option<Rgb>,
    border_w: i32,
) -> i32 {
    draw_modern_flyout_frame_ex(
        surf,
        w,
        h,
        scale,
        tok,
        bg_override,
        border_override,
        border_w,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_modern_flyout_frame_ex(
    surf: &mut ShmSurface,
    w: i32,
    h: i32,
    scale: f32,
    tok: &ModernTokens,
    bg_override: Option<Rgb>,
    border_override: Option<Rgb>,
    border_w: i32,
    corner_r_override: Option<i32>,
    glass_bg: Option<&PopupGlassCache>,
) -> i32 {
    let r = corner_r_override.unwrap_or_else(|| ModernTokens::radius_px(tok.r_window, w, h, scale));
    let bg = bg_override.unwrap_or(tok.card);
    let border = border_override.unwrap_or(tok.border_strong);
    let bw = border_w.max(1);
    if glass_bg.is_some() {
        // Glass backdrop was already blitted via `blit_card_into`; `composite_card_into`
        // handles smooth G2 AA corners, Fresnel rim, and shadow. Draw explicit highlight
        // ring only when an override border (e.g. DnD drop accent) is active.
        if let Some(ov) = border_override {
            glass::stroke_rounded_rect_rgba(surf, 0, 0, w, h, r, bw as f32, (ov.0, ov.1, ov.2, 225));
        }
        return r;
    }
    surf.clear(tok.canvas);
    fill_rounded_rect(surf, 0, 0, w, h, r, bg);
    stroke_rounded_rect(surf, 0, 0, w, h, r, bw, border);
    r
}

fn glass_accent_ink(tok: &ModernTokens, glass_bg: Option<&PopupGlassCache>) -> Rgb {
    if glass_bg.is_some() {
        if tok.is_light {
            mix_rgb(tok.accent, (0, 0, 0), 0.22)
        } else {
            mix_rgb(tok.accent, (255, 255, 255), 0.42)
        }
    } else {
        tok.accent
    }
}

/// Clamped corner radius for small `TrayOverflowPopup` windows so a single-icon
/// box never turns into a bloated circle/squircle.
fn overflow_corner_radius(w: i32, h: i32, scale: f32, ui_style: UiStyle, tok: &ModernTokens) -> i32 {
    if !ui_style.is_modern() {
        return 0;
    }
    let p = |l: f32| (l * scale).round() as i32;
    ModernTokens::radius_px(tok.r_window, w, h, scale)
        .min(p(12.0))
        .min((w.min(h) / 4).max(p(6.0)))
}

#[allow(clippy::too_many_arguments)]
fn draw_modern_section_card_ex(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r_lpx: i32,
    scale: f32,
    tok: &ModernTokens,
    glass_bg: Option<&PopupGlassCache>,
    hot: bool,
    border_override: Option<Rgb>,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let bdr = (1.0 * scale).round().max(1.0) as i32;
    if glass_bg.is_some() {
        let cr = ModernTokens::radius_px(r_lpx, w, h, scale);
        let fill = if tok.is_light {
            if hot { (255, 255, 255, 190) } else { (255, 255, 255, 140) }
        } else if hot {
            (255, 255, 255, 36)
        } else {
            (255, 255, 255, 18)
        };
        let rim = border_override.map_or(
            if tok.is_light { (0, 0, 0, 38) } else { (255, 255, 255, 42) },
            |c| (c.0, c.1, c.2, 220),
        );
        glass::blend_rounded_rect_rgba(surf, x, y, w, h, cr, fill);
        glass::stroke_rounded_rect_rgba(surf, x, y, w, h, cr, bdr as f32, rim);
    } else if !hot && border_override.is_none() && r_lpx == tok.r_card {
        draw_modern_section_card(surf, x, y, w, h, scale, tok);
    } else {
        let cr = ModernTokens::radius_px(r_lpx, w, h, scale);
        let bg = if hot { tok.hover } else { tok.card2 };
        let rim = border_override.unwrap_or(tok.border);
        fill_rounded_rect(surf, x, y, w, h, cr, bg);
        stroke_rounded_rect(surf, x, y, w, h, cr, bdr, rim);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_modern_pill_ex(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r: i32,
    bdr: i32,
    fill_solid: Rgb,
    fill_glass: (u8, u8, u8, u8),
    border_solid: Option<Rgb>,
    border_glass: Option<(u8, u8, u8, u8)>,
    glass_bg: Option<&PopupGlassCache>,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    if glass_bg.is_some() {
        glass::blend_rounded_rect_rgba(surf, x, y, w, h, r, fill_glass);
        if let Some(bg) = border_glass {
            glass::stroke_rounded_rect_rgba(surf, x, y, w, h, r, bdr as f32, bg);
        }
    } else {
        fill_rounded_rect(surf, x, y, w, h, r, fill_solid);
        if let Some(bs) = border_solid {
            stroke_rounded_rect(surf, x, y, w, h, r, bdr, bs);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_modern_boost_slider(
    surf: &mut ShmSurface,
    r: [i32; 4],
    value: u16,
    max: u16,
    scale: f32,
    tok: &ModernTokens,
    danger: Rgb,
    disabled: Rgb,
    enabled: bool,
    compact: bool,
    glass_bg: Option<&PopupGlassCache>,
) {
    let [tx, ty, tw, th] = r;
    if tw <= 0 || th <= 0 {
        return;
    }
    let max = max.max(100);
    let p = |l: f32| (l * scale).round() as i32;
    let rail_h = p(if compact { 5.0 } else { 6.0 }).clamp(4, th);
    let ry = ty + (th - rail_h) / 2;
    let rail_r = rail_h / 2;
    let x_at = |v: u16| tx + ((tw as f32) * (v.min(max) as f32 / max as f32)).round() as i32;
    let (x100, xv) = (x_at(100), x_at(value));
    let fill = if enabled { tok.accent } else { disabled };
    if glass_bg.is_some() {
        let base = if tok.is_light { (0, 0, 0, 38) } else { (255, 255, 255, 42) };
        glass::blend_rounded_rect_rgba(surf, tx, ry, tw, rail_h, rail_r, base);
        if max > 100 && tx + tw > x100 {
            glass::blend_rounded_rect_rgba(
                surf,
                x100,
                ry,
                tx + tw - x100,
                rail_h,
                rail_r,
                (danger.0, danger.1, danger.2, 82),
            );
        }
    } else {
        let track_bg = if tok.is_light {
            tok.border_strong
        } else {
            mix_rgb(tok.card2, tok.border_strong, 0.75)
        };
        fill_rounded_rect(surf, tx, ry, tw, rail_h, rail_r, track_bg);
        if max > 100 && tx + tw > x100 {
            fill_rounded_rect(
                surf,
                x100,
                ry,
                tx + tw - x100,
                rail_h,
                rail_r,
                mix_rgb(track_bg, danger, 0.35),
            );
        }
    }
    let lit = xv.min(x100) - tx;
    if lit > 0 {
        fill_rounded_rect(surf, tx, ry, lit.max(rail_h).min(tw), rail_h, rail_r, fill);
    }
    if xv > x100 {
        fill_rounded_rect(surf, x100, ry, (xv - x100).max(rail_h), rail_h, rail_r, danger);
    }
    let outer_d = p(if compact { 14.0 } else { 18.0 }).max(12);
    let ring = p(2.0).max(2);
    let cx = xv.clamp(tx + outer_d / 2, tx + tw - outer_d / 2);
    let ox = cx - outer_d / 2;
    let oy = ty + (th - outer_d) / 2;
    fill_rounded_rect(surf, ox, oy, outer_d, outer_d, outer_d / 2, (255, 255, 255));
    if tok.is_light {
        stroke_rounded_rect(
            surf,
            ox,
            oy,
            outer_d,
            outer_d,
            outer_d / 2,
            p(1.0).max(1),
            tok.border_strong,
        );
    }
    let inner_d = (outer_d - ring * 2).max(4);
    let thumb_col = if value > 100 { danger } else { fill };
    fill_rounded_rect(
        surf,
        ox + ring,
        oy + ring,
        inner_d,
        inner_d,
        inner_d / 2,
        thumb_col,
    );
}



/// Draw a nested `12 lpx` (`r_card`) Code C elevated section card (`tok.card2` + `tok.border`)
/// via shared `modern_ui::draw_card`.
fn draw_modern_section_card(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
    tok: &ModernTokens,
) {
    let mut inner = *tok;
    inner.card = tok.card2;
    draw_card(surf, x, y, w, h, scale, &inner);
}

/// Draw a Code C full-pill slider track with a circular white-ringed accent thumb.
#[allow(clippy::too_many_arguments)]
fn draw_modern_slider(
    surf: &mut ShmSurface,
    tx: i32,
    row_y: i32,
    tw: i32,
    row_h: i32,
    frac: f32,
    scale: f32,
    tok: &ModernTokens,
    compact: bool,
) {
    let p = |l: f32| (l * scale).round() as i32;
    let track_h = p(if compact { 5.0 } else { 6.0 }).max(4);
    let track_y = row_y + (row_h - track_h) / 2;
    let track_r = track_h / 2;
    let track_bg = if tok.is_light {
        tok.border_strong
    } else {
        mix_rgb(tok.card2, tok.border_strong, 0.75)
    };
    fill_rounded_rect(surf, tx, track_y, tw, track_h, track_r, track_bg);
    let fill_w = ((tw as f32) * frac.clamp(0.0, 1.0)).round() as i32;
    if fill_w > 0 {
        fill_rounded_rect(
            surf,
            tx,
            track_y,
            fill_w.max(track_h).min(tw),
            track_h,
            track_r,
            tok.accent,
        );
    }
    let outer_d = p(if compact { 14.0 } else { 18.0 }).max(12);
    let ring = p(2.0).max(2);
    let cx = (tx + fill_w).clamp(tx + outer_d / 2, tx + tw - outer_d / 2);
    let ox = cx - outer_d / 2;
    let oy = row_y + (row_h - outer_d) / 2;
    fill_rounded_rect(surf, ox, oy, outer_d, outer_d, outer_d / 2, (255, 255, 255));
    if tok.is_light {
        stroke_rounded_rect(
            surf,
            ox,
            oy,
            outer_d,
            outer_d,
            outer_d / 2,
            p(1.0).max(1),
            tok.border_strong,
        );
    }
    let inner_d = (outer_d - ring * 2).max(4);
    fill_rounded_rect(
        surf,
        ox + ring,
        oy + ring,
        inner_d,
        inner_d,
        inner_d / 2,
        tok.accent,
    );
}

/// Blit straight RGBA pixels clipped anti-aliased inside a rounded rectangle frame.
#[allow(clippy::too_many_arguments)]
fn blit_rgba_clipped_rounded(
    surf: &mut ShmSurface,
    dx: i32,
    dy: i32,
    img: &IconRgba,
    clip_x: i32,
    clip_y: i32,
    clip_w: i32,
    clip_h: i32,
    radius: i32,
) {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let r = radius.clamp(0, (clip_w.min(clip_h) / 2).max(0));
    let rf = r as f32;
    let cx_l = clip_x as f32 + rf;
    let cx_r = (clip_x + clip_w) as f32 - rf;
    let cy_t = clip_y as f32 + rf;
    let cy_b = (clip_y + clip_h) as f32 - rf;
    let dst = surf.pixels_mut();
    for iy in 0..img.h as i32 {
        let py = dy + iy;
        if py < clip_y || py >= clip_y + clip_h || py < 0 || py >= sh {
            continue;
        }
        let fy = py as f32 + 0.5;
        let cdy = if fy < cy_t {
            cy_t - fy
        } else if fy > cy_b {
            fy - cy_b
        } else {
            0.0
        };
        for ix in 0..img.w as i32 {
            let px = dx + ix;
            if px < clip_x || px >= clip_x + clip_w || px < 0 || px >= sw {
                continue;
            }
            let cov = if cdy == 0.0 || r == 0 {
                1.0
            } else {
                let fx = px as f32 + 0.5;
                let cdx = if fx < cx_l {
                    cx_l - fx
                } else if fx > cx_r {
                    fx - cx_r
                } else {
                    0.0
                };
                if cdx == 0.0 {
                    1.0
                } else {
                    let d = (cdx * cdx + cdy * cdy).sqrt();
                    (rf + 0.5 - d).clamp(0.0, 1.0)
                }
            };
            if cov <= 0.001 {
                continue;
            }
            let soff = ((iy as u32 * img.w + ix as u32) as usize) * 4;
            let raw_a = img.rgba[soff + 3] as f32 / 255.0;
            let a = (raw_a * cov).clamp(0.0, 1.0);
            if a <= 0.001 {
                continue;
            }
            let doff = ((py * sw + px) as usize) * 4;
            if a >= 0.999 {
                dst[doff] = img.rgba[soff + 2];
                dst[doff + 1] = img.rgba[soff + 1];
                dst[doff + 2] = img.rgba[soff];
                dst[doff + 3] = 255;
            } else {
                let inv = 1.0 - a;
                dst[doff] = ((img.rgba[soff + 2] as f32) * a + (dst[doff] as f32) * inv)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                dst[doff + 1] = ((img.rgba[soff + 1] as f32) * a + (dst[doff + 1] as f32) * inv)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                dst[doff + 2] = ((img.rgba[soff] as f32) * a + (dst[doff + 2] as f32) * inv)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn anchor_popup_pos_styled(
    anchor_root: [i32; 4],
    pop_w: i32,
    pop_h: i32,
    edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    classic_gap: i32,
    scale: f32,
    ui_style: UiStyle,
) -> (i32, i32) {
    let (gap, margin) = if ui_style.is_modern() {
        let m = (6.0 * scale).round().max(6.0) as i32;
        (m, m)
    } else {
        (classic_gap, 4)
    };
    let [ax, ay, aw, ah] = anchor_root;
    let (raw_x, raw_y) = match edge {
        BarEdge::Bottom => (ax + (aw - pop_w) / 2, ay - pop_h - gap),
        BarEdge::Top => (ax + (aw - pop_w) / 2, ay + ah + gap),
        BarEdge::Left => (ax + aw + gap, ay + (ah - pop_h) / 2),
        BarEdge::Right => (ax - pop_w - gap, ay + (ah - pop_h) / 2),
    };
    let x = raw_x.clamp(margin, (scr_w - pop_w - margin).max(margin));
    let y = raw_y.clamp(margin, (scr_h - pop_h - margin).max(margin));
    (x, y)
}

/// Box area-averaged downscale from BGRX X11 image data to straight RGBA.
/// Prevents aliased jagged text in hover thumbnails.
fn box_downscale_bgrx_to_rgba(raw: &[u8], sw: u32, sh: u32, tw: u32, th: u32) -> IconRgba {
    let mut rgba = vec![0u8; (tw as usize) * (th as usize) * 4];
    let sx_f = sw as f32 / tw as f32;
    let sy_f = sh as f32 / th as f32;
    for dy in 0..th {
        let y0 = ((dy as f32) * sy_f).floor() as u32;
        let y1 = (((dy + 1) as f32) * sy_f).ceil().clamp((y0 + 1) as f32, sh as f32) as u32;
        // Cap samples per pixel to keep 4K downscale sub-millisecond
        let y_step = ((y1 - y0) / 4).max(1);
        for dx in 0..tw {
            let x0 = ((dx as f32) * sx_f).floor() as u32;
            let x1 = (((dx + 1) as f32) * sx_f).ceil().clamp((x0 + 1) as f32, sw as f32) as u32;
            let x_step = ((x1 - x0) / 4).max(1);
            let mut r_sum = 0u32;
            let mut g_sum = 0u32;
            let mut b_sum = 0u32;
            let mut cnt = 0u32;
            let mut sy = y0;
            while sy < y1 {
                let row = (sy * sw) as usize;
                let mut sx = x0;
                while sx < x1 {
                    let soff = (row + sx as usize) * 4;
                    b_sum += raw[soff] as u32;
                    g_sum += raw[soff + 1] as u32;
                    r_sum += raw[soff + 2] as u32;
                    cnt += 1;
                    sx += x_step;
                }
                sy += y_step;
            }
            let doff = ((dy * tw + dx) as usize) * 4;
            rgba[doff] = r_sum.checked_div(cnt).unwrap_or(0) as u8;
            rgba[doff + 1] = g_sum.checked_div(cnt).unwrap_or(0) as u8;
            rgba[doff + 2] = b_sum.checked_div(cnt).unwrap_or(0) as u8;
            rgba[doff + 3] = 255;
        }
    }
    IconRgba { w: tw, h: th, rgba }
}

/// Walk `XQueryTree` upward to find the top-level WM frame (direct child of root),
/// matching Python `thumbs.py` `frame_of()` 1:1.
fn frame_of(conn: &RustConnection, root: Window, xid: Window) -> Option<Window> {
    let mut w = xid;
    for _ in 0..10 {
        let rep = conn.query_tree(w).ok()?.reply().ok()?;
        if rep.parent == 0 || rep.parent == root || rep.parent == rep.root {
            return Some(w);
        }
        w = rep.parent;
    }
    Some(xid)
}

// ---------------------------------------------------------------------------
// 1. TooltipPopup (Exact R25 + Shell Button Hover Tooltips)
// ---------------------------------------------------------------------------

pub struct TooltipPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub text: String,
    pub rect: [i32; 4],
    shaped_radius: i32,
    last_style: UiStyle,
}

impl TooltipPopup {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            text: String::new(),
            rect: [0; 4],
            shaped_radius: 0,
            last_style: UiStyle::Classic,
        }
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        text: &str,
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        if text.is_empty() {
            self.hide(conn);
            return;
        }
        let modern = ui_style.is_modern();
        let p = |l: f32| (l * scale).round() as i32;
        let pad_x = p(if modern { 10.0 } else { 8.0 });
        let pad_y = p(if modern { 6.0 } else { 5.0 });
        let font_lpx = 12.0f32;
        let lines: Vec<&str> = text.lines().collect();
        let (max_tw, lh) = if let Some(ref mut eng) = engine {
            let mut mw = 0i32;
            for ln in &lines {
                mw = mw.max(eng.measure_width(ln, font_lpx, scale, FontRole::UiRegular));
            }
            let (_a, _d, h) = eng.line_metrics(font_lpx, scale, FontRole::UiRegular);
            (mw, h.max(p(15.0)))
        } else {
            (p(160.0), p(16.0))
        };
        let line_gap = p(2.0);
        let w = (max_tw + pad_x * 2).max(p(40.0));
        let h = (lines.len() as i32 * lh
            + (lines.len().saturating_sub(1) as i32) * line_gap
            + pad_y * 2)
            .max(p(24.0));

        let scr = &conn.setup().roots[screen_num];
        let (x, y) = anchor_popup_pos_styled(
            anchor_root,
            w,
            h,
            edge,
            scr.width_in_pixels as i32,
            scr.height_in_pixels as i32,
            p(4.0),
            scale,
            ui_style,
        );

        let same = self.visible()
            && self.text == text
            && self.rect == [x, y, w, h]
            && self.last_style == ui_style;
        if same {
            return;
        }
        let was_mapped = self.visible();
        let old_rect = self.rect;
        self.text = text.to_string();
        self.rect = [x, y, w, h];
        self.last_style = ui_style;

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE,
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        let Some((win, gc)) = self.win else { return };
        let Some(ref mut surf) = self.surf else { return };
        surf.ensure_size(conn, w as u32, h as u32);

        let bdr = p(1.0).max(1);
        let (shape_r, text_col) = if modern {
            let tok = modern_tokens_for(mode, accent);
            let r = draw_modern_flyout_frame(surf, w, h, scale, &tok, flyout_bg, None, bdr);
            (r, tok.text)
        } else {
            let pal = popup_colors(mode, flyout_bg, accent);
            surf.clear(pal.bg);
            surf.stroke_rect(0, 0, w, h, bdr, pal.border);
            (0, pal.text)
        };

        let mut cy = pad_y;
        for ln in &lines {
            draw_text_centered_v(
                surf,
                engine,
                pad_x,
                cy,
                lh,
                w - pad_x,
                ln,
                font_lpx,
                scale,
                FontRole::UiRegular,
                text_col,
            );
            cy += lh + line_gap;
        }

        // Configure, shape & map AFTER pixels are ready, then present atomically!
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .width(w as u32)
                .height(h as u32)
                .stack_mode(StackMode::ABOVE),
        );
        if (shape_r > 0 || self.shaped_radius > 0)
            && (!was_mapped || old_rect[2] != w || old_rect[3] != h || shape_r != self.shaped_radius)
        {
            apply_popup_shape(conn, win, w, h, shape_r);
            self.shaped_radius = shape_r;
        }
        if !was_mapped {
            let _ = conn.map_window(win);
        }
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.text.clear();
        self.rect = [0; 4];
        self.shaped_radius = 0;
    }
}

// ---------------------------------------------------------------------------
// 2. WindowPreviewPopup (Zero-Flicker, XComposite Frame Redirect, Zero Self-Capture!)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct PreviewCard {
    pub xid: Window,
    pub title: String,
    pub active: bool,
    pub icon: Option<IconRgba>,
    pub thumb: Option<IconRgba>,
    pub card_rect: [i32; 4],
    pub close_rect: [i32; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewHit {
    Activate(Window),
    Close(Window),
    None,
}

pub struct WindowPreviewPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub group_id: String,
    pub rect: [i32; 4],
    pub cards: Vec<PreviewCard>,
    hover_card: Option<usize>,
    hover_close: Option<usize>,
    pressed: Option<(u8, PreviewHit)>,
    pub list_mode: bool,
    scroll_offset: usize,
    visible_rows: usize,
    /// Map of client XID -> redirected top-level frame window (unredirected on hide!).
    redirected_frames: HashMap<Window, Window>,
    /// Last clean thumbnail per client XID (used for minimized windows & avoiding self-capture).
    thumb_cache: HashMap<Window, IconRgba>,
    composite_ok: bool,
    anchor_root: [i32; 4],
    anchor_edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    shaped_radius: i32,
    last_style: UiStyle,
    last_scale: f32,
    last_with_previews: bool,
    scrollbar: Option<nfua_common_rs::scrollbar::VScrollbar>,
    dragging_sb: Option<i32>,
    glass: PopupGlassHost,
}

impl WindowPreviewPopup {
    pub fn new(conn: &RustConnection) -> Self {
        let composite_ok = composite::query_version(conn, 0, 4)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        Self {
            win: None,
            surf: None,
            group_id: String::new(),
            rect: [0; 4],
            cards: Vec::new(),
            hover_card: None,
            hover_close: None,
            pressed: None,
            list_mode: false,
            scroll_offset: 0,
            visible_rows: 0,
            redirected_frames: HashMap::new(),
            thumb_cache: HashMap::new(),
            composite_ok,
            anchor_root: [0; 4],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 1080,
            shaped_radius: 0,
            last_style: UiStyle::Classic,
            last_scale: 1.0,
            last_with_previews: true,
            scrollbar: None,
            dragging_sb: None,
            glass: PopupGlassHost::default(),
        }
    }

    pub fn set_glass(&mut self, cfg: GlassConfig, fullscreen_active: bool) {
        self.glass.set_glass(cfg, fullscreen_active);
    }

    pub fn to_card_xy(&self, wx: i32, wy: i32) -> (i32, i32) {
        self.glass.to_card_xy(wx, wy)
    }

    pub fn refresh_wallpaper_glass(&mut self, reader: &mut WallpaperBlurReader) -> bool {
        self.glass.refresh_wallpaper_glass(reader, self.rect)
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    pub fn forget_window(&mut self, conn: &RustConnection, xid: Window) {
        if let Some(frame) = self.redirected_frames.remove(&xid) {
            let _ = conn.composite_unredirect_window(frame, Redirect::AUTOMATIC);
        }
        self.thumb_cache.remove(&xid);
    }

    /// Capture a clean thumbnail of `xid`:
    /// - Redirects the TOP-LEVEL WM frame via XComposite `AUTOMATIC` and reads its off-screen
    ///   named pixmap so overlapping popups (including our own preview!) are NEVER captured!
    /// - If XComposite off-screen pixmap is unavailable, ONLY reads the window when our preview
    ///   popup is NOT currently mapped (otherwise returns cached thumbnail -> ZERO self-capture!).
    fn capture_thumb(
        &mut self,
        conn: &RustConnection,
        root: Window,
        xid: Window,
        max_w: u32,
        max_h: u32,
        popup_currently_mapped: bool,
    ) -> Option<IconRgba> {
        let frame = self
            .redirected_frames
            .get(&xid)
            .copied()
            .or_else(|| frame_of(conn, root, xid))
            .unwrap_or(xid);

        let attr = conn.get_window_attributes(frame).ok()?.reply().ok()?;
        if attr.map_state != MapState::VIEWABLE {
            // Minimized / unmapped: return last cached clean thumbnail!
            return self.thumb_cache.get(&xid).cloned();
        }
        let geom = conn.get_geometry(frame).ok()?.reply().ok()?;
        let sw = geom.width as u32;
        let sh = geom.height as u32;
        if sw < 8 || sh < 8 || sw > 8192 || sh > 8192 {
            return self.thumb_cache.get(&xid).cloned();
        }

        let mut named_pm = None;
        if self.composite_ok {
            if let std::collections::hash_map::Entry::Vacant(e) = self.redirected_frames.entry(xid) {
                if conn.composite_redirect_window(frame, Redirect::AUTOMATIC).is_ok() {
                    let _ = conn.sync();
                    e.insert(frame);
                }
            }
            if let Ok(pm) = conn.generate_id() {
                if conn.composite_name_window_pixmap(frame, pm).is_ok() {
                    let _ = conn.sync();
                    named_pm = Some(pm);
                }
            }
        }

        // CRITICAL ANTI-SELF-CAPTURE GUARD:
        // If we do NOT have an isolated off-screen XComposite pixmap AND our preview popup is
        // already mapped on screen, NEVER run get_image over the live framebuffer!
        if named_pm.is_none() && popup_currently_mapped {
            return self.thumb_cache.get(&xid).cloned();
        }

        let drawable = named_pm.unwrap_or(frame);
        let img_reply = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                drawable,
                0,
                0,
                geom.width,
                geom.height,
                u32::MAX,
            )
            .ok()
            .and_then(|c| c.reply().ok());
        if let Some(pm) = named_pm {
            let _ = conn.free_pixmap(pm);
        }
        let Some(reply) = img_reply else {
            return self.thumb_cache.get(&xid).cloned();
        };
        let raw = &reply.data;
        if raw.len() < (sw as usize) * (sh as usize) * 4 {
            return self.thumb_cache.get(&xid).cloned();
        }

        let k = (max_w as f32 / sw as f32)
            .min(max_h as f32 / sh as f32)
            .min(1.0);
        let tw = ((sw as f32 * k).round() as u32).max(1);
        let th = ((sh as f32 * k).round() as u32).max(1);

        let thumb = box_downscale_bgrx_to_rgba(raw, sw, sh, tw, th);
        self.thumb_cache.insert(xid, thumb.clone());
        Some(thumb)
    }

    fn recompute_card_layout(&mut self, scale: f32, with_previews: bool, ui_style: UiStyle) {
        self.last_scale = scale;
        self.last_with_previews = with_previews;
        self.last_style = ui_style;
        let p = |l: f32| (l * scale).round() as i32;
        let modern = ui_style.is_modern();
        let thumb_w = p(200.0);
        let thumb_h = p(120.0);
        let hdr_h = p(28.0);
        let pad = p(8.0);
        let use_thumbs = with_previews && self.cards.len() <= 6;
        self.list_mode = !use_thumbs;
        let card_w = if use_thumbs { thumb_w + pad * 2 } else { p(260.0) };
        let card_h = if use_thumbs {
            hdr_h + thumb_h + pad
        } else {
            p(32.0)
        };
        let outer = if modern { p(6.0) } else { p(1.0) };
        let card_gap = if modern { p(6.0) } else { 0 };
        let max_vis = if use_thumbs {
            self.cards.len().max(1)
        } else {
            let row_pitch = (card_h + card_gap).max(1);
            let fit = ((self.scr_h - p(100.0)).max(row_pitch * 4) / row_pitch) as usize;
            fit.clamp(4, 12)
        };
        let shown = self.cards.len().min(max_vis);
        self.visible_rows = shown;
        let max_off = self.cards.len().saturating_sub(shown);
        if use_thumbs {
            self.scroll_offset = 0;
        } else {
            self.scroll_offset = self.scroll_offset.min(max_off);
        }
        let has_sb = !use_thumbs && self.cards.len() > shown;
        let sb_w = if has_sb { p(8.0) } else { 0 };
        let total_w = if use_thumbs {
            shown as i32 * card_w + outer * 2 + (shown as i32 - 1).max(0) * card_gap
        } else {
            card_w + outer * 2 + sb_w
        };
        let total_h = if use_thumbs {
            card_h + outer * 2
        } else {
            shown as i32 * card_h + outer * 2 + (shown as i32 - 1).max(0) * card_gap
        };
        let (x, y) = anchor_popup_pos_styled(
            self.anchor_root,
            total_w,
            total_h,
            self.anchor_edge,
            self.scr_w,
            self.scr_h,
            0,
            scale,
            ui_style,
        );
        self.rect = [x, y, total_w, total_h];
        self.scrollbar = if has_sb {
            let outer_sb = if modern { p(6.0) } else { p(2.0) };
            let track_h = (total_h - outer_sb * 2).max(12);
            let sb_bar_w = p(4.0).max(3);
            let sb_x = total_w - outer_sb - sb_bar_w;
            nfua_common_rs::scrollbar::VScrollbar::from_counts(
                sb_x,
                outer_sb,
                sb_bar_w,
                track_h,
                shown as i32,
                self.cards.len() as i32,
                self.scroll_offset as i32,
                nfua_common_rs::scrollbar::VScrollbar::min_thumb_px(sb_bar_w, track_h).max(p(20.0)),
                p(16.0).max(16),
            )
        } else {
            None
        };
        let mut s_i32 = self.scroll_offset as i32;
        nfua_common_rs::scrollbar::VScrollbar::clamp_to_optional(&mut s_i32, self.scrollbar.as_ref());
        self.scroll_offset = s_i32.max(0) as usize;
        let close_sz = p(22.0);
        let close_inset = if modern { p(4.0) } else { p(3.0) };
        let vis_start = self.scroll_offset;
        let vis_end = vis_start + shown;
        for (i, c) in self.cards.iter_mut().enumerate() {
            if use_thumbs {
                let cx = outer + i as i32 * (card_w + card_gap);
                let cy = outer;
                c.card_rect = [cx, cy, card_w, card_h];
                c.close_rect = [
                    cx + card_w - close_sz - close_inset,
                    cy + (hdr_h - close_sz) / 2,
                    close_sz,
                    close_sz,
                ];
            } else if i >= vis_start && i < vis_end {
                let row = (i - vis_start) as i32;
                let cx = outer;
                let cy = outer + row * (card_h + card_gap);
                c.card_rect = [cx, cy, card_w, card_h];
                c.close_rect = [
                    cx + card_w - close_sz - close_inset,
                    cy + (card_h - close_sz) / 2,
                    close_sz,
                    close_sz,
                ];
            } else {
                c.card_rect = [0; 4];
                c.close_rect = [0; 4];
            }
        }
        self.last_style = ui_style;
    }

    pub fn handle_wheel(
        &mut self,
        dir: i32,
        scale: f32,
        with_previews: bool,
        ui_style: UiStyle,
    ) -> bool {
        if !self.list_mode || self.cards.len() <= self.visible_rows {
            return false;
        }
        let max_off = self.cards.len().saturating_sub(self.visible_rows);
        let next = if dir > 0 {
            self.scroll_offset.saturating_sub(2)
        } else {
            (self.scroll_offset + 2).min(max_off)
        };
        if next != self.scroll_offset {
            self.scroll_offset = next;
            self.recompute_card_layout(scale, with_previews, ui_style);
            return true;
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        group_id: &str,
        items: &[(Window, String, bool, Option<IconRgba>)],
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        with_previews: bool,
        xdnd_aware_atom: Option<x11rb::protocol::xproto::Atom>,
        ui_style: UiStyle,
        glass_cfg: GlassConfig,
        fullscreen_active: bool,
    ) {
        if items.is_empty() {
            self.hide(conn);
            return;
        }
        self.glass.screen_num = screen_num;
        self.glass.set_glass(glass_cfg, fullscreen_active);
        let p = |l: f32| (l * scale).round() as i32;
        let thumb_w = p(200.0);
        let thumb_h = p(120.0);
        let shown = items.len().min(64);
        let capture_thumbs = with_previews && shown <= 6;

        let scr = &conn.setup().roots[screen_num];
        let root = scr.root;
        self.anchor_root = anchor_root;
        self.anchor_edge = edge;
        self.scr_w = scr.width_in_pixels as i32;
        self.scr_h = scr.height_in_pixels as i32;

        let was_mapped = self.visible();
        let same_group = was_mapped && self.group_id == group_id;

        // Capture thumbnails BEFORE mapping the popup!
        let mut cards = Vec::with_capacity(shown);
        for (xid, title, active, icon) in items.iter().take(shown) {
            let thumb = if capture_thumbs {
                self.capture_thumb(conn, root, *xid, thumb_w as u32, thumb_h as u32, was_mapped)
            } else {
                None
            };
            cards.push(PreviewCard {
                xid: *xid,
                title: title.clone(),
                active: *active,
                icon: icon.clone(),
                thumb,
                card_rect: [0; 4],
                close_rect: [0; 4],
            });
        }

        self.group_id = group_id.to_string();
        self.cards = cards;
        if !same_group {
            self.hover_card = None;
            self.hover_close = None;
            self.scroll_offset = 0;
        }
        self.pressed = None;
        self.recompute_card_layout(scale, with_previews, ui_style);
        let [x, y, total_w, total_h] = self.rect;

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                total_w as u16,
                total_h as u16,
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::ENTER_WINDOW
                    | EventMask::LEAVE_WINDOW,
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            if let Some(aware) = xdnd_aware_atom {
                let _ = conn.change_property32(
                    x11rb::protocol::xproto::PropMode::REPLACE,
                    win,
                    aware,
                    x11rb::protocol::xproto::AtomEnum::ATOM,
                    &[5u32],
                );
            }
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        // Paint offscreen buffer BEFORE mapping/presenting so zero blank flash ever occurs!
        let Some((win, gc)) = self.win else { return };
        let Some(mut surf) = self.surf.take() else { return };
        let corner_r = if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            ModernTokens::radius_px(tok.r_window, total_w, total_h, scale)
        } else {
            0
        };
        let mut shaped_r = self.shaped_radius;
        let card_rect = self.rect;
        let mut host = std::mem::take(&mut self.glass);
        host.present_frame(
            conn,
            win,
            gc,
            depth,
            &mut surf,
            &mut shaped_r,
            card_rect,
            was_mapped,
            ui_style,
            corner_r,
            scale,
            mode,
            |s, glass_bg| {
                self.render_pixels_on(s, engine, scale, mode, flyout_bg, accent, with_previews, ui_style, glass_bg)
            },
        );
        self.glass = host;
        self.shaped_radius = shaped_r;
        self.surf = Some(surf);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pixels_on(
        &self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        with_previews: bool,
        ui_style: UiStyle,
        glass_bg: Option<&PopupGlassCache>,
    ) -> i32 {
        let w = self.rect[2];
        let h = self.rect[3];

        let p = |l: f32| (l * scale).round() as i32;
        let bdr = p(1.0).max(1);
        let ico_sz = p(16.0);
        let hdr_h = p(28.0);
        let pad = p(8.0);

        let show_thumbs = with_previews && !self.list_mode;
        let row_hdr_h = if show_thumbs { hdr_h } else { p(32.0) };

        if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            let shape_r =
                draw_modern_flyout_frame_ex(surf, w, h, scale, &tok, flyout_bg, None, bdr, None, glass_bg);
            let thumb_bg = if tok.is_light { tok.sidebar } else { tok.canvas };

            for (i, c) in self.cards.iter().enumerate() {
                let [cx, cy, cw, ch] = c.card_rect;
                if cw <= 0 || ch <= 0 {
                    continue;
                }
                let cr = ModernTokens::radius_px(tok.r_tile, cw, ch, scale);
                let (bg, rim) = if self.hover_card == Some(i) {
                    (tok.hover, tok.border_strong)
                } else if c.active {
                    (tok.accent_soft, tok.accent)
                } else {
                    (tok.card2, tok.border)
                };
                if glass_bg.is_some() {
                    let gfill = if self.hover_card == Some(i) {
                        if tok.is_light { (255, 255, 255, 195) } else { (255, 255, 255, 40) }
                    } else if c.active {
                        (tok.accent.0, tok.accent.1, tok.accent.2, if tok.is_light { 44 } else { 52 })
                    } else if tok.is_light {
                        (255, 255, 255, 138)
                    } else {
                        (255, 255, 255, 18)
                    };
                    let grim = if c.active {
                        (tok.accent.0, tok.accent.1, tok.accent.2, 220)
                    } else if self.hover_card == Some(i) {
                        if tok.is_light { (0, 0, 0, 80) } else { (255, 255, 255, 95) }
                    } else if tok.is_light {
                        (0, 0, 0, 38)
                    } else {
                        (255, 255, 255, 42)
                    };
                    glass::blend_rounded_rect_rgba(surf, cx, cy, cw, ch, cr, gfill);
                    glass::stroke_rounded_rect_rgba(surf, cx, cy, cw, ch, cr, bdr as f32, grim);
                } else {
                    fill_rounded_rect(surf, cx, cy, cw, ch, cr, bg);
                    stroke_rounded_rect(surf, cx, cy, cw, ch, cr, bdr, rim);
                }

                // Header: 16px icon + title + circular close X
                let ix = cx + pad;
                let iy = cy + (row_hdr_h - ico_sz) / 2;
                if let Some(ref ic) = c.icon {
                    let small = scale_rgba(&ic.rgba, ic.w, ic.h, ico_sz.max(8) as u32);
                    blit_straight_rgba_alpha(surf, ix, iy, &small, 1.0);
                }
                let tx = ix + ico_sz + p(6.0);
                let max_tx = c.close_rect[0] - p(4.0);
                draw_text_centered_v(
                    surf,
                    engine,
                    tx,
                    cy,
                    row_hdr_h,
                    max_tx,
                    &c.title,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    tok.text,
                );

                // Circular hover close button
                let [clx, cly, clw, clh] = c.close_rect;
                let cl_r = clw.min(clh) / 2;
                let close_hot = self.hover_close == Some(i);
                if close_hot {
                    fill_rounded_rect(surf, clx, cly, clw, clh, cl_r, tok.danger);
                } else if self.hover_card == Some(i) {
                    fill_rounded_rect(
                        surf,
                        clx,
                        cly,
                        clw,
                        clh,
                        cl_r,
                        mix_rgb(bg, tok.text, 0.08),
                    );
                }
                let close_ink = if close_hot {
                    (255, 255, 255)
                } else if self.hover_card == Some(i) {
                    tok.text
                } else {
                    tok.muted
                };
                draw_text_centered_hv(
                    surf,
                    engine,
                    clx,
                    cly,
                    clw,
                    clh,
                    "×",
                    13.0,
                    scale,
                    FontRole::UiRegular,
                    close_ink,
                );

                // 10 lpx rounded thumbnail frame
                if show_thumbs {
                    let th_x = cx + pad;
                    let th_y = cy + hdr_h;
                    let th_w = cw - pad * 2;
                    let th_h = ch - hdr_h - pad;
                    let th_r = ModernTokens::radius_px(tok.r_tile, th_w, th_h, scale);
                    if glass_bg.is_some() {
                        glass::blend_rounded_rect_rgba(
                            surf,
                            th_x,
                            th_y,
                            th_w,
                            th_h,
                            th_r,
                            if tok.is_light { (255, 255, 255, 90) } else { (0, 0, 0, 95) },
                        );
                    } else {
                        fill_rounded_rect(surf, th_x, th_y, th_w, th_h, th_r, thumb_bg);
                    }
                    if let Some(ref th) = c.thumb {
                        let bx = th_x + (th_w - th.w as i32) / 2;
                        let by = th_y + (th_h - th.h as i32) / 2;
                        blit_rgba_clipped_rounded(
                            surf, bx, by, th, th_x, th_y, th_w, th_h, th_r,
                        );
                    } else if let Some(ref ic) = c.icon {
                        let big = scale_rgba(&ic.rgba, ic.w, ic.h, p(48.0).max(16) as u32);
                        let bx = th_x + (th_w - big.w as i32) / 2;
                        let by = th_y + (th_h - big.h as i32) / 2;
                        blit_straight_rgba_alpha(surf, bx, by, &big, 1.0);
                    }
                    if glass_bg.is_some() {
                        glass::stroke_rounded_rect_rgba(
                            surf,
                            th_x,
                            th_y,
                            th_w,
                            th_h,
                            th_r,
                            bdr as f32,
                            if tok.is_light { (0, 0, 0, 38) } else { (255, 255, 255, 40) },
                        );
                    } else {
                        stroke_rounded_rect(surf, th_x, th_y, th_w, th_h, th_r, bdr, tok.border);
                    }
                }
            }
            if let Some(sb) = self.scrollbar {
                fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, sb.track_w / 2, tok.muted);
            }
            return shape_r;
        }

        // Classic mode — 100% pixel-identical
        let pal = popup_colors(mode, flyout_bg, accent);
        surf.clear(pal.bg);
        surf.stroke_rect(0, 0, w, h, bdr, pal.border);

        for (i, c) in self.cards.iter().enumerate() {
            let [cx, cy, cw, ch] = c.card_rect;
            if cw <= 0 || ch <= 0 {
                continue;
            }
            let bg = if self.hover_card == Some(i) {
                pal.hover
            } else if c.active {
                pal.active
            } else {
                pal.bg
            };
            surf.fill_rect(cx, cy, cw, ch, bg);

            // Header: 16px icon + title + close X
            let ix = cx + pad;
            let iy = cy + (row_hdr_h - ico_sz) / 2;
            if let Some(ref ic) = c.icon {
                let small = scale_rgba(&ic.rgba, ic.w, ic.h, ico_sz.max(8) as u32);
                blit_straight_rgba_alpha(surf, ix, iy, &small, 1.0);
            }
            let tx = ix + ico_sz + p(6.0);
            let max_tx = c.close_rect[0] - p(4.0);
            draw_text_centered_v(
                surf,
                engine,
                tx,
                cy,
                row_hdr_h,
                max_tx,
                &c.title,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text,
            );

            // Close button
            let [clx, cly, clw, clh] = c.close_rect;
            let close_hot = self.hover_close == Some(i);
            if close_hot {
                surf.fill_rect(clx, cly, clw, clh, pal.close_hover);
            }
            let close_ink = if close_hot { (255, 255, 255) } else { pal.text };
            draw_text_centered_hv(
                surf,
                engine,
                clx,
                cly,
                clw,
                clh,
                "×",
                13.0,
                scale,
                FontRole::UiRegular,
                close_ink,
            );

            if show_thumbs {
                let th_x = cx + pad;
                let th_y = cy + hdr_h;
                let th_w = cw - pad * 2;
                let th_h = ch - hdr_h - pad;
                surf.fill_rect(th_x, th_y, th_w, th_h, pal.thumb_bg);
                if let Some(ref th) = c.thumb {
                    let bx = th_x + (th_w - th.w as i32) / 2;
                    let by = th_y + (th_h - th.h as i32) / 2;
                    blit_straight_rgba_alpha(surf, bx, by, th, 1.0);
                } else if let Some(ref ic) = c.icon {
                    let big = scale_rgba(&ic.rgba, ic.w, ic.h, p(48.0).max(16) as u32);
                    let bx = th_x + (th_w - big.w as i32) / 2;
                    let by = th_y + (th_h - big.h as i32) / 2;
                    blit_straight_rgba_alpha(surf, bx, by, &big, 1.0);
                }
            }
        }
        if let Some(sb) = self.scrollbar {
            surf.fill_rect(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, pal.dim);
        }
        0
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        with_previews: bool,
        ui_style: UiStyle,
    ) {
        let Some((win, gc)) = self.win else { return };
        if self.last_style != ui_style {
            self.recompute_card_layout(scale, with_previews, ui_style);
        }
        let Some(mut surf) = self.surf.take() else { return };
        let corner_r = if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            ModernTokens::radius_px(tok.r_window, self.rect[2], self.rect[3], scale)
        } else {
            0
        };
        let mut shaped_r = self.shaped_radius;
        let card_rect = self.rect;
        let mut host = std::mem::take(&mut self.glass);
        host.present_frame(
            conn,
            win,
            gc,
            depth,
            &mut surf,
            &mut shaped_r,
            card_rect,
            true,
            ui_style,
            corner_r,
            scale,
            mode,
            |s, glass_bg| {
                self.render_pixels_on(s, engine, scale, mode, flyout_bg, accent, with_previews, ui_style, glass_bg)
            },
        );
        self.glass = host;
        self.shaped_radius = shaped_r;
        self.surf = Some(surf);
    }

    pub fn handle_motion(&mut self, mx: i32, my: i32) -> bool {
        if let Some(grab) = self.dragging_sb {
            if let Some(sb) = self.scrollbar {
                let next = sb.drag_scroll(my, grab).max(0) as usize;
                if next != self.scroll_offset {
                    self.scroll_offset = next;
                    self.recompute_card_layout(self.last_scale, self.last_with_previews, self.last_style);
                    return true;
                }
            }
            return false;
        }
        let hit = |r: [i32; 4]| {
            r[2] > 0 && r[3] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3]
        };
        let hc = self.cards.iter().position(|c| hit(c.card_rect));
        let hcl = self.cards.iter().position(|c| hit(c.close_rect));
        if hc != self.hover_card || hcl != self.hover_close {
            self.hover_card = hc;
            self.hover_close = hcl;
            return true;
        }
        false
    }

    pub fn card_window_at_root(&self, rx: i32, ry: i32) -> Option<Window> {
        if !self.visible() {
            return None;
        }
        let lx = rx - self.rect[0];
        let ly = ry - self.rect[1];
        for c in &self.cards {
            let r = c.card_rect;
            if r[2] > 0 && r[3] > 0 && lx >= r[0] && lx < r[0] + r[2] && ly >= r[1] && ly < r[1] + r[3] {
                return Some(c.xid);
            }
        }
        None
    }

    pub fn handle_click(&self, mx: i32, my: i32, button: u8) -> PreviewHit {
        let hit = |r: [i32; 4]| {
            r[2] > 0 && r[3] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3]
        };
        for c in &self.cards {
            if hit(c.close_rect) && (button == 1 || button == 2) {
                return PreviewHit::Close(c.xid);
            }
            if hit(c.card_rect) {
                return if button == 2 {
                    PreviewHit::Close(c.xid)
                } else if button == 1 {
                    PreviewHit::Activate(c.xid)
                } else {
                    PreviewHit::None
                };
            }
        }
        PreviewHit::None
    }

    pub fn handle_press(&mut self, mx: i32, my: i32, button: u8) -> bool {
        if button == 1 {
            if let Some(sb) = self.scrollbar {
                if let Some((grab, jumped)) = sb.on_press(mx, my) {
                    self.dragging_sb = Some(grab);
                    self.pressed = None;
                    if let Some(next) = jumped {
                        self.scroll_offset = next.max(0) as usize;
                        self.recompute_card_layout(self.last_scale, self.last_with_previews, self.last_style);
                    }
                    return true;
                }
            }
        }
        let hit = self.handle_click(mx, my, button);
        self.pressed = (hit != PreviewHit::None).then_some((button, hit));
        false
    }

    pub fn has_press(&self) -> bool {
        self.pressed.is_some() || self.dragging_sb.is_some()
    }

    pub fn handle_release(&mut self, mx: i32, my: i32, button: u8) -> PreviewHit {
        if button == 1 && self.dragging_sb.take().is_some() {
            return PreviewHit::None;
        }
        let Some((pbtn, phit)) = self.pressed else {
            return PreviewHit::None;
        };
        if pbtn != button {
            return PreviewHit::None;
        }
        self.pressed = None;
        let cur = self.handle_click(mx, my, button);
        if cur == phit { cur } else { PreviewHit::None }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn remove_card_in_place(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        xid: Window,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        with_previews: bool,
        ui_style: UiStyle,
    ) {
        self.forget_window(conn, xid);
        self.cards.retain(|c| c.xid != xid);
        self.hover_card = None;
        self.hover_close = None;
        self.pressed = None;
        if self.cards.is_empty() {
            self.hide(conn);
            return;
        }
        self.recompute_card_layout(scale, with_previews, ui_style);
        self.paint(
            conn,
            depth,
            engine,
            scale,
            mode,
            flyout_bg,
            accent,
            with_previews,
            ui_style,
        );
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        for (_xid, frame) in self.redirected_frames.drain() {
            let _ = conn.composite_unredirect_window(frame, Redirect::AUTOMATIC);
        }
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.cards.clear();
        self.group_id.clear();
        self.hover_card = None;
        self.hover_close = None;
        self.pressed = None;
        self.list_mode = false;
        self.scroll_offset = 0;
        self.visible_rows = 0;
        self.rect = [0; 4];
        self.shaped_radius = 0;
        self.scrollbar = None;
        self.dragging_sb = None;
        self.glass.clear(conn);
    }
}

// ---------------------------------------------------------------------------
// 3. TrayOverflowPopup (3-Column Grid of Hidden SNI Icons + Zero-Flicker + Drag-Drop)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Clone)]
pub struct OverflowSlot {
    pub id: String,
    pub bus: String,
    pub path: String,
    pub title: String,
    pub icon: Option<IconRgba>,
    pub rect: [i32; 4],
}

pub struct TrayOverflowPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub rect: [i32; 4],
    pub slots: Vec<OverflowSlot>,
    hover_idx: Option<usize>,
    pub drop_highlight: bool,
    pub dragging_id: Option<String>,
    pub show_extra_drop_slot: bool,
    pub drop_slot_idx: Option<usize>,
    anchor_root: [i32; 4],
    anchor_edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    shaped_radius: i32,
    last_style: UiStyle,
    glass: PopupGlassHost,
}

impl TrayOverflowPopup {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            rect: [0; 4],
            slots: Vec::new(),
            hover_idx: None,
            drop_highlight: false,
            dragging_id: None,
            show_extra_drop_slot: false,
            drop_slot_idx: None,
            anchor_root: [0; 4],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 1080,
            shaped_radius: 0,
            last_style: UiStyle::Classic,
            glass: PopupGlassHost::default(),
        }
    }

    pub fn set_glass(&mut self, cfg: GlassConfig, fullscreen_active: bool) {
        self.glass.set_glass(cfg, fullscreen_active);
    }

    pub fn to_card_xy(&self, wx: i32, wy: i32) -> (i32, i32) {
        self.glass.to_card_xy(wx, wy)
    }

    pub fn refresh_wallpaper_glass(&mut self, reader: &mut WallpaperBlurReader) -> bool {
        self.glass.refresh_wallpaper_glass(reader, self.rect)
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    pub fn contains_root(&self, rx: i32, ry: i32) -> bool {
        if !self.visible() {
            return false;
        }
        let [x, y, w, h] = self.rect;
        rx >= x && rx < x + w && ry >= y && ry < y + h
    }

    /// Compact grid pitch for hidden tray icons (`(outer_pad, cell_size)` in physical px).
    fn overflow_grid_metrics(scale: f32, ui_style: UiStyle) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        let pad = if ui_style.is_modern() { p(5.0) } else { p(4.0) };
        let cell = p(28.0);
        (pad, cell)
    }

    fn recompute_slot_layout(&mut self, scale: f32, ui_style: UiStyle) {
        let p = |l: f32| (l * scale).round() as i32;
        let (pad, cell) = Self::overflow_grid_metrics(scale, ui_style);
        let cols = 3i32;
        let (w, h) = if self.slots.is_empty() && !self.show_extra_drop_slot {
            (p(176.0), p(48.0))
        } else {
            let extra = if self.show_extra_drop_slot { 1 } else { 0 };
            let n = (self.slots.len() + extra) as i32;
            let c_used = n.min(cols).max(1);
            let rows = ((n + cols - 1) / cols).max(1);
            for (idx, slot) in self.slots.iter_mut().enumerate() {
                let r = (idx as i32) / cols;
                let c = (idx as i32) % cols;
                slot.rect = [pad + c * cell, pad + r * cell, cell, cell];
            }
            (c_used * cell + pad * 2, rows * cell + pad * 2)
        };
        let (x, y) = anchor_popup_pos_styled(
            self.anchor_root,
            w,
            h,
            self.anchor_edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        self.rect = [x, y, w, h];
        self.last_style = ui_style;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        items: Vec<(String, String, String, String, Option<IconRgba>)>,
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
        glass_cfg: GlassConfig,
        fullscreen_active: bool,
    ) {
        self.glass.screen_num = screen_num;
        self.glass.set_glass(glass_cfg, fullscreen_active);
        let scr = &conn.setup().roots[screen_num];
        self.anchor_root = anchor_root;
        self.anchor_edge = edge;
        self.scr_w = scr.width_in_pixels as i32;
        self.scr_h = scr.height_in_pixels as i32;

        let was_mapped = self.visible();
        self.slots = items
            .into_iter()
            .map(|(id, bus, path, title, icon)| OverflowSlot {
                id,
                bus,
                path,
                title,
                icon,
                rect: [0; 4],
            })
            .collect();
        self.recompute_slot_layout(scale, ui_style);
        let [x, y, w, h] = self.rect;
        if let Some(hi) = self.hover_idx {
            if hi >= self.slots.len() {
                self.hover_idx = None;
            }
        }

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::ENTER_WINDOW
                    | EventMask::LEAVE_WINDOW
                    | flyout_key_events(),
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        // Paint BEFORE mapping so zero uninitialized flash ever occurs!
        let Some((win, gc)) = self.win else { return };
        let Some(mut surf) = self.surf.take() else { return };
        let corner_r = if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            overflow_corner_radius(w, h, scale, ui_style, &tok)
        } else {
            0
        };
        let mut shaped_r = self.shaped_radius;
        let card_rect = self.rect;
        let mut host = std::mem::take(&mut self.glass);
        host.present_frame(
            conn,
            win,
            gc,
            depth,
            &mut surf,
            &mut shaped_r,
            card_rect,
            was_mapped,
            ui_style,
            corner_r,
            scale,
            mode,
            |s, glass_bg| self.draw_with_glass(s, engine, scale, mode, flyout_bg, accent, ui_style, glass_bg),
        );
        self.glass = host;
        self.shaped_radius = shaped_r;
        self.surf = Some(surf);
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) -> i32 {
        self.draw_with_glass(surf, engine, scale, mode, flyout_bg, accent, ui_style, None)
    }

    /// Paint the flyout at `self.rect`'s size into `surf`; returns the corner radius.
    #[allow(clippy::too_many_arguments)]
    fn draw_with_glass(
        &self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
        glass_bg: Option<&PopupGlassCache>,
    ) -> i32 {
        let w = self.rect[2];
        let h = self.rect[3];

        let p = |l: f32| (l * scale).round() as i32;
        let bdr = if self.drop_highlight {
            p(2.0).max(2)
        } else {
            p(1.0).max(1)
        };

        if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            let bdr_override = if self.drop_highlight {
                Some(tok.accent)
            } else {
                None
            };
            let corner_r = overflow_corner_radius(w, h, scale, ui_style, &tok);
            let shape_r = draw_modern_flyout_frame_ex(
                surf,
                w,
                h,
                scale,
                &tok,
                flyout_bg,
                bdr_override,
                bdr,
                Some(corner_r),
                glass_bg,
            );
            let thin = p(1.0).max(1);

            if self.slots.is_empty() && !self.show_extra_drop_slot {
                let msg = if self.drop_highlight {
                    i18n::tr("Drop icon here to hide")
                } else {
                    i18n::tr("No hidden icons")
                };
                draw_text_centered_hv(
                    surf,
                    engine,
                    0,
                    0,
                    w,
                    h,
                    msg,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    if self.drop_highlight { tok.accent } else { tok.text },
                );
            } else {
                let ico_sz = crate::glyphs::tray_icon_px(scale);
                for (i, slot) in self.slots.iter().enumerate() {
                    let [sx, sy, sw, sh] = slot.rect;
                    let being_dragged = self
                        .dragging_id
                        .as_deref()
                        .is_some_and(|d| d == slot.id);
                    if self.hover_idx == Some(i) {
                        let tx = sx + p(2.0);
                        let ty = sy + p(2.0);
                        let tw = (sw - p(4.0)).max(8);
                        let th = (sh - p(4.0)).max(8);
                        let tr = ModernTokens::radius_px(tok.r_tile, tw, th, scale);
                        draw_modern_pill_ex(
                            surf,
                            tx,
                            ty,
                            tw,
                            th,
                            tr,
                            thin,
                            tok.hover,
                            if tok.is_light { (255, 255, 255, 190) } else { (255, 255, 255, 38) },
                            Some(tok.border),
                            Some(if tok.is_light { (0, 0, 0, 48) } else { (255, 255, 255, 58) }),
                            glass_bg,
                        );
                    }
                    if self.drop_highlight && self.drop_slot_idx == Some(i) && !being_dragged {
                        let bw = p(3.0).max(2);
                        let bh = (sh - p(8.0)).max(6);
                        fill_rounded_rect(
                            surf,
                            sx + p(1.0),
                            sy + p(4.0),
                            bw,
                            bh,
                            bw / 2,
                            tok.accent,
                        );
                    }
                    if let Some(ref ic) = slot.icon {
                        let scaled = if ic.w == ico_sz && ic.h == ico_sz {
                            ic.clone()
                        } else {
                            scale_rgba(&ic.rgba, ic.w, ic.h, ico_sz)
                        };
                        let ix = sx + (sw - scaled.w as i32) / 2;
                        let iy = sy + (sh - scaled.h as i32) / 2;
                        blit_straight_rgba_alpha(
                            surf,
                            ix,
                            iy,
                            &scaled,
                            if being_dragged { 0.25 } else { 1.0 },
                        );
                    }
                }
                if self.show_extra_drop_slot {
                    let (pad, cell) = Self::overflow_grid_metrics(scale, ui_style);
                    let idx = self.slots.len() as i32;
                    let r = idx / 3;
                    let c = idx % 3;
                    let sx = pad + c * cell + p(2.0);
                    let sy = pad + r * cell + p(2.0);
                    let sw = (cell - p(4.0)).max(8);
                    let sh = (cell - p(4.0)).max(8);
                    let dr = ModernTokens::radius_px(tok.r_tile, sw, sh, scale);
                    let fill = if self.drop_highlight {
                        mix_rgb(tok.card, tok.accent, 0.28)
                    } else {
                        tok.card2
                    };
                    let rim = if self.drop_highlight {
                        tok.accent
                    } else {
                        tok.border_strong
                    };
                    if self.drop_highlight {
                        let halo = p(2.0).max(2);
                        fill_rounded_rect_alpha(
                            surf,
                            sx - halo,
                            sy - halo,
                            sw + halo * 2,
                            sh + halo * 2,
                            (dr + halo).min((sw + halo * 2) / 2),
                            tok.accent,
                            0.22,
                        );
                    }
                    let gfill = if self.drop_highlight {
                        (tok.accent.0, tok.accent.1, tok.accent.2, 72)
                    } else if tok.is_light {
                        (255, 255, 255, 145)
                    } else {
                        (255, 255, 255, 24)
                    };
                    draw_modern_pill_ex(
                        surf,
                        sx,
                        sy,
                        sw,
                        sh,
                        dr,
                        p(1.5).max(1),
                        fill,
                        gfill,
                        Some(rim),
                        Some((rim.0, rim.1, rim.2, 220)),
                        glass_bg,
                    );
                    let cx = sx + sw / 2;
                    let cy = sy + sh / 2;
                    let arm = p(5.0).max(3);
                    let t = p(2.0).max(2);
                    fill_rounded_rect(surf, cx - arm, cy - t / 2, arm * 2 + 1, t, t / 2, rim);
                    fill_rounded_rect(surf, cx - t / 2, cy - arm, t, arm * 2 + 1, t / 2, rim);
                }
            }
            return shape_r;
        }

        // Classic mode — 100% pixel-identical
        let pal = popup_colors(mode, flyout_bg, accent);
        let bdr_col = if self.drop_highlight {
            pal.accent
        } else {
            pal.border
        };
        surf.clear(pal.bg);
        surf.stroke_rect(0, 0, w, h, bdr, bdr_col);

        if self.slots.is_empty() && !self.show_extra_drop_slot {
            let msg = if self.drop_highlight {
                i18n::tr("Drop icon here to hide")
            } else {
                i18n::tr("No hidden icons")
            };
            draw_text_centered_hv(
                surf,
                engine,
                0,
                0,
                w,
                h,
                msg,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        } else {
            let ico_sz = crate::glyphs::tray_icon_px(scale);
            for (i, slot) in self.slots.iter().enumerate() {
                let [sx, sy, sw, sh] = slot.rect;
                let being_dragged = self
                    .dragging_id
                    .as_deref()
                    .is_some_and(|d| d == slot.id);
                if self.hover_idx == Some(i) {
                    surf.fill_rect(sx, sy, sw, sh, pal.hover);
                }
                if self.drop_highlight && self.drop_slot_idx == Some(i) && !being_dragged {
                    let b = p(2.0).max(2);
                    surf.fill_rect(sx + p(1.0), sy + p(3.0), b, (sh - p(6.0)).max(4), pal.accent);
                }
                if let Some(ref ic) = slot.icon {
                    let scaled = if ic.w == ico_sz && ic.h == ico_sz {
                        ic.clone()
                    } else {
                        scale_rgba(&ic.rgba, ic.w, ic.h, ico_sz)
                    };
                    let ix = sx + (sw - scaled.w as i32) / 2;
                    let iy = sy + (sh - scaled.h as i32) / 2;
                    blit_straight_rgba_alpha(
                        surf,
                        ix,
                        iy,
                        &scaled,
                        if being_dragged { 0.25 } else { 1.0 },
                    );
                }
            }
            if self.show_extra_drop_slot {
                let (pad, cell) = Self::overflow_grid_metrics(scale, ui_style);
                let idx = self.slots.len() as i32;
                let r = idx / 3;
                let c = idx % 3;
                let sx = pad + c * cell + p(2.0);
                let sy = pad + r * cell + p(2.0);
                let sw = (cell - p(4.0)).max(8);
                let sh = (cell - p(4.0)).max(8);
                let fill = if self.drop_highlight {
                    crate::palette::blend_over(pal.bg, pal.accent, 0.28)
                } else {
                    crate::palette::blend_over(pal.bg, pal.text, 0.08)
                };
                let rim = if self.drop_highlight {
                    pal.accent
                } else {
                    pal.border
                };
                surf.fill_rect(sx, sy, sw, sh, fill);
                surf.stroke_rect(sx, sy, sw, sh, p(1.5).max(1), rim);
                let cx = sx + sw / 2;
                let cy = sy + sh / 2;
                let arm = p(5.0).max(3);
                let t = p(1.5).max(1);
                surf.fill_rect(cx - arm, cy - t / 2, arm * 2 + 1, t, rim);
                surf.fill_rect(cx - t / 2, cy - arm, t, arm * 2 + 1, rim);
            }
        }
        0
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let Some((win, gc)) = self.win else { return };
        if self.last_style != ui_style {
            self.recompute_slot_layout(scale, ui_style);
        }
        let Some(mut surf) = self.surf.take() else { return };
        let corner_r = if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            overflow_corner_radius(self.rect[2], self.rect[3], scale, ui_style, &tok)
        } else {
            0
        };
        let mut shaped_r = self.shaped_radius;
        let card_rect = self.rect;
        let mut host = std::mem::take(&mut self.glass);
        host.present_frame(
            conn,
            win,
            gc,
            depth,
            &mut surf,
            &mut shaped_r,
            card_rect,
            true,
            ui_style,
            corner_r,
            scale,
            mode,
            |s, glass_bg| self.draw_with_glass(s, engine, scale, mode, flyout_bg, accent, ui_style, glass_bg),
        );
        self.glass = host;
        self.shaped_radius = shaped_r;
        self.surf = Some(surf);
    }

    pub fn handle_motion(&mut self, mx: i32, my: i32) -> bool {
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        let nh = self.slots.iter().position(|s| hit(s.rect));
        if nh != self.hover_idx {
            self.hover_idx = nh;
            return true;
        }
        false
    }

    pub fn clear_hover(&mut self) -> bool {
        if self.hover_idx.is_some() {
            self.hover_idx = None;
            return true;
        }
        false
    }

    pub fn hover_slot(&self) -> Option<&OverflowSlot> {
        self.hover_idx.and_then(|i| self.slots.get(i))
    }

    pub fn hit_slot(&self, mx: i32, my: i32) -> Option<&OverflowSlot> {
        let hit = |r: [i32; 4]| mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        self.slots.iter().find(|s| hit(s.rect))
    }

    pub fn hit_slot_index_root(&self, rx: i32, ry: i32) -> Option<usize> {
        if !self.contains_root(rx, ry) {
            return None;
        }
        let lx = rx - self.rect[0];
        let ly = ry - self.rect[1];
        self.slots.iter().position(|s| {
            let r = s.rect;
            lx >= r[0] && lx < r[0] + r[2] && ly >= r[1] && ly < r[1] + r[3]
        })
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.slots.clear();
        self.hover_idx = None;
        self.drop_highlight = false;
        self.dragging_id = None;
        self.show_extra_drop_slot = false;
        self.drop_slot_idx = None;
        self.rect = [0; 4];
        self.shaped_radius = 0;
        self.glass.clear(conn);
    }
}

/// Crisp floating icon card following the pointer during tray icon drag-and-drop
/// (visual parity with GTK `drag_set_icon_gicon` in Python `tray.py`).
pub struct TrayDragGhost {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    size: i32,
    shaped_radius: i32,
}

impl TrayDragGhost {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            size: 0,
            shaped_radius: 0,
        }
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        icon: Option<&IconRgba>,
        rx: i32,
        ry: i32,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let p = |l: f32| (l * scale).round() as i32;
        let sz = p(32.0).max(28);
        let off = p(12.0).max(10);
        let scr = &conn.setup().roots[screen_num];
        let x = (rx + off).clamp(0, (scr.width_in_pixels as i32 - sz).max(0));
        let y = (ry + off).clamp(0, (scr.height_in_pixels as i32 - sz).max(0));
        self.size = sz;

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                sz as u16,
                sz as u16,
                EventMask::NO_EVENT,
            ) else {
                return;
            };
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        let mut shape_r = 0;
        if let Some(ref mut surf) = self.surf {
            surf.ensure_size(conn, sz as u32, sz as u32);
            if ui_style.is_modern() {
                let tok = modern_tokens_for(mode, accent);
                let r = ModernTokens::radius_px(tok.r_tile, sz, sz, scale);
                let bg = flyout_bg.unwrap_or(tok.card);
                surf.clear(tok.canvas);
                fill_rounded_rect(surf, 0, 0, sz, sz, r, bg);
                stroke_rounded_rect(surf, 0, 0, sz, sz, r, p(1.5).max(1), tok.accent);
                shape_r = r;
            } else {
                let pal = popup_colors(mode, flyout_bg, accent);
                surf.clear(pal.bg);
                surf.stroke_rect(0, 0, sz, sz, p(1.5).max(1), pal.accent);
            }
            if let Some(ic) = icon {
                let ico_sz = p(18.0).max(16) as u32;
                let scaled = if ic.w == ico_sz && ic.h == ico_sz {
                    ic.clone()
                } else {
                    scale_rgba(&ic.rgba, ic.w, ic.h, ico_sz)
                };
                blit_straight_rgba_alpha(
                    surf,
                    (sz - scaled.w as i32) / 2,
                    (sz - scaled.h as i32) / 2,
                    &scaled,
                    1.0,
                );
            }
        }
        if let Some((win, gc)) = self.win {
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(x)
                    .y(y)
                    .width(sz as u32)
                    .height(sz as u32)
                    .stack_mode(StackMode::ABOVE),
            );
            if (shape_r > 0 || self.shaped_radius > 0) && shape_r != self.shaped_radius {
                apply_popup_shape(conn, win, sz, sz, shape_r);
                self.shaped_radius = shape_r;
            }
            let _ = conn.map_window(win);
            if let Some(ref surf) = self.surf {
                let _ = surf.present(conn, win, gc, depth);
            }
            let _ = conn.flush();
        }
    }

    pub fn move_to(&self, conn: &RustConnection, screen_num: usize, rx: i32, ry: i32, scale: f32) {
        let Some((win, _)) = self.win else { return };
        let off = (12.0 * scale).round().max(10.0) as i32;
        let scr = &conn.setup().roots[screen_num];
        let x = (rx + off).clamp(0, (scr.width_in_pixels as i32 - self.size).max(0));
        let y = (ry + off).clamp(0, (scr.height_in_pixels as i32 - self.size).max(0));
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .stack_mode(StackMode::ABOVE),
        );
        let _ = conn.flush();
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
        }
        self.shaped_radius = 0;
    }
}

// ---------------------------------------------------------------------------
// 4. ClockFlyoutPopup (Zero-Flicker Solar Clock Details OR System Clock & Calendar)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockFlyoutHit {
    PrevMonth,
    NextMonth,
    GoToday,
    SelectDay(i32, i32, i32),
    OpenClockApp,
    OpenCalendars,
    OpenDateSettings,
    None,
}

pub struct ClockFlyoutPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub rect: [i32; 4],
    pub solar_mode: bool,
    pub view_year: i32,
    pub view_month: i32, // 1..=12
    pub selected_ymd: (i32, i32, i32),
    anchor_root: [i32; 4],
    anchor_edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    last_second: u64,
    date_link_rect: [i32; 4],
    prev_rect: [i32; 4],
    next_rect: [i32; 4],
    day_rects: [([i32; 4], (i32, i32, i32)); 42],
    connect_link_rect: [i32; 4],
    pub(crate) open_clock_rect: [i32; 4],
    pub(crate) calendars_rect: [i32; 4],
    pub(crate) settings_rect: [i32; 4],
    hover_btn: u8, // 0=none, 1=prev, 2=next, 3=open_clock, 4=calendars, 5=settings, 6=date_link, 7=connect_link
    hover_day: Option<usize>,
    pressed: Option<ClockFlyoutHit>,
    shaped_radius: i32,
    glass: PopupGlassHost,
}

impl ClockFlyoutPopup {
    pub fn new() -> Self {
        let (y, m, d) = today_ymd();
        Self {
            win: None,
            surf: None,
            rect: [0; 4],
            solar_mode: false,
            view_year: y,
            view_month: m,
            selected_ymd: (y, m, d),
            anchor_root: [0; 4],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 1080,
            last_second: 0,
            date_link_rect: [0; 4],
            prev_rect: [0; 4],
            next_rect: [0; 4],
            day_rects: [([0; 4], (0, 0, 0)); 42],
            connect_link_rect: [0; 4],
            open_clock_rect: [0; 4],
            calendars_rect: [0; 4],
            settings_rect: [0; 4],
            hover_btn: 0,
            hover_day: None,
            pressed: None,
            shaped_radius: 0,
            glass: PopupGlassHost::default(),
        }
    }

    pub fn set_glass(&mut self, cfg: GlassConfig, fullscreen_active: bool) {
        self.glass.set_glass(cfg, fullscreen_active);
    }

    pub fn to_card_xy(&self, wx: i32, wy: i32) -> (i32, i32) {
        self.glass.to_card_xy(wx, wy)
    }

    pub fn refresh_wallpaper_glass(&mut self, reader: &mut WallpaperBlurReader) -> bool {
        self.glass.refresh_wallpaper_glass(reader, self.rect)
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    pub fn step_month(&mut self, delta: i32) {
        let total = self.view_year * 12 + (self.view_month - 1) + delta;
        self.view_year = total.div_euclid(12);
        self.view_month = total.rem_euclid(12) + 1;
    }

    pub fn select_day(&mut self, y: i32, m: i32, d: i32) {
        self.selected_ymd = (y, m, d);
        self.view_year = y;
        self.view_month = m;
    }

    pub fn go_today(&mut self) {
        let (ty, tm, td) = today_ymd();
        self.selected_ymd = (ty, tm, td);
        self.view_year = ty;
        self.view_month = tm;
    }

    pub fn clear_hover(&mut self) -> bool {
        if self.hover_btn != 0 || self.hover_day.is_some() {
            self.hover_btn = 0;
            self.hover_day = None;
            return true;
        }
        false
    }

    pub fn tick_needs_repaint(&self) -> bool {
        let now_sec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        now_sec != self.last_second
    }

    pub(crate) fn compute_size(
        &self,
        calendar: Option<&mut CalendarStore>,
        scale: f32,
        ui_style: UiStyle,
    ) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        if self.solar_mode {
            return if ui_style.is_modern() {
                (p(328.0), p(326.0))
            } else {
                (p(320.0), p(318.0))
            };
        }
        let ev_count = calendar
            .map(|c| c.occurrences_on(self.selected_ymd).len())
            .unwrap_or(0);
        let shown = ev_count.min(4);
        if ui_style.is_modern() {
            let agenda_body_h = if shown == 0 {
                52.0
            } else {
                (shown as f32) * 46.0 + if ev_count > 4 { 20.0 } else { 0.0 }
            };
            let total_h = 318.0 + 24.0 + agenda_body_h + 10.0 + 44.0;
            return (p(328.0), p(total_h));
        }
        let agenda_body_h = if shown == 0 {
            46.0
        } else {
            ((shown as f32) * 38.0 + if ev_count > 4 { 18.0 } else { 0.0 }).max(46.0)
        };
        let total_h = 318.0 + 24.0 + agenda_body_h + 8.0 + 36.0;
        (p(328.0), p(total_h))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        solar_state: Option<&SolarState>,
        mut calendar: Option<&mut CalendarStore>,
        week_start: i32,
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
        glass_cfg: GlassConfig,
        fullscreen_active: bool,
    ) {
        self.glass.screen_num = screen_num;
        self.glass.set_glass(glass_cfg, fullscreen_active);
        let p = |l: f32| (l * scale).round() as i32;
        let was_mapped = self.visible();
        self.solar_mode = solar_state.is_some();
        if !was_mapped {
            let (ty, tm, td) = today_ymd();
            self.view_year = ty;
            self.view_month = tm;
            self.selected_ymd = (ty, tm, td);
            self.hover_btn = 0;
            self.hover_day = None;
            self.pressed = None;
        }
        let scr = &conn.setup().roots[screen_num];
        self.anchor_root = anchor_root;
        self.anchor_edge = edge;
        self.scr_w = scr.width_in_pixels as i32;
        self.scr_h = scr.height_in_pixels as i32;

        let (w, h) = self.compute_size(calendar.as_deref_mut(), scale, ui_style);
        let (x, y) = anchor_popup_pos_styled(
            anchor_root,
            w,
            h,
            edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        self.rect = [x, y, w, h];

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::LEAVE_WINDOW
                    | flyout_key_events(),
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        let Some((win, gc)) = self.win else { return };
        let Some(mut surf) = self.surf.take() else { return };
        let corner_r = if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            ModernTokens::radius_px(tok.r_window, w, h, scale)
        } else {
            0
        };
        let mut shaped_r = self.shaped_radius;
        let card_rect = self.rect;
        let mut host = std::mem::take(&mut self.glass);
        host.present_frame(
            conn,
            win,
            gc,
            depth,
            &mut surf,
            &mut shaped_r,
            card_rect,
            was_mapped,
            ui_style,
            corner_r,
            scale,
            mode,
            |s, glass_bg| {
                self.draw_with_glass(
                    s,
                    engine,
                    solar_state,
                    calendar.as_deref_mut(),
                    week_start,
                    scale,
                    mode,
                    flyout_bg,
                    accent,
                    ui_style,
                    glass_bg,
                )
            },
        );
        self.glass = host;
        self.shaped_radius = shaped_r;
        self.surf = Some(surf);
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw(
        &mut self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        solar_state: Option<&SolarState>,
        calendar: Option<&mut CalendarStore>,
        week_start: i32,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) -> i32 {
        self.draw_with_glass(
            surf,
            engine,
            solar_state,
            calendar,
            week_start,
            scale,
            mode,
            flyout_bg,
            accent,
            ui_style,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_with_glass(
        &mut self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        solar_state: Option<&SolarState>,
        calendar: Option<&mut CalendarStore>,
        week_start: i32,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
        glass_bg: Option<&PopupGlassCache>,
    ) -> i32 {
        self.last_second = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let w = self.rect[2];
        let h = self.rect[3];
        let p = |l: f32| (l * scale).round() as i32;
        let bdr = p(1.0).max(1);
        let modern = ui_style.is_modern();

        if let Some(st) = solar_state {
            // Dark-atmospheric Solar flyout (matches solar.py lines 78-89!)
            let bg = (0x11, 0x18, 0x27);
            let edge_c = (0x28, 0x36, 0x4e);
            let card_bg = (0x18, 0x22, 0x35);
            let card_edge = (0x26, 0x34, 0x4a);
            let text_hi = (0xf8, 0xfa, 0xfc);
            let text_dim = (0x94, 0xa3, 0xb8);
            let title_c = (0x88, 0x99, 0xb4);
            let amber = (0xf2, 0xb2, 0x5c);
            let blue = (0x8c, 0xbc, 0xf2);

            let shape_r = if modern {
                let tok = modern_tokens_for(ThemeMode::Dark, accent);
                draw_modern_flyout_frame_ex(surf, w, h, scale, &tok, Some(bg), Some(edge_c), bdr, None, glass_bg)
            } else {
                surf.clear(bg);
                surf.stroke_rect(0, 0, w, h, bdr, edge_c);
                0
            };

            let pad = p(14.0);
            // Top sky arc preview canvas
            let sky_h = p(76.0);
            let sky_w = w - pad * 2;
            if modern {
                let r_sky = ModernTokens::radius_px(12, sky_w, sky_h, scale);
                fill_rounded_rect(surf, pad, pad, sky_w, sky_h, r_sky, (0x16, 0x22, 0x3a));
                stroke_rounded_rect(surf, pad, pad, sky_w, sky_h, r_sky, bdr, card_edge);
            } else {
                draw_rounded_tile(surf, pad, pad, sky_w, sky_h, p(6.0) as f32, (0x16, 0x22, 0x3a), Some(card_edge));
            }
            draw_compact_solar_sky(surf, pad + p(12.0), pad + p(8.0), sky_w - p(24.0), sky_h - p(16.0), st, false);

            // Time + elevation row
            let mut y = pad + sky_h + p(10.0);
            let now_hm = format_hhmm(Some(st.now));
            let is_en = i18n::active_locale() == "en";
            draw_text_centered_v(surf, engine, pad, y, p(26.0), w / 2, &now_hm, 20.0, scale, FontRole::UiBold, text_hi);
            let elev_s = if is_en {
                format!("Sun {:+.1}°", st.elevation)
            } else {
                format!("{:+.1}°", st.elevation)
            };
            draw_text_centered_v(surf, engine, w / 2, y, p(26.0), w - pad, &elev_s, 11.5, scale, FontRole::UiRegular, text_dim);
            y += p(30.0);

            // Progress header + bar
            let prog_lbl = format!(
                "{} · {}%",
                if st.day {
                    i18n::tr("Daylight")
                } else {
                    i18n::tr("Night")
                },
                (st.phase * 100.0).round() as i32
            );
            let rem_lbl = if is_en {
                format!(
                    "{} to {}",
                    st.until_nice(st.next_event_epoch()),
                    if st.rise_next { "sunrise" } else { "sunset" }
                )
            } else {
                format!(
                    "{} · {}",
                    st.until_nice(st.next_event_epoch()),
                    if st.rise_next {
                        i18n::tr("Sunrise")
                    } else {
                        i18n::tr("Sunset")
                    }
                )
            };
            let split_x = engine
                .as_mut()
                .map_or(w / 2 + p(12.0), |e| {
                    (pad + e.measure_width(&prog_lbl, 11.0, scale, FontRole::UiRegular) + p(8.0))
                        .clamp(w / 2 - p(10.0), w - pad - p(76.0))
                });
            draw_text_centered_v(surf, engine, pad, y, p(16.0), split_x, &prog_lbl, 11.0, scale, FontRole::UiRegular, text_dim);
            draw_text_centered_v(surf, engine, split_x + p(4.0), y, p(16.0), w - pad, &rem_lbl, 11.0, scale, FontRole::UiRegular, if st.day { amber } else { blue });
            y += p(20.0);
            let bar_h = p(6.0).max(4);
            let fill_w = ((sky_w as f64) * st.phase.clamp(0.0, 1.0)).round() as i32;
            if modern {
                fill_rounded_rect(surf, pad, y, sky_w, bar_h, bar_h / 2, (0x24, 0x31, 0x48));
                fill_rounded_rect(
                    surf,
                    pad,
                    y,
                    fill_w.max(bar_h).min(sky_w),
                    bar_h,
                    bar_h / 2,
                    if st.day { amber } else { blue },
                );
            } else {
                surf.fill_rect(pad, y, sky_w, bar_h, (0x24, 0x31, 0x48));
                surf.fill_rect(pad, y, fill_w.max(2), bar_h, if st.day { amber } else { blue });
            }
            y += bar_h + p(12.0);

            // 2x2 stat cards
            let gap = p(8.0);
            let cw = (sky_w - gap) / 2;
            let ch = p(56.0);
            let rise_hdr = i18n::tr("Sunrise").to_uppercase();
            let set_hdr = i18n::tr("Sunset").to_uppercase();
            let day_hdr = i18n::tr("Daylight").to_uppercase();
            let moon_hdr = if is_en {
                "MOON".to_string()
            } else {
                format!("{}%", st.moon_lit)
            };
            let cards = [
                (
                    rise_hdr,
                    format_hhmm(st.next_rise),
                    if is_en {
                        format!("in {}", st.until_nice(st.next_rise))
                    } else {
                        st.until_nice(st.next_rise)
                    },
                    blue,
                ),
                (
                    set_hdr,
                    format_hhmm(st.next_set),
                    if is_en {
                        format!("in {}", st.until_nice(st.next_set))
                    } else {
                        st.until_nice(st.next_set)
                    },
                    amber,
                ),
                (
                    day_hdr,
                    format_span(st.daylight_sec),
                    if is_en {
                        format!("Noon {}", format_hhmm(Some(st.solar_noon)))
                    } else {
                        format_hhmm(Some(st.solar_noon))
                    },
                    text_dim,
                ),
                (
                    moon_hdr,
                    st.moon_name().to_string(),
                    if is_en {
                        format!("{}% lit", st.moon_lit)
                    } else {
                        format!("{}%", st.moon_lit)
                    },
                    blue,
                ),
            ];
            for (idx, (hdr, val, sub, sub_col)) in cards.iter().enumerate() {
                let col = (idx % 2) as i32;
                let row = (idx / 2) as i32;
                let cx = pad + col * (cw + gap);
                let cy = y + row * (ch + gap);
                if modern {
                    let rc = ModernTokens::radius_px(12, cw, ch, scale);
                    if glass_bg.is_some() {
                        glass::blend_rounded_rect_rgba(surf, cx, cy, cw, ch, rc, (24, 34, 53, 145));
                        glass::stroke_rounded_rect_rgba(surf, cx, cy, cw, ch, rc, bdr as f32, (255, 255, 255, 42));
                    } else {
                        fill_rounded_rect(surf, cx, cy, cw, ch, rc, card_bg);
                        stroke_rounded_rect(surf, cx, cy, cw, ch, rc, bdr, card_edge);
                    }
                } else {
                    draw_rounded_tile(surf, cx, cy, cw, ch, p(4.0) as f32, card_bg, Some(card_edge));
                }
                draw_text_centered_v(surf, engine, cx + p(8.0), cy + p(4.0), p(14.0), cx + cw - p(6.0), hdr, 9.5, scale, FontRole::UiBold, title_c);
                draw_text_centered_v(surf, engine, cx + p(8.0), cy + p(19.0), p(18.0), cx + cw - p(6.0), val, 12.5, scale, FontRole::UiBold, text_hi);
                draw_text_centered_v(surf, engine, cx + p(8.0), cy + p(37.0), p(15.0), cx + cw - p(6.0), sub, 10.5, scale, FontRole::UiRegular, *sub_col);
            }
            self.date_link_rect = [0; 4];
            self.prev_rect = [0; 4];
            self.next_rect = [0; 4];
            self.day_rects = [([0; 4], (0, 0, 0)); 42];
            self.connect_link_rect = [0; 4];
            self.open_clock_rect = [0; 4];
            self.calendars_rect = [0; 4];
            self.settings_rect = [0; 4];
            return shape_r;
        }

        // Standard System Clock + Monthly Calendar + Agenda Flyout
        let tok_opt = if modern {
            Some(modern_tokens_for(mode, accent))
        } else {
            None
        };
        let pal = popup_colors(mode, flyout_bg, accent);
        let (shape_r, col_text, col_dim, col_accent, col_accent_ink, col_border, col_hover, col_active) =
            if let Some(tok) = tok_opt {
                let r = draw_modern_flyout_frame_ex(surf, w, h, scale, &tok, flyout_bg, None, bdr, None, glass_bg);
                (
                    r,
                    tok.text,
                    tok.muted,
                    tok.accent,
                    tok.accent_ink,
                    tok.border,
                    tok.hover,
                    tok.accent_soft,
                )
            } else {
                surf.clear(pal.bg);
                surf.stroke_rect(0, 0, w, h, bdr, pal.border);
                (
                    0,
                    pal.text,
                    pal.dim,
                    pal.accent,
                    theme::contrast_ink(pal.accent),
                    pal.border,
                    pal.hover,
                    pal.active,
                )
            };

        let pad = p(14.0);
        let (now_y, now_m, now_d) = today_ymd();
        let (time_s, full_date) = today_time_and_full_date();

        // Big live clock header (clicking date link jumps back to today)
        draw_text_centered_v(surf, engine, pad, p(8.0), p(30.0), w - pad, &time_s, 24.0, scale, FontRole::UiRegular, col_text);
        let dl_r = [pad, p(38.0), w - pad * 2, p(20.0)];
        self.date_link_rect = dl_r;
        if self.hover_btn == 6 {
            if let Some(tok) = tok_opt {
                let hr = ModernTokens::radius_px(tok.r_tile, dl_r[2], dl_r[3], scale);
                fill_rounded_rect(surf, dl_r[0] - p(4.0), dl_r[1], dl_r[2] + p(8.0), dl_r[3], hr, col_hover);
            } else {
                surf.fill_rect(dl_r[0], dl_r[1], dl_r[2], dl_r[3], col_hover);
            }
        }
        draw_text_centered_v(surf, engine, dl_r[0], dl_r[1], dl_r[3], dl_r[0] + dl_r[2], &full_date, 11.5, scale, FontRole::UiRegular, col_accent);
        if modern {
            if glass_bg.is_some() {
                let lc = if mode == ThemeMode::Light { (0, 0, 0, 32) } else { (255, 255, 255, 36) };
                glass::blend_rounded_rect_rgba(surf, pad, p(63.0), w - pad * 2, bdr, 0, lc);
            } else {
                surf.fill_rect(pad, p(63.0), w - pad * 2, bdr, col_border);
            }
        } else {
            surf.fill_rect(bdr, p(63.0), w - bdr * 2, bdr, col_border);
        }

        // Month header + < > arrows
        let hdr_y = p(69.0);
        let hdr_h = p(26.0);
        let month_label = format!("{} {}", month_name(self.view_month), self.view_year);
        draw_text_centered_v(surf, engine, pad, hdr_y, hdr_h, w - p(76.0), &month_label, 12.5, scale, FontRole::UiBold, col_text);

        let btn_sz = p(24.0);
        let next_r = [w - pad - btn_sz, hdr_y + (hdr_h - btn_sz) / 2, btn_sz, btn_sz];
        let prev_r = [next_r[0] - btn_sz - p(4.0), next_r[1], btn_sz, btn_sz];
        self.prev_rect = prev_r;
        self.next_rect = next_r;
        if let Some(tok) = tok_opt {
            for (code, br) in [(1u8, prev_r), (2u8, next_r)] {
                let nr = ModernTokens::radius_px(tok.r_pill, br[2], br[3], scale);
                let hot = self.hover_btn == code;
                let fill = if hot { tok.hover } else { tok.card2 };
                let gfill = if tok.is_light {
                    if hot { (255, 255, 255, 195) } else { (255, 255, 255, 130) }
                } else if hot {
                    (255, 255, 255, 42)
                } else {
                    (255, 255, 255, 20)
                };
                let gbdr = if tok.is_light { (0, 0, 0, 38) } else { (255, 255, 255, 44) };
                draw_modern_pill_ex(surf, br[0], br[1], br[2], br[3], nr, bdr, fill, gfill, Some(tok.border), Some(gbdr), glass_bg);
            }
        } else {
            if self.hover_btn == 1 {
                surf.fill_rect(prev_r[0], prev_r[1], prev_r[2], prev_r[3], col_hover);
            }
            if self.hover_btn == 2 {
                surf.fill_rect(next_r[0], next_r[1], next_r[2], next_r[3], col_hover);
            }
        }
        draw_text_centered_hv(surf, engine, prev_r[0], prev_r[1], prev_r[2], prev_r[3], "▲", 10.0, scale, FontRole::UiRegular, col_text);
        draw_text_centered_hv(surf, engine, next_r[0], next_r[1], next_r[2], next_r[3], "▼", 10.0, scale, FontRole::UiRegular, col_text);

        // Weekday headers
        let ws = week_start.rem_euclid(7) as usize;
        let wd_names = [
            i18n::tr("Mo"),
            i18n::tr("Tu"),
            i18n::tr("We"),
            i18n::tr("Th"),
            i18n::tr("Fr"),
            i18n::tr("Sa"),
            i18n::tr("Su"),
        ];
        let grid_w = w - pad * 2;
        let cell_w = grid_w / 7;
        let grid_x0 = (w - cell_w * 7) / 2;
        let cell_h = p(32.0);
        let wd_y = p(97.0);
        for c in 0..7 {
            let lbl = wd_names[(ws + c) % 7];
            draw_text_centered_hv(
                surf,
                engine,
                grid_x0 + c as i32 * cell_w,
                wd_y,
                cell_w,
                p(18.0),
                lbl,
                10.5,
                scale,
                FontRole::UiRegular,
                col_dim,
            );
        }

        // Compute 6x7 day grid dates + pre-fetch cached event dots & selected-day agenda
        let first_wd_mon0 = weekday_mon0(self.view_year, self.view_month, 1) as i32;
        let lead = (first_wd_mon0 - ws as i32).rem_euclid(7);
        let first_ymd = add_days_ymd((self.view_year, self.view_month, 1), -(lead as i64));
        let last_ymd = add_days_ymd(first_ymd, 41);

        let mut cell_dots: Vec<Vec<Rgb>> = vec![Vec::new(); 42];
        let mut selected_events: Vec<CalOccurrence> = Vec::new();
        let mut has_feeds = false;
        let mut cal_status = String::new();

        if let Some(cal) = calendar {
            has_feeds = cal.feed_count() > 0;
            cal_status = cal.status_text();
            {
                let occs_map = cal.occurrences_between(first_ymd, last_ymd);
                for (slot, cell) in cell_dots.iter_mut().enumerate() {
                    let ymd = add_days_ymd(first_ymd, slot as i64);
                    if let Some(list) = occs_map.get(&ymd) {
                        let mut dots = Vec::with_capacity(3);
                        for o in list {
                            if dots.len() >= 3 {
                                break;
                            }
                            if !dots.contains(&o.color) {
                                dots.push(o.color);
                            }
                        }
                        for o in list {
                            if dots.len() >= 3 {
                                break;
                            }
                            if dots.len() < list.len().min(3) {
                                dots.push(o.color);
                            }
                        }
                        *cell = dots;
                    }
                }
                if self.selected_ymd >= first_ymd && self.selected_ymd <= last_ymd {
                    if let Some(list) = occs_map.get(&self.selected_ymd) {
                        selected_events = list.clone();
                    }
                }
            }
            if self.selected_ymd < first_ymd || self.selected_ymd > last_ymd {
                selected_events = cal.occurrences_on(self.selected_ymd);
            }
        }

        // 6x7 clickable day grid with accent today badge, crisp selected ring, and colored dots
        let grid_y = p(117.0);
        let sel_bdr = p(2.0).max(2);
        let dot_r = p(2.0).max(2);
        for slot in 0..42i32 {
            let r = slot / 7;
            let c = slot % 7;
            let cx = grid_x0 + c * cell_w;
            let cy = grid_y + r * cell_h;
            let ymd = add_days_ymd(first_ymd, slot as i64);
            self.day_rects[slot as usize] = ([cx, cy, cell_w, cell_h], ymd);

            let in_month = ymd.0 == self.view_year && ymd.1 == self.view_month;
            let is_today = ymd == (now_y, now_m, now_d);
            let is_selected = ymd == self.selected_ymd;
            let is_hovered = self.hover_day == Some(slot as usize);

            if let Some(tok) = tok_opt {
                let ix = cx + p(3.0);
                let iy = cy + p(1.0);
                let iw = (cell_w - p(6.0)).max(12);
                let ih = (cell_h - p(2.0)).max(12);
                let pill_r = ModernTokens::radius_px(tok.r_pill, iw, ih, scale);
                if is_today {
                    fill_rounded_rect(surf, ix, iy, iw, ih, pill_r, col_accent);
                    if is_selected {
                        stroke_rounded_rect(
                            surf,
                            ix + bdr,
                            iy + bdr,
                            (iw - bdr * 2).max(4),
                            (ih - bdr * 2).max(4),
                            (pill_r - bdr).max(1),
                            bdr,
                            col_accent_ink,
                        );
                    }
                } else if is_selected {
                    let gfill = if is_hovered {
                        if tok.is_light { (255, 255, 255, 200) } else { (255, 255, 255, 42) }
                    } else {
                        (col_accent.0, col_accent.1, col_accent.2, if tok.is_light { 42 } else { 52 })
                    };
                    draw_modern_pill_ex(
                        surf,
                        ix,
                        iy,
                        iw,
                        ih,
                        pill_r,
                        sel_bdr,
                        if is_hovered { col_hover } else { col_active },
                        gfill,
                        Some(col_accent),
                        Some((col_accent.0, col_accent.1, col_accent.2, 225)),
                        glass_bg,
                    );
                } else if is_hovered {
                    let gfill = if tok.is_light { (255, 255, 255, 175) } else { (255, 255, 255, 36) };
                    let gbdr = if tok.is_light { (0, 0, 0, 42) } else { (255, 255, 255, 48) };
                    draw_modern_pill_ex(
                        surf,
                        ix,
                        iy,
                        iw,
                        ih,
                        pill_r,
                        bdr,
                        col_hover,
                        gfill,
                        Some(col_border),
                        Some(gbdr),
                        glass_bg,
                    );
                }
            } else {
                let ix = cx + p(2.0);
                let iy = cy + p(1.0);
                let iw = cell_w - p(4.0);
                let ih = cell_h - p(2.0);
                if is_today {
                    surf.fill_rect(ix, iy, iw, ih, col_accent);
                    if is_selected {
                        surf.stroke_rect(ix, iy, iw, ih, bdr, col_accent_ink);
                    }
                } else if is_selected {
                    surf.fill_rect(ix, iy, iw, ih, if is_hovered { col_hover } else { col_active });
                    surf.stroke_rect(ix, iy, iw, ih, sel_bdr, col_accent);
                } else if is_hovered {
                    surf.fill_rect(ix, iy, iw, ih, col_hover);
                }
            }

            let col = if is_today {
                col_accent_ink
            } else if in_month {
                col_text
            } else {
                col_dim
            };
            let role = if is_today || is_selected {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let s = ymd.2.to_string();
            draw_text_centered_hv(surf, engine, cx, cy + p(2.0), cell_w, p(19.0), &s, 11.0, scale, role, col);

            // Colored event dots underneath the day number (up to 3)
            let dots = &cell_dots[slot as usize];
            if !dots.is_empty() {
                let step = dot_r * 2 + p(3.0);
                let total_w = (dots.len() as i32 - 1) * step;
                let start_x = cx + cell_w / 2 - total_w / 2;
                let dot_y = cy + cell_h - p(6.0);
                for (di, &dcol) in dots.iter().enumerate() {
                    let eff_col = if is_today && rgb_dist(dcol, col_accent) < 110 {
                        col_accent_ink
                    } else {
                        dcol
                    };
                    draw_event_dot(surf, start_x + (di as i32) * step, dot_y, dot_r, eff_col);
                }
            }
        }

        // Divider above Agenda section
        let ag_div_y = p(314.0);
        if modern {
            surf.fill_rect(pad, ag_div_y, w - pad * 2, bdr, col_border);
        } else {
            surf.fill_rect(bdr, ag_div_y, w - bdr * 2, bdr, col_border);
        }

        // Selected day heading + status
        let ag_y = p(320.0);
        let day_heading = format_selected_day_heading(self.selected_ymd, now_y);
        let status_max = if cal_status.is_empty() {
            w - pad
        } else {
            w - pad - p(96.0)
        };
        draw_text_centered_v(
            surf,
            engine,
            pad,
            ag_y,
            p(22.0),
            status_max,
            &day_heading,
            12.0,
            scale,
            FontRole::UiBold,
            col_text,
        );
        if !cal_status.is_empty() {
            draw_text_centered_v(
                surf,
                engine,
                w - pad - p(92.0),
                ag_y,
                p(22.0),
                w - pad,
                &cal_status,
                9.5,
                scale,
                FontRole::UiRegular,
                col_dim,
            );
        }

        // Agenda event rows (up to 4) or empty state + connect hint
        let ev_y = ag_y + p(24.0);
        self.connect_link_rect = [0; 4];
        if selected_events.is_empty() {
            if let Some(tok) = tok_opt {
                let empty_h = p(48.0);
                draw_modern_section_card_ex(surf, pad, ev_y, w - pad * 2, empty_h, tok.r_card, scale, &tok, glass_bg, false, None);
                let in_x = pad + p(10.0);
                draw_text_centered_v(
                    surf,
                    engine,
                    in_x,
                    ev_y + p(4.0),
                    p(18.0),
                    w - pad - p(10.0),
                    i18n::tr("No events"),
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    col_dim,
                );
                if !has_feeds {
                    let link_r = [pad + p(6.0), ev_y + p(23.0), w - pad * 2 - p(12.0), p(20.0)];
                    self.connect_link_rect = link_r;
                    if self.hover_btn == 7 {
                        let lr = ModernTokens::radius_px(tok.r_pill, link_r[2], link_r[3], scale);
                        let gfill = if tok.is_light { (255, 255, 255, 175) } else { (255, 255, 255, 36) };
                        draw_modern_pill_ex(surf, link_r[0], link_r[1], link_r[2], link_r[3], lr, bdr, col_hover, gfill, None, None, glass_bg);
                    }
                    draw_text_centered_v(
                        surf,
                        engine,
                        in_x,
                        link_r[1],
                        link_r[3],
                        link_r[0] + link_r[2] - p(4.0),
                        i18n::tr("Connect an online calendar (iCal)"),
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        col_accent,
                    );
                }
            } else {
                draw_text_centered_v(
                    surf,
                    engine,
                    pad,
                    ev_y,
                    p(18.0),
                    w - pad,
                    i18n::tr("No events"),
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    col_dim,
                );
                if !has_feeds {
                    let link_r = [pad, ev_y + p(20.0), w - pad * 2, p(20.0)];
                    self.connect_link_rect = link_r;
                    if self.hover_btn == 7 {
                        surf.fill_rect(link_r[0], link_r[1], link_r[2], link_r[3], col_hover);
                    }
                    draw_text_centered_v(
                        surf,
                        engine,
                        link_r[0],
                        link_r[1],
                        link_r[3],
                        link_r[0] + link_r[2],
                        i18n::tr("Connect an online calendar (iCal)"),
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        col_accent,
                    );
                }
            }
        } else if let Some(tok) = tok_opt {
            // Modern: sleek 12 lpx rounded Agenda event cards (tok.card2 + tok.border)
            let row_h = p(40.0);
            let row_gap = p(6.0);
            let card_w = w - pad * 2;
            let bar_w = p(4.0).max(3);
            let text_x = pad + p(10.0) + bar_w + p(8.0);
            for (i, occ) in selected_events.iter().take(4).enumerate() {
                let ry = ev_y + (i as i32) * (row_h + row_gap);
                draw_modern_section_card_ex(surf, pad, ry, card_w, row_h, tok.r_card, scale, &tok, glass_bg, false, None);
                let bh = (row_h - p(14.0)).max(8);
                fill_rounded_rect(surf, pad + p(9.0), ry + p(7.0), bar_w, bh, bar_w / 2, occ.color);
                let title_line = occ.title.lines().next().unwrap_or(&occ.title);
                draw_text_centered_v(
                    surf,
                    engine,
                    text_x,
                    ry + p(3.0),
                    p(18.0),
                    pad + card_w - p(8.0),
                    title_line,
                    11.0,
                    scale,
                    FontRole::UiBold,
                    col_text,
                );
                let when_s = format_occurrence_when(occ, self.selected_ymd);
                let loc_line = occ.location.lines().next().unwrap_or("").trim();
                let sub = if loc_line.is_empty() {
                    when_s
                } else {
                    format!("{when_s}  ·  {loc_line}")
                };
                draw_text_centered_v(
                    surf,
                    engine,
                    text_x,
                    ry + p(20.0),
                    p(16.0),
                    pad + card_w - p(8.0),
                    &sub,
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    col_dim,
                );
            }
            if selected_events.len() > 4 {
                let more_y = ev_y + 4 * (row_h + row_gap);
                let more_s = if i18n::active_locale() == "en" {
                    format!("+ {} more", selected_events.len() - 4)
                } else {
                    format!("+{}", selected_events.len() - 4)
                };
                draw_text_centered_v(
                    surf,
                    engine,
                    pad + p(4.0),
                    more_y,
                    p(16.0),
                    w - pad,
                    &more_s,
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    col_dim,
                );
            }
        } else {
            let row_h = p(34.0);
            let row_gap = p(4.0);
            let bar_w = p(3.0).max(3);
            let text_x = pad + bar_w + p(8.0);
            for (i, occ) in selected_events.iter().take(4).enumerate() {
                let ry = ev_y + (i as i32) * (row_h + row_gap);
                surf.fill_rect(pad, ry + p(2.0), bar_w, row_h - p(4.0), occ.color);
                let title_line = occ.title.lines().next().unwrap_or(&occ.title);
                draw_text_centered_v(
                    surf,
                    engine,
                    text_x,
                    ry,
                    p(18.0),
                    w - pad,
                    title_line,
                    11.0,
                    scale,
                    FontRole::UiBold,
                    col_text,
                );
                let when_s = format_occurrence_when(occ, self.selected_ymd);
                let loc_line = occ.location.lines().next().unwrap_or("").trim();
                let sub = if loc_line.is_empty() {
                    when_s
                } else {
                    format!("{when_s}  ·  {loc_line}")
                };
                draw_text_centered_v(
                    surf,
                    engine,
                    text_x,
                    ry + p(17.0),
                    p(16.0),
                    w - pad,
                    &sub,
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    col_dim,
                );
            }
            if selected_events.len() > 4 {
                let more_y = ev_y + 4 * (row_h + row_gap);
                let more_s = if i18n::active_locale() == "en" {
                    format!("+ {} more", selected_events.len() - 4)
                } else {
                    format!("+{}", selected_events.len() - 4)
                };
                draw_text_centered_v(
                    surf,
                    engine,
                    pad,
                    more_y,
                    p(16.0),
                    w - pad,
                    &more_s,
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    col_dim,
                );
            }
        }

        // Footer buttons: Open Clock · Calendars... · Date & time
        let open_lbl = i18n::tr("Open Clock");
        let cal_lbl = i18n::tr("Calendars...");
        let set_lbl = i18n::tr("Date & time");
        let labels = [open_lbl, cal_lbl, set_lbl];
        let fit_footer_rects = |engine: &mut Option<TextEngine>,
                                pt: f32,
                                def: [i32; 3],
                                gap_px: i32,
                                pill_y: i32,
                                pill_h: i32|
         -> ([i32; 4], [i32; 4], [i32; 4]) {
            let avail = (w - pad * 2 - gap_px * 2).max(p(120.0));
            let [w0, w1, w2] = match engine.as_mut() {
                Some(e) => {
                    let mut measure = |l: &str, lpt: f32| e.measure_width(l, lpt, scale, FontRole::UiRegular);
                    let full = labels.map(|l| measure(l, pt) + p(FOOTER_FULL_PAD));
                    let small = labels.map(|l| measure(l, FOOTER_SMALL_PT) + p(FOOTER_SMALL_PAD));
                    fit_footer_widths(full, small, def, avail, p(40.0))
                }
                None => def,
            };
            let r0 = [pad, pill_y, w0, pill_h];
            let r1 = [pad + w0 + gap_px, pill_y, w1, pill_h];
            let r2 = [w - pad - w2, pill_y, w2, pill_h];
            (r0, r1, r2)
        };
        if let Some(tok) = tok_opt {
            let foot_y = h - p(44.0);
            if glass_bg.is_some() {
                let lc = if tok.is_light { (0, 0, 0, 32) } else { (255, 255, 255, 36) };
                glass::blend_rounded_rect_rgba(surf, pad, foot_y, w - pad * 2, bdr, 0, lc);
            } else {
                surf.fill_rect(pad, foot_y, w - pad * 2, bdr, col_border);
            }
            let pill_y = foot_y + p(8.0);
            let pill_h = p(28.0);
            let (open_r, cal_r, set_r) = fit_footer_rects(
                engine,
                10.5,
                [p(92.0), p(100.0), p(96.0)],
                p(6.0),
                pill_y,
                pill_h,
            );
            self.open_clock_rect = open_r;
            self.calendars_rect = cal_r;
            self.settings_rect = set_r;
            for (code, br, label) in [
                (3u8, open_r, open_lbl),
                (4u8, cal_r, cal_lbl),
                (5u8, set_r, set_lbl),
            ] {
                let pr = ModernTokens::radius_px(tok.r_pill, br[2], br[3], scale);
                let hot = self.hover_btn == code;
                let fill = if hot { tok.hover } else { tok.card2 };
                let rim = if hot { tok.accent } else { tok.border };
                let gfill = if tok.is_light {
                    if hot { (255, 255, 255, 200) } else { (255, 255, 255, 138) }
                } else if hot {
                    (255, 255, 255, 40)
                } else {
                    (255, 255, 255, 20)
                };
                let gbdr = if hot {
                    (tok.accent.0, tok.accent.1, tok.accent.2, 220)
                } else if tok.is_light {
                    (0, 0, 0, 38)
                } else {
                    (255, 255, 255, 42)
                };
                draw_modern_pill_ex(surf, br[0], br[1], br[2], br[3], pr, bdr, fill, gfill, Some(rim), Some(gbdr), glass_bg);
                let pt = footer_label_pt(engine, label, 10.5, br[2], scale);
                draw_text_centered_hv(
                    surf,
                    engine,
                    br[0],
                    br[1],
                    br[2],
                    br[3],
                    label,
                    pt,
                    scale,
                    FontRole::UiRegular,
                    glass_accent_ink(&tok, glass_bg),
                );
            }
        } else {
            let foot_y = h - p(36.0);
            surf.fill_rect(bdr, foot_y, w - bdr * 2, bdr, col_border);
            let (open_r, cal_r, set_r) = fit_footer_rects(
                engine,
                11.0,
                [p(92.0), p(104.0), p(96.0)],
                p(4.0),
                foot_y + p(4.0),
                p(28.0),
            );
            self.open_clock_rect = open_r;
            self.calendars_rect = cal_r;
            self.settings_rect = set_r;
            if self.hover_btn == 3 {
                surf.fill_rect(open_r[0], open_r[1], open_r[2], open_r[3], col_hover);
            }
            if self.hover_btn == 4 {
                surf.fill_rect(cal_r[0], cal_r[1], cal_r[2], cal_r[3], col_hover);
            }
            if self.hover_btn == 5 {
                surf.fill_rect(set_r[0], set_r[1], set_r[2], set_r[3], col_hover);
            }
            for (br, label) in [(open_r, open_lbl), (cal_r, cal_lbl), (set_r, set_lbl)] {
                let pt = footer_label_pt(engine, label, 11.0, br[2], scale);
                draw_text_centered_hv(
                    surf,
                    engine,
                    br[0],
                    br[1],
                    br[2],
                    br[3],
                    label,
                    pt,
                    scale,
                    FontRole::UiRegular,
                    col_accent,
                );
            }
        }
        shape_r
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        solar_state: Option<&SolarState>,
        mut calendar: Option<&mut CalendarStore>,
        week_start: i32,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let Some((win, gc)) = self.win else { return };
        self.solar_mode = solar_state.is_some();
        let (w, h) = self.compute_size(calendar.as_deref_mut(), scale, ui_style);
        let p = |l: f32| (l * scale).round() as i32;
        let (x, y) = anchor_popup_pos_styled(
            self.anchor_root,
            w,
            h,
            self.anchor_edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        self.rect = [x, y, w, h];
        let Some(mut surf) = self.surf.take() else { return };
        let corner_r = if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            ModernTokens::radius_px(tok.r_window, w, h, scale)
        } else {
            0
        };
        let mut shaped_r = self.shaped_radius;
        let card_rect = self.rect;
        let mut host = std::mem::take(&mut self.glass);
        host.present_frame(
            conn,
            win,
            gc,
            depth,
            &mut surf,
            &mut shaped_r,
            card_rect,
            true,
            ui_style,
            corner_r,
            scale,
            mode,
            |s, glass_bg| {
                self.draw_with_glass(
                    s,
                    engine,
                    solar_state,
                    calendar.as_deref_mut(),
                    week_start,
                    scale,
                    mode,
                    flyout_bg,
                    accent,
                    ui_style,
                    glass_bg,
                )
            },
        );
        self.glass = host;
        self.shaped_radius = shaped_r;
        self.surf = Some(surf);
    }

    pub fn handle_motion(&mut self, mx: i32, my: i32) -> bool {
        let hit = |r: [i32; 4]| r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        let nb = if hit(self.prev_rect) {
            1
        } else if hit(self.next_rect) {
            2
        } else if hit(self.open_clock_rect) {
            3
        } else if hit(self.calendars_rect) {
            4
        } else if hit(self.settings_rect) {
            5
        } else if hit(self.date_link_rect) {
            6
        } else if hit(self.connect_link_rect) {
            7
        } else {
            0
        };
        let nd = if nb == 0 && !self.solar_mode {
            self.day_rects.iter().position(|(r, _)| hit(*r))
        } else {
            None
        };
        if nb != self.hover_btn || nd != self.hover_day {
            self.hover_btn = nb;
            self.hover_day = nd;
            return true;
        }
        false
    }

    pub fn handle_click(&self, mx: i32, my: i32) -> ClockFlyoutHit {
        let hit = |r: [i32; 4]| r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        if hit(self.prev_rect) {
            ClockFlyoutHit::PrevMonth
        } else if hit(self.next_rect) {
            ClockFlyoutHit::NextMonth
        } else if hit(self.date_link_rect) {
            ClockFlyoutHit::GoToday
        } else if hit(self.open_clock_rect) {
            ClockFlyoutHit::OpenClockApp
        } else if hit(self.calendars_rect) || hit(self.connect_link_rect) {
            ClockFlyoutHit::OpenCalendars
        } else if hit(self.settings_rect) {
            ClockFlyoutHit::OpenDateSettings
        } else if !self.solar_mode {
            for (r, ymd) in &self.day_rects {
                if hit(*r) {
                    return ClockFlyoutHit::SelectDay(ymd.0, ymd.1, ymd.2);
                }
            }
            ClockFlyoutHit::None
        } else {
            ClockFlyoutHit::None
        }
    }

    pub fn handle_press(&mut self, mx: i32, my: i32) {
        let hit = self.handle_click(mx, my);
        self.pressed = (hit != ClockFlyoutHit::None).then_some(hit);
    }

    pub fn has_press(&self) -> bool {
        self.pressed.is_some()
    }

    pub fn handle_release(&mut self, mx: i32, my: i32) -> ClockFlyoutHit {
        let Some(p) = self.pressed.take() else {
            return ClockFlyoutHit::None;
        };
        let cur = self.handle_click(mx, my);
        if cur == p { cur } else { ClockFlyoutHit::None }
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.rect = [0; 4];
        self.hover_btn = 0;
        self.hover_day = None;
        self.pressed = None;
        self.shaped_radius = 0;
        self.glass.clear(conn);
    }
}

fn rgb_dist(a: Rgb, b: Rgb) -> i32 {
    (i32::from(a.0) - i32::from(b.0)).abs()
        + (i32::from(a.1) - i32::from(b.1)).abs()
        + (i32::from(a.2) - i32::from(b.2)).abs()
}

fn draw_event_dot(surf: &mut ShmSurface, cx: i32, cy: i32, radius: i32, rgb: Rgb) {
    let r = radius.max(2);
    let r2 = r * r;
    for dy in -r..=r {
        for dx in -r..=r {
            if dx * dx + dy * dy <= r2 {
                surf.fill_rect(cx + dx, cy + dy, 1, 1, rgb);
            }
        }
    }
}

/// Room a footer button keeps around its label at the full size, in logical px.
const FOOTER_FULL_PAD: f32 = 12.0;
/// Smaller size a footer label drops to when the full size does not fit its button.
const FOOTER_SMALL_PT: f32 = 9.5;
/// Room around a label at the smaller size: at least the inset [`footer_label_pt`] asks for.
const FOOTER_SMALL_PAD: f32 = 6.0;

/// Size to draw a footer label at in a button `bw` physical px wide: `pt` when the text fits
/// with [`FOOTER_SMALL_PAD`] to spare, else [`FOOTER_SMALL_PT`].
fn footer_label_pt(engine: &mut Option<TextEngine>, label: &str, pt: f32, bw: i32, scale: f32) -> f32 {
    let inset = (FOOTER_SMALL_PAD * scale).round() as i32;
    let too_wide = engine.as_mut().is_some_and(|e| e.measure_width(label, pt, scale, FontRole::UiRegular) > bw - inset);
    if too_wide {
        FOOTER_SMALL_PT
    } else {
        pt
    }
}

/// Widths of the three footer buttons (Open Clock, Calendars..., Date & time) in `avail` px.
/// `full` is each label at its full size with padding, `small` at [`FOOTER_SMALL_PT`]. Uses the
/// default widths when every label fits them; else full widths, then small ones, sharing what
/// is left. Only when even the small sizes overflow do the outer two give way: the Calendars
/// link always keeps room for its whole text.
fn fit_footer_widths(full: [i32; 3], small: [i32; 3], def: [i32; 3], avail: i32, min_w: i32) -> [i32; 3] {
    let sum = |v: [i32; 3]| v[0] + v[1] + v[2];
    if (0..3).all(|i| full[i] <= def[i]) && sum(def) <= avail {
        return def;
    }
    // Each button at least its small width, so the full size never ends up narrower.
    let full = [0, 1, 2].map(|i| full[i].max(small[i]));
    if sum(full) <= avail {
        let extra = avail - sum(full);
        return [full[0] + extra / 3, full[1] + extra / 3, full[2] + extra - 2 * (extra / 3)];
    }
    if sum(small) <= avail {
        // Move each button from its small width toward its full one by the same share.
        let room = avail - sum(small);
        let want = sum(full) - sum(small);
        let grow = |i: usize| ((full[i] - small[i]) as i64 * room as i64 / want.max(1) as i64) as i32;
        let (g0, g1) = (grow(0), grow(1));
        return [small[0] + g0, small[1] + g1, avail - small[0] - g0 - small[1] - g1];
    }
    let mid = small[1].min(avail - 2 * min_w).max(min_w);
    let rest = avail - mid;
    let outer = (small[0] + small[2]).max(1);
    let w0 = ((small[0] as i64 * rest as i64 / outer as i64) as i32).clamp(min_w.min(rest / 2), rest - min_w.min(rest / 2));
    [w0, mid, rest - w0]
}

fn format_selected_day_heading(ymd: (i32, i32, i32), now_year: i32) -> String {
    long_date_in(i18n::current_locale(), ymd, ymd.0 != now_year)
}

/// Ukrainian month names in the genitive, the form used after a day number ("10 грудня").
const UK_MONTHS_GENITIVE: [&str; 12] = [
    "січня", "лютого", "березня", "квітня", "травня", "червня", "липня", "серпня", "вересня", "жовтня",
    "листопада", "грудня",
];

/// Weekday and date in `locale`: English `Thursday, December 10, 2026`; Ukrainian
/// `четвер, 10 грудня 2026 р.` (weekday in lower case, month in the genitive). The year is
/// left out when `show_year` is false.
fn long_date_in(locale: &str, (y, m, d): (i32, i32, i32), show_year: bool) -> String {
    const WEEKDAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
    let wd = i18n::tr_locale(locale, WEEKDAYS[usize::from(weekday_mon0(y, m, d)).min(6)]);
    if i18n::resolve_locale(locale).code == "uk" {
        let month = UK_MONTHS_GENITIVE[(m.clamp(1, 12) - 1) as usize];
        let wd = wd.to_lowercase();
        return if show_year {
            format!("{wd}, {d} {month} {y} р.")
        } else {
            format!("{wd}, {d} {month}")
        };
    }
    let month = i18n::tr_locale(locale, MONTHS_EN[(m.clamp(1, 12) - 1) as usize]);
    if show_year {
        format!("{wd}, {month} {d}, {y}")
    } else {
        format!("{wd}, {month} {d}")
    }
}

fn format_occurrence_when(occ: &CalOccurrence, day: (i32, i32, i32)) -> String {
    if occ.all_day {
        return i18n::tr("All day").to_string();
    }
    let a = if occ.start.ymd() == day {
        format!("{:02}:{:02}", occ.start.hour, occ.start.minute)
    } else {
        "…".to_string()
    };
    let b = if occ.end.ymd() == day {
        format!("{:02}:{:02}", occ.end.hour, occ.end.minute)
    } else {
        "…".to_string()
    };
    if occ.end == occ.start {
        a
    } else {
        format!("{a} – {b}")
    }
}

pub fn today_ymd() -> (i32, i32, i32) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    (tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

fn today_time_and_full_date() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    let time_s = format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
    let date_s = long_date_in(
        i18n::current_locale(),
        (tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday),
        true,
    );
    (time_s, date_s)
}

const MONTHS_EN: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October",
    "November", "December",
];

fn month_name(m: i32) -> &'static str {
    i18n::tr(MONTHS_EN[(m.clamp(1, 12) - 1) as usize])
}

// ---------------------------------------------------------------------------
// 5. VolumeFlyoutPopup (Master + Output Device Switcher + Per-App Sound Bars!)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AudioSinkEntry {
    pub index: i64,
    pub name: String,
    pub desc: String,
    pub is_default: bool,
}

#[derive(Clone)]
pub struct AudioAppStream {
    pub index: i64,
    /// App key of the remembered output routes.
    pub key: String,
    pub name: String,
    pub binary: String,
    pub icon_name: String,
    pub pid: u32,
    pub level: u8,
    pub muted: bool,
    /// Paused by the app: listed after the ones that play.
    pub corked: bool,
    /// The server lets this stream's volume be changed.
    pub adjustable: bool,
    /// Index of the output it plays on now.
    pub sink: Option<i64>,
    /// Remembered output, also while that one is unplugged.
    pub route: Option<String>,
    /// The app's own icon, set by the taskbar after `set_snapshot`.
    pub icon: Option<IconRgba>,
    row_rect: [i32; 4],
    mute_rect: [i32; 4],
    track_rect: [i32; 4],
    output_rect: [i32; 4],
}

/// App rows the flyout shows at once; more scroll.
const MAX_APP_ROWS: usize = 5;
/// Recording rows shown at once; more scroll.
const MAX_REC_ROWS: usize = 3;

/// App-local EN/УКР text of the mixer's own labels.
fn tl(en: &'static str, uk: &'static str) -> &'static str {
    if i18n::active_locale() == "uk" {
        uk
    } else {
        en
    }
}

/// Live / Muted badge around its text: left pad, dot, gap, right pad (25), the two pixels the
/// centred text keeps free, and room for rounding each part to the pixel grid.
const MIC_BADGE_CHROME: f32 = 29.0;

/// Text of the microphone badge, muted and live.
fn mic_badge_labels(locale: &str) -> [&'static str; 2] {
    [i18n::tr_locale(locale, "Mic Muted"), i18n::tr_locale(locale, "Mic Live")]
}

/// Logical width of the badge: the wider of its two labels plus [`MIC_BADGE_CHROME`].
fn mic_badge_logical_w(engine: &mut TextEngine, scale: f32, labels: [&str; 2]) -> f32 {
    let tw = labels.iter().map(|l| engine.measure_width(l, 10.0, scale, FontRole::UiBold)).max().unwrap_or(0);
    (tw as f32 / scale).ceil() + MIC_BADGE_CHROME
}

/// The microphone filter row: which filter, whether it runs, whether it can run at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoiseFilterState {
    pub on: bool,
    /// `false`: the filter's plugin is missing, the row is shown disabled.
    pub installed: bool,
    /// WebRTC noise suppression instead of the noise gate.
    pub suppression: bool,
}

impl NoiseFilterState {
    fn label(&self) -> &'static str {
        if self.suppression {
            tl("Noise suppression", "Придушення шуму")
        } else {
            tl("Noise gate", "Поріг шуму")
        }
    }
}

/// Keyboard focus inside the flyout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    AppOutput(usize),
    AppMute(usize),
    AppSlider(usize),
    RecOutput(usize),
    RecMute(usize),
    RecSlider(usize),
    InHeader,
    MicMute,
    MicSlider,
    Noise,
    Mixer,
    OutHeader,
    MasterMute,
    Master,
}

/// Which list a row's device menu belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuKind {
    App,
    Rec,
}

/// The default capture source as the flyout's microphone row shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicState {
    pub muted: bool,
    /// Loudest channel in percent (may pass 100 when boosted).
    pub level: u16,
}

/// What the flyout asks of the sound server; the taskbar carries it out over its one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MixerAction {
    /// Stream, percent, unmute first.
    StreamVolume(u32, u16, bool),
    StreamMute(u32, bool),
    /// Remember (or forget with `None`) the output of an app and move its streams there.
    Route { key: String, sink: Option<String> },
    DefaultSink(String),
    MoveStream(u32, String),
    DefaultSource(String),
    /// Percent, unmute first.
    MicVolume(u16, bool),
    MicMute(bool),
    RecVolume(u32, u16, bool),
    RecMute(u32, bool),
    MoveRec(u32, String),
    ToggleNoiseFilter,
}

/// The microphone row, or `None` when there is no real capture source (none at all, or only the
/// monitor of an output).
fn mic_from_snapshot(snap: &Snapshot) -> Option<MicState> {
    let src = snap.default_source()?;
    if src.is_monitor_source() {
        return None;
    }
    Some(MicState { muted: src.mute, level: Vol(src.volume.clone()).pct() })
}

/// Rows the flyout lists (playing apps first, then paused ones, each in the sound server's order;
/// the list scrolls past `MAX_APP_ROWS`) and every stream that follows the default output: the
/// ones without a remembered output, or whose remembered output is unplugged.
fn split_rows(
    streams: Vec<AudioAppStream>,
    sinks: &[AudioSinkEntry],
) -> (Vec<AudioAppStream>, Vec<i64>) {
    let follow = streams
        .iter()
        .filter(|st| {
            st.route
                .as_ref()
                .is_none_or(|r| !sinks.iter().any(|s| &s.name == r))
        })
        .map(|st| st.index)
        .collect();
    let mut shown = streams;
    shown.sort_by_key(|st| st.corked);
    (shown, follow)
}

/// Capture devices (outputs' monitors left out) and the apps recording from them.
fn capture_from_snapshot(snap: &Snapshot) -> (Vec<AudioSinkEntry>, Vec<AudioAppStream>) {
    let sources = snap
        .sources
        .iter()
        .filter(|s| !s.name.is_empty() && !s.is_monitor_source())
        .map(|s| AudioSinkEntry {
            index: s.index as i64,
            name: s.name.clone(),
            // The noise filter's own input reads in the user's language.
            desc: micfx::Mode::from_source_node(&s.name)
                .map_or_else(|| s.label().to_string(), |m| m.device_label(i18n::current_locale()).to_string()),
            is_default: s.name == snap.server.default_source,
        })
        .collect();
    let recs = snap
        .source_outputs
        .iter()
        .filter(|so| !crate::audio_link::is_hidden_capture(&so.props))
        .filter(|so| !snap.sources.iter().any(|s| s.index == so.source && s.is_monitor_source()))
        .map(|so| {
            let name = ["application.name", "media.name", "node.name"]
                .iter()
                .map(|n| so.props.str(n))
                .find(|s| !s.is_empty())
                .unwrap_or_else(|| i18n::tr("Application"))
                .to_string();
            AudioAppStream {
                index: so.index as i64,
                key: routing::stream_key_props(&so.props),
                name,
                binary: so.props.str("application.process.binary").to_string(),
                icon_name: so.props.str("application.icon_name").to_string(),
                pid: so.props.str("application.process.id").parse().unwrap_or(0),
                level: Vol(so.volume.clone()).pct().min(150) as u8,
                muted: so.mute,
                corked: so.corked,
                adjustable: so.has_volume && so.volume_writable,
                sink: Some(so.source as i64),
                route: None,
                icon: None,
                row_rect: [0; 4],
                mute_rect: [0; 4],
                track_rect: [0; 4],
                output_rect: [0; 4],
            }
        })
        .collect();
    (sources, recs)
}

/// Outputs and app streams of one native snapshot.
fn mixer_from_snapshot(snap: &Snapshot, routes: &Routes) -> (Vec<AudioSinkEntry>, Vec<AudioAppStream>) {
    let sinks = snap
        .sinks
        .iter()
        .filter(|s| !s.name.is_empty())
        .map(|s| AudioSinkEntry {
            index: s.index as i64,
            name: s.name.clone(),
            desc: s.label().to_string(),
            is_default: s.name == snap.server.default_sink,
        })
        .collect();
    let streams = snap
        .sink_inputs
        .iter()
        .map(|si| {
            let key = routing::stream_key_props(&si.props);
            let name = ["application.name", "media.name", "node.name"]
                .iter()
                .map(|n| si.props.str(n))
                .find(|s| !s.is_empty())
                .unwrap_or_else(|| i18n::tr("Application"))
                .to_string();
            AudioAppStream {
                index: si.index as i64,
                name,
                binary: si.props.str("application.process.binary").to_string(),
                icon_name: si.props.str("application.icon_name").to_string(),
                pid: si.props.str("application.process.id").parse().unwrap_or(0),
                level: Vol(si.volume.clone()).pct().min(150) as u8,
                muted: si.mute,
                corked: si.corked,
                adjustable: si.has_volume && si.volume_writable,
                sink: Some(si.sink as i64),
                route: routes.get(&key).cloned(),
                key,
                icon: None,
                row_rect: [0; 4],
                mute_rect: [0; 4],
                track_rect: [0; 4],
                output_rect: [0; 4],
            }
        })
        .collect();
    (sinks, streams)
}

/// Colours of a sharp slider.
#[derive(Clone, Copy)]
struct SliderInk {
    rail: Rgb,
    fill: Rgb,
    danger: Rgb,
    /// One-unit outline of the thumb, against the fill.
    edge: Rgb,
    disabled: Rgb,
}

/// Flat slider with a square thumb, every edge snapped so 125/150/175 % show no seams: rail 4,
/// thumb 8 x 16 logical px with a one-unit outline, no radius anywhere. With `max` above 100 the
/// part past 100 % is the boost zone, filled in `danger`.
fn draw_sharp_slider(
    surf: &mut ShmSurface,
    r: [i32; 4],
    value: u16,
    max: u16,
    scale: f32,
    ink: &SliderInk,
    enabled: bool,
) {
    let [tx, ty, tw, th] = r;
    if tw <= 0 || th <= 0 {
        return;
    }
    let max = max.max(100);
    let rail_h = ((4.0 * scale).round() as i32).clamp(2, th);
    let ry = ty + (th - rail_h) / 2;
    let x_at = |v: u16| tx + ((tw as f32) * (v.min(max) as f32 / max as f32)).round() as i32;
    let (x100, xv) = (x_at(100), x_at(value));
    let fill = if enabled { ink.fill } else { ink.disabled };
    surf.fill_rect(tx, ry, tw, rail_h, ink.rail);
    if max > 100 {
        surf.fill_rect(x100, ry, tx + tw - x100, rail_h, mix_rgb(ink.rail, ink.danger, 0.35));
    }
    let lit = xv.min(x100) - tx;
    if lit > 0 {
        surf.fill_rect(tx, ry, lit, rail_h, fill);
    }
    if xv > x100 {
        surf.fill_rect(x100, ry, xv - x100, rail_h, ink.danger);
    }
    let kw = ((8.0 * scale).round() as i32).max(5);
    let kh = ((16.0 * scale).round() as i32).clamp(8, th);
    let kx = (xv - kw / 2).clamp(tx, (tx + tw - kw).max(tx));
    let ky = ty + (th - kh) / 2;
    let b = snap::snap_border(1.0, scale);
    surf.fill_rect(kx, ky, kw, kh, ink.edge);
    surf.fill_rect(kx + b, ky + b, kw - 2 * b, kh - 2 * b, if value > 100 { ink.danger } else { fill });
}

/// Square or rounded scrollbar: `shown` of `total` rows from `first`.
fn draw_scrollbar(
    surf: &mut ShmSurface,
    r: [i32; 4],
    first: usize,
    shown: usize,
    total: usize,
    ink: &MixerInk<'_>,
) {
    let min_thumb = nfua_common_rs::scrollbar::VScrollbar::min_thumb_px(r[2], r[3]);
    let Some(sb) = nfua_common_rs::scrollbar::VScrollbar::from_counts(
        r[0],
        r[1],
        r[2],
        r[3],
        shown as i32,
        total as i32,
        first as i32,
        min_thumb,
        r[2].max(16),
    ) else {
        return;
    };
    if ink.modern {
        let tr = sb.track_w / 2;
        fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, tr, ink.border);
        fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, tr, ink.dim);
    } else {
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, ink.border);
        surf.fill_rect(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, ink.dim);
    }
}

/// Slider value (0..=`max`) under `mx`.
fn value_in_rect(rect: [i32; 4], mx: i32, max: u16) -> u16 {
    let [tx, _, tw, _] = rect;
    if tw <= 0 {
        return 0;
    }
    let frac = ((mx - tx) as f32 / tw as f32).clamp(0.0, 1.0);
    (frac * max.max(100) as f32).round() as u16
}

fn in_px_rect(r: [i32; 4], mx: i32, my: i32) -> bool {
    r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3]
}

/// Device list of one app or recording row, drawn over the flyout.
struct OutputMenu {
    kind: MenuKind,
    stream: usize,
    scroll: usize,
    rect: [i32; 4],
    /// Visible rows: rectangle + option (0 = default output, n = `sinks[n - 1]`).
    rows: Vec<([i32; 4], usize)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VolumeHover {
    None,
    Mute,
    Mixer,
    Header,
    /// Row `n` of the open output list under the header (`sinks[n]`).
    OutRow(usize),
    /// The microphone's Live / Muted badge.
    Mic,
    BtStereoLock,
    StreamMute(usize),
    Output(usize),
    Option(usize),
    /// Input device header and row `n` of its open list (`sources[n]`).
    InHeader,
    InRow(usize),
    MicMute,
    Noise,
    RecMute(usize),
    RecOutput(usize),
}

/// Colours the app rows and the output list need from either look.
struct MixerInk<'a> {
    modern: bool,
    light: bool,
    bg: Rgb,
    border: Rgb,
    hover: Rgb,
    text: Rgb,
    dim: Rgb,
    accent: Rgb,
    danger: Rgb,
    glass_bg: Option<&'a PopupGlassCache>,
}

/// Compact `Output name ▾` selector, right-aligned in `r`.
fn draw_output_selector(
    surf: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    r: [i32; 4],
    label: &str,
    scale: f32,
    ink: &MixerInk<'_>,
    hot: bool,
) {
    let p = |l: f32| (l * scale).round() as i32;
    if hot {
        if ink.modern {
            let rr = ModernTokens::radius_px(8, r[2], r[3], scale);
            draw_modern_pill_ex(
                surf,
                r[0],
                r[1],
                r[2],
                r[3],
                rr,
                p(1.0).max(1),
                ink.hover,
                if ink.light { (255, 255, 255, 190) } else { (255, 255, 255, 36) },
                None,
                None,
                ink.glass_bg,
            );
        } else {
            surf.fill_rect(r[0], r[1], r[2], r[3], ink.hover);
        }
    }
    let col = if hot { ink.text } else { ink.dim };
    let half = p(3.0).max(3);
    let tip_x = r[0] + r[2] - p(6.0) - half;
    let ty = r[1] + (r[3] - half) / 2;
    for i in 0..half {
        surf.fill_rect(tip_x - half + 1 + i, ty + i, (half - i) * 2 - 1, 1, col);
    }
    let right = tip_x - half - p(4.0);
    let left = r[0] + p(6.0);
    let width = engine.as_mut().map_or(0, |e| {
        let shown = e.elide_right(label, (right - left).max(12), 10.0, scale, FontRole::UiRegular);
        e.measure_width(&shown, 10.0, scale, FontRole::UiRegular)
    });
    draw_text_centered_v(
        surf,
        engine,
        (right - width).max(left),
        r[1],
        r[3],
        right + 1,
        label,
        10.0,
        scale,
        FontRole::UiRegular,
        col,
    );
}

/// Refined status colors for the microphone badge: muted crimson vs live emerald,
/// with matching border, status indicator dot, and WCAG-verified foreground ink.
struct MicBadgeStyle {
    bg: Rgb,
    fg: Rgb,
    border: Rgb,
    dot: Rgb,
}

fn mic_badge_style(muted: bool, light_surface: bool, tok: Option<&ModernTokens>) -> MicBadgeStyle {
    if let Some(tok) = tok {
        let raw_status = if muted { tok.danger } else { tok.success };
        let bg = mix_rgb(tok.card2, raw_status, if tok.is_light { 0.16 } else { 0.22 });
        let border = mix_rgb(tok.border, raw_status, 0.58);
        let raw_fg = if tok.is_light {
            mix_rgb(raw_status, (0, 0, 0), 0.40)
        } else {
            mix_rgb(raw_status, (255, 255, 255), 0.65)
        };
        let fg = theme::ensure_visible_on_bg(raw_fg, bg, 4.5);
        let dot = theme::ensure_visible_on_bg(raw_status, bg, 3.0);
        return MicBadgeStyle { bg, fg, border, dot };
    }
    match (muted, light_surface) {
        (true, false) => MicBadgeStyle {
            bg: (0x4c, 0x16, 0x20),
            fg: (0xff, 0xd4, 0xda),
            border: (0x9f, 0x2c, 0x3e),
            dot: (0xf8, 0x71, 0x71),
        },
        (false, false) => MicBadgeStyle {
            bg: (0x14, 0x3b, 0x30),
            fg: (0x7e, 0xf2, 0xc9),
            border: (0x26, 0x73, 0x5b),
            dot: (0x34, 0xd3, 0x99),
        },
        (true, true) => MicBadgeStyle {
            bg: (0xfc, 0xe1, 0xe4),
            fg: (0x99, 0x14, 0x28),
            border: (0xe6, 0x95, 0xa0),
            dot: (0xc8, 0x1e, 0x1e),
        },
        (false, true) => MicBadgeStyle {
            bg: (0xd8, 0xf3, 0xe6),
            fg: (0x0c, 0x59, 0x3a),
            border: (0x7d, 0xc9, 0xa5),
            dot: (0x0e, 0x87, 0x3b),
        },
    }
}

/// Pill/square tag at the left of a header row (`Output`, `Input`); returns where text goes on.
#[allow(clippy::too_many_arguments)]
fn draw_output_badge(
    surf: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    hdr: [i32; 4],
    scale: f32,
    modern: bool,
    bg: Rgb,
    border: Rgb,
    fg: Rgb,
) -> i32 {
    draw_tag_badge(surf, engine, hdr, scale, modern, i18n::tr("Output"), [bg, border, fg], None)
}

#[allow(clippy::too_many_arguments)]
fn draw_tag_badge(
    surf: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    hdr: [i32; 4],
    scale: f32,
    modern: bool,
    label: &str,
    [bg, border, fg]: [Rgb; 3],
    glass_bg: Option<&PopupGlassCache>,
) -> i32 {
    let p = |l: f32| (l * scale).round() as i32;
    let tw = engine.as_mut().map_or(p(40.0), |e| {
        e.measure_width(label, 9.5, scale, FontRole::UiBold)
    });
    let bw = tw + p(12.0);
    let bh = p(if modern { 18.0 } else { 16.0 });
    let bx = hdr[0] + p(if modern { 6.0 } else { 4.0 });
    let by = hdr[1] + (hdr[3] - bh) / 2;
    let bdr = snap::snap_border(1.0, scale);
    if modern {
        let pr = bh / 2;
        draw_modern_pill_ex(
            surf,
            bx,
            by,
            bw,
            bh,
            pr,
            bdr,
            bg,
            (fg.0, fg.1, fg.2, 42),
            Some(border),
            Some((border.0, border.1, border.2, 165)),
            glass_bg,
        );
    } else {
        surf.fill_rect(bx, by, bw, bh, bg);
        surf.stroke_rect(bx, by, bw, bh, bdr, border);
    }
    draw_text_centered_hv(surf, engine, bx, by, bw, bh, label, 9.5, scale, FontRole::UiBold, fg);
    bx + bw + p(8.0)
}

pub enum VolumeFlyoutHit {
    ToggleMute,
    SetLevel(u8),
    SwitchSink,
    ToggleBtStereoLock,
    StreamChanged,
    OpenMixer,
    None,
}

pub struct VolumeFlyoutPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub rect: [i32; 4],
    header_rect: [i32; 4],
    mute_rect: [i32; 4],
    track_rect: [i32; 4],
    dev_bat_rect: [i32; 4],
    bt_lock_rect: [i32; 4],
    mixer_rect: [i32; 4],
    mic_rect: [i32; 4],
    mic_badge_rect: [i32; 4],
    /// Measured logical width of the Live / Muted badge (0 until a text engine measured it).
    mic_badge_w: f32,
    /// Output list under the header: rectangle + index into `sinks`.
    out_rows: Vec<([i32; 4], usize)>,
    /// The output list under the header is open.
    outputs_open: bool,
    pub sinks: Vec<AudioSinkEntry>,
    pub streams: Vec<AudioAppStream>,
    /// Every stream (shown or not) that follows the default output when it changes.
    follow_inputs: Vec<i64>,
    pub mic: Option<MicState>,
    /// Target of the left button while it is down: it acts on release over the same target.
    pressed: Option<VolumeHover>,
    pub device_batteries: Vec<DeviceBattery>,
    pub bt_stereo_lock: bool,
    pub dragging_slider: bool,
    pub dragging_stream: Option<usize>,
    hover: VolumeHover,
    menu: Option<OutputMenu>,
    sep_y: i32,
    output_sep_y: i32,
    output_card_rect: [i32; 4],
    anchor_root: [i32; 4],
    anchor_edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    shaped_radius: i32,
    /// Requests for the sound server, drained by the taskbar.
    actions: Vec<MixerAction>,
    /// Capture devices for the input selector (monitors left out).
    pub sources: Vec<AudioSinkEntry>,
    /// Apps recording from a microphone.
    pub recs: Vec<AudioAppStream>,
    /// First app / recording row shown.
    app_scroll: usize,
    rec_scroll: usize,
    /// Scrollbar tracks of the app and recording lists (zero when they fit).
    app_bar_rect: [i32; 4],
    rec_bar_rect: [i32; 4],
    rec_sep_y: i32,
    rec_label_y: i32,
    in_header_rect: [i32; 4],
    in_rows: Vec<([i32; 4], usize)>,
    inputs_open: bool,
    mic_mute_rect: [i32; 4],
    mic_track_rect: [i32; 4],
    noise_rect: [i32; 4],
    /// Microphone filter row; `None` hides it.
    pub noise: Option<NoiseFilterState>,
    pub dragging_mic: bool,
    pub dragging_rec: Option<usize>,
    dragging_bar: Option<(MenuKind, nfua_common_rs::scrollbar::VScrollbar, i32)>,
    focus: Option<Focus>,
    /// Highest level a slider reaches (100–150, `volume_boost_max`).
    pub boost_max: u16,
    /// The sound server is not running: the output header says so.
    pub server_down: bool,
    /// The second drag after the warning may pass 100 %.
    boost_free: bool,
    boost_warned: bool,
    glass: PopupGlassHost,
}

impl VolumeFlyoutPopup {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            rect: [0; 4],
            header_rect: [0; 4],
            mute_rect: [0; 4],
            track_rect: [0; 4],
            dev_bat_rect: [0; 4],
            bt_lock_rect: [0; 4],
            mixer_rect: [0; 4],
            mic_rect: [0; 4],
            mic_badge_rect: [0; 4],
            mic_badge_w: 0.0,
            out_rows: Vec::new(),
            outputs_open: false,
            sinks: Vec::new(),
            streams: Vec::new(),
            follow_inputs: Vec::new(),
            mic: None,
            pressed: None,
            device_batteries: Vec::new(),
            bt_stereo_lock: false,
            dragging_slider: false,
            dragging_stream: None,
            hover: VolumeHover::None,
            menu: None,
            sep_y: 0,
            output_sep_y: 0,
            output_card_rect: [0; 4],
            anchor_root: [0; 4],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 1080,
            shaped_radius: 0,
            actions: Vec::new(),
            sources: Vec::new(),
            recs: Vec::new(),
            app_scroll: 0,
            rec_scroll: 0,
            app_bar_rect: [0; 4],
            rec_bar_rect: [0; 4],
            rec_sep_y: 0,
            rec_label_y: 0,
            in_header_rect: [0; 4],
            in_rows: Vec::new(),
            inputs_open: false,
            mic_mute_rect: [0; 4],
            mic_track_rect: [0; 4],
            noise_rect: [0; 4],
            noise: None,
            dragging_mic: false,
            dragging_rec: None,
            dragging_bar: None,
            focus: None,
            boost_max: 100,
            server_down: false,
            boost_free: false,
            boost_warned: false,
            glass: PopupGlassHost::default(),
        }
    }

    pub fn set_glass(&mut self, cfg: GlassConfig, fullscreen_active: bool) {
        self.glass.set_glass(cfg, fullscreen_active);
    }

    pub fn to_card_xy(&self, wx: i32, wy: i32) -> (i32, i32) {
        self.glass.to_card_xy(wx, wy)
    }

    pub fn refresh_wallpaper_glass(&mut self, reader: &mut WallpaperBlurReader) -> bool {
        self.glass.refresh_wallpaper_glass(reader, self.rect)
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    pub fn has_bluetooth_sink(&self) -> bool {
        self.sinks
            .iter()
            .any(|s| bt_stereo::is_bluetooth_sink_name(&s.name, &s.desc))
    }

    pub fn set_device_batteries(&mut self, devs: Vec<DeviceBattery>) {
        self.device_batteries = devs;
    }

    /// Show the sound server's state from the taskbar's session (read when the flyout opens and
    /// after each change event while it is open).
    pub fn set_snapshot(&mut self, snap: &Snapshot, routes: &Routes) {
        let (sinks, streams) = mixer_from_snapshot(snap, routes);
        let (sources, recs) = capture_from_snapshot(snap);
        self.set_mixer(sinks, streams, mic_from_snapshot(snap));
        self.sources = sources;
        self.recs = recs;
        self.rec_scroll = self.rec_scroll.min(self.recs.len().saturating_sub(MAX_REC_ROWS));
        self.dragging_mic = false;
        self.dragging_rec = None;
        self.bt_stereo_lock = bt_stereo::bt_stereo_lock_enabled(&bt_stereo::default_config_dir());
    }

    /// What the flyout asked of the sound server since the last call.
    pub fn take_actions(&mut self) -> Vec<MixerAction> {
        std::mem::take(&mut self.actions)
    }

    fn set_mixer(&mut self, sinks: Vec<AudioSinkEntry>, streams: Vec<AudioAppStream>, mic: Option<MicState>) {
        let (shown, follow) = split_rows(streams, &sinks);
        self.sinks = sinks;
        self.streams = shown;
        self.follow_inputs = follow;
        self.mic = mic;
        self.app_scroll = self.app_scroll.min(self.streams.len().saturating_sub(MAX_APP_ROWS));
        self.menu = None;
        self.outputs_open = false;
        self.inputs_open = false;
        self.pressed = None;
        self.dragging_stream = None;
    }

    pub fn active_sink_label(&self) -> String {
        if self.server_down {
            return tl("Sound server is not running", "Звуковий сервер не запущено").to_string();
        }
        self.sinks
            .iter()
            .find(|s| s.is_default)
            .or_else(|| self.sinks.first())
            .map_or_else(
                || i18n::tr("Speakers (Default Output)").to_string(),
                |s| s.desc.clone(),
            )
    }

    /// Heights of the open output list (0 while closed) and of the input card (device header,
    /// its open list, microphone slider, filter row).
    fn middle_heights(&self, scale: f32, ui_style: UiStyle) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        let modern = ui_style.is_modern();
        let item_h = p(if modern { 28.0 } else { 24.0 });
        let out_h = if self.outputs_open && self.sinks.len() > 1 {
            p(4.0) + self.sinks.len() as i32 * item_h
        } else {
            0
        };
        let mic_h = if self.mic.is_some() {
            let in_list = if self.inputs_open && self.sources.len() > 1 {
                p(4.0) + self.sources.len() as i32 * item_h
            } else {
                0
            };
            let noise = if self.noise.is_some() { p(if modern { 30.0 } else { 26.0 }) } else { 0 };
            p(if modern { 28.0 + 32.0 + 16.0 } else { 24.0 + 28.0 + 12.0 }) + in_list + noise
        } else {
            0
        };
        (out_h, mic_h)
    }

    /// Height the app list and the recording list add at the top (0 when empty).
    fn top_heights(&self, scale: f32, ui_style: UiStyle) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        let modern = ui_style.is_modern();
        let block = |n: usize| match (n, modern) {
            (0, _) => 0,
            (n, true) => p(48.0) + n as i32 * p(48.0),
            (n, false) => p(26.0) + n as i32 * p(46.0),
        };
        let apps = block(self.streams.len().min(MAX_APP_ROWS));
        let recs = match self.recs.len().min(MAX_REC_ROWS) {
            0 => 0,
            n => block(n) + p(2.0),
        };
        (apps, recs)
    }

    fn extra_bottom_heights(&self, scale: f32, ui_style: UiStyle) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        let modern = ui_style.is_modern();
        let bt_h = if self.has_bluetooth_sink() {
            p(if modern { 34.0 } else { 28.0 })
        } else {
            0
        };
        let bat_rows = self.device_batteries.len().min(3) as i32;
        let bat_h = if bat_rows > 0 {
            p(10.0) + bat_rows * p(18.0)
        } else {
            0
        };
        (bat_h, bt_h)
    }

    fn compute_size(&self, scale: f32, ui_style: UiStyle) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        let (bat_h, bt_h) = self.extra_bottom_heights(scale, ui_style);
        let (out_h, mic_h) = self.middle_heights(scale, ui_style);
        let (apps_h, recs_h) = self.top_heights(scale, ui_style);
        let extra_bottom = bat_h + bt_h + out_h + mic_h;
        if ui_style.is_modern() {
            return (p(340.0), p(140.0) + apps_h + recs_h + extra_bottom);
        }
        (p(330.0), p(108.0) + apps_h + recs_h + extra_bottom)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        level: u8,
        muted: bool,
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
        glass_cfg: GlassConfig,
        fullscreen_active: bool,
    ) {
        self.glass.screen_num = screen_num;
        self.glass.set_glass(glass_cfg, fullscreen_active);
        let p = |l: f32| (l * scale).round() as i32;
        let scr = &conn.setup().roots[screen_num];
        self.anchor_root = anchor_root;
        self.anchor_edge = edge;
        self.scr_w = scr.width_in_pixels as i32;
        self.scr_h = scr.height_in_pixels as i32;
        let (w, h) = self.compute_size(scale, ui_style);
        let (x, y) = anchor_popup_pos_styled(
            anchor_root,
            w,
            h,
            edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        let was_mapped = self.visible();
        self.rect = [x, y, w, h];

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::LEAVE_WINDOW
                    | flyout_key_events(),
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        let Some((win, gc)) = self.win else { return };
        let Some(mut surf) = self.surf.take() else { return };
        let corner_r = if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            ModernTokens::radius_px(tok.r_window, w, h, scale)
        } else {
            0
        };
        let mut shaped_r = self.shaped_radius;
        let card_rect = self.rect;
        let mut host = std::mem::take(&mut self.glass);
        host.present_frame(
            conn,
            win,
            gc,
            depth,
            &mut surf,
            &mut shaped_r,
            card_rect,
            was_mapped,
            ui_style,
            corner_r,
            scale,
            mode,
            |s, glass_bg| self.draw_with_glass(s, engine, level, muted, scale, mode, flyout_bg, accent, ui_style, glass_bg),
        );
        self.glass = host;
        self.shaped_radius = shaped_r;
        self.surf = Some(surf);
    }

    /// Every rectangle of the flyout, top to bottom:
    /// apps, separator, microphone inset sub-card, BT device batteries, BT stereo lock,
    /// Audio Center pill, horizontal divider, and the grouped Output section at the bottom
    /// (`Output` device header + optional list + master speaker slider, Fitts's-law pinned).
    /// Drawing and hit-testing both read these, so they cannot drift apart.
    fn layout(&mut self, w: i32, h: i32, scale: f32, ui_style: UiStyle) {
        let p = |l: f32| (l * scale).round() as i32;
        // Every edge is snapped from the window side it hangs on (logical distance plus the pixel
        // heights of the blocks in between), so neighbours share edges exactly at 125/150/175 %
        // and the bottom group stays put whatever is shown above it.
        let left = |d: f32| snap::snap(d, scale);
        let right = |d: f32| w - snap::snap(d, scale);
        let up = |d: f32, px: i32| h - snap::snap(d, scale) - px;
        let edges = |x0: i32, y0: i32, x1: i32, y1: i32| [x0, y0, (x1 - x0).max(0), (y1 - y0).max(0)];
        let modern = ui_style.is_modern();
        let pad = 14.0;
        let pct_w = 38.0;
        let n = self.streams.len().min(MAX_APP_ROWS) as i32;

        let (bat_h, bt_h) = self.extra_bottom_heights(scale, ui_style);
        let (out_h, mic_h) = self.middle_heights(scale, ui_style);

        let list_above_hdr = self.anchor_edge == BarEdge::Bottom;
        // Header `(top, bottom)` and first output row, all from the bottom edge, plus the master
        // row, the inset of its contents and where the blocks above start.
        let (hdr_y, list_y, row_y, mute_w, inset, footer) = if modern {
            self.output_card_rect = edges(left(pad), up(86.0, out_h), right(pad), up(10.0, 0));
            self.output_sep_y = up(94.0, out_h);
            let hdr_y = if list_above_hdr {
                (up(80.0, 0), up(52.0, 0))
            } else {
                (up(80.0, out_h), up(52.0, out_h))
            };
            let list_y = if list_above_hdr { up(80.0, out_h) } else { up(48.0, out_h) };
            (hdr_y, list_y, (up(48.0, 0), up(16.0, 0)), 32.0, pad + 8.0, (134.0, out_h))
        } else {
            self.output_card_rect = [0; 4];
            let (hdr_y, list_y, sep) = if list_above_hdr {
                ((up(62.0, 0), up(38.0, 0)), up(62.0, out_h), (68.0, out_h))
            } else {
                ((up(62.0, out_h), up(38.0, out_h)), up(34.0, out_h), (68.0, out_h))
            };
            self.output_sep_y = up(sep.0, sep.1);
            (hdr_y, list_y, (up(34.0, 0), up(6.0, 0)), 30.0, pad, (sep.0 + 32.0, sep.1))
        };
        let hdr_inset = if modern { pad + 8.0 } else { pad - 2.0 };
        // Bands above the output group, bottom to top: Audio Center, BT lock, batteries, mic.
        let footer_y = up(footer.0, footer.1);
        let bt_y = footer_y - bt_h;
        let bat_y = bt_y - bat_h;
        let mic_y = bat_y - mic_h;

        self.header_rect = edges(left(hdr_inset), hdr_y.0, right(hdr_inset), hdr_y.1);
        self.out_rows = if out_h > 0 {
            let item_h = p(if modern { 28.0 } else { 24.0 });
            let [hx, _, hw, _] = self.header_rect;
            (0..self.sinks.len())
                .map(|i| ([hx, list_y + i as i32 * item_h, hw, item_h], i))
                .collect()
        } else {
            Vec::new()
        };
        if mic_h > 0 {
            let card = edges(left(pad), mic_y + p(4.0), right(pad), mic_y + mic_h - p(2.0));
            let hdr_h = p(if modern { 28.0 } else { 24.0 });
            let item_h = hdr_h;
            let hdr = [card[0] + p(4.0), card[1] + p(3.0), card[2] - p(8.0), hdr_h];
            let bh = p(if modern { 24.0 } else { 22.0 }).min(hdr_h);
            // Sized to its wider label; without a text engine, the old fixed guesses.
            let bw_log = match self.mic_badge_w {
                w if w > 0.0 => w,
                _ if i18n::current_locale() == "en" => 88.0,
                _ => 132.0,
            };
            let bw = p(bw_log).min(hdr[2] / 2);
            self.mic_rect = card;
            self.in_header_rect = hdr;
            self.mic_badge_rect = [hdr[0] + hdr[2] - p(3.0) - bw, hdr[1] + (hdr_h - bh) / 2, bw, bh];
            let mut y = hdr[1] + hdr_h;
            self.in_rows = if self.inputs_open && self.sources.len() > 1 {
                let rows = (0..self.sources.len())
                    .map(|i| ([hdr[0], y + p(2.0) + i as i32 * item_h, hdr[2], item_h], i))
                    .collect();
                y += p(4.0) + self.sources.len() as i32 * item_h;
                rows
            } else {
                Vec::new()
            };
            let srow_h = p(if modern { 32.0 } else { 28.0 });
            let mute_px = p(mute_w);
            self.mic_mute_rect = [hdr[0], y, mute_px, srow_h];
            let mx = hdr[0] + mute_px + p(8.0);
            self.mic_track_rect = [mx, y, (hdr[0] + hdr[2] - p(pct_w) - mx - p(6.0)).max(p(40.0)), srow_h];
            y += srow_h;
            self.noise_rect = if self.noise.is_some() {
                [hdr[0], y + p(1.0), hdr[2], p(if modern { 28.0 } else { 24.0 })]
            } else {
                [0; 4]
            };
        } else {
            self.mic_rect = [0; 4];
            self.mic_badge_rect = [0; 4];
            self.in_header_rect = [0; 4];
            self.in_rows = Vec::new();
            self.mic_mute_rect = [0; 4];
            self.mic_track_rect = [0; 4];
            self.noise_rect = [0; 4];
        }
        self.mute_rect = edges(left(inset), row_y.0, left(inset + mute_w), row_y.1);
        let tr_x = left(inset + mute_w + 8.0);
        let tr_r = right(inset + pct_w + 6.0).max(tr_x + p(40.0));
        self.track_rect = edges(tr_x, row_y.0, tr_r, row_y.1);
        self.dev_bat_rect = if bat_h > 0 {
            edges(left(pad), bat_y + p(2.0), right(pad), bat_y + p(2.0) + (bat_h - p(4.0)).max(p(16.0)))
        } else {
            [0; 4]
        };
        self.bt_lock_rect = if bt_h > 0 {
            edges(left(pad), bt_y + p(2.0), right(pad), bt_y + p(2.0) + (bt_h - p(6.0)).max(p(20.0)))
        } else {
            [0; 4]
        };
        let (mix_gap, mix_h) = if modern { (4.0, 28.0) } else { (3.0, 26.0) };
        self.mixer_rect = edges(
            left(pad),
            up(footer.0 - mix_gap, footer.1),
            right(pad),
            up(footer.0 - mix_gap - mix_h, footer.1),
        );

        // App rows (the visible window of the list), then recording rows under them, from the top.
        let (app_in, step, label_off, first_off) = if modern {
            (pad + 10.0, p(48.0), p(10.0), p(36.0))
        } else {
            (pad, p(46.0), 0, p(24.0))
        };
        let (app_l, app_r) = (left(app_in), right(app_in));
        let out_l = right(app_in + 128.0);
        let mute_r = left(app_in + 26.0);
        let track_l = left(app_in + 26.0 + 8.0);
        let track_r = right(app_in + pct_w + 6.0).max(track_l + p(40.0));
        let place = |list: &mut [AudioAppStream], scroll: usize, shown: usize, top: i32| {
            for (i, st) in list.iter_mut().enumerate() {
                if i < scroll || i >= scroll + shown {
                    st.row_rect = [0; 4];
                    st.mute_rect = [0; 4];
                    st.track_rect = [0; 4];
                    st.output_rect = [0; 4];
                    continue;
                }
                let ay = top + (i - scroll) as i32 * step;
                st.row_rect = edges(app_l, ay, app_r, ay + step);
                st.output_rect = edges(out_l, ay - p(1.0), app_r, ay - p(1.0) + p(17.0));
                let sy = ay + p(17.0);
                st.mute_rect = edges(app_l, sy, mute_r, sy + p(24.0));
                st.track_rect = edges(track_l, sy, track_r, sy + p(24.0));
            }
        };
        let n_apps = self.streams.len().min(MAX_APP_ROWS);
        self.app_scroll = self.app_scroll.min(self.streams.len().saturating_sub(MAX_APP_ROWS));
        place(&mut self.streams, self.app_scroll, n_apps, first_off);
        let bar_w = p(4.0).max(3);
        let bar_x = right(pad) + (p(pad) - bar_w) / 2;
        self.app_bar_rect = if self.streams.len() > MAX_APP_ROWS {
            [bar_x, first_off, bar_w, n * step]
        } else {
            [0; 4]
        };
        self.sep_y = match (n, modern) {
            (0, _) => 0,
            (_, true) => p(48.0) + n * p(48.0),
            (_, false) => p(28.0) + n * p(46.0),
        };
        let n_recs = self.recs.len().min(MAX_REC_ROWS);
        self.rec_scroll = self.rec_scroll.min(self.recs.len().saturating_sub(MAX_REC_ROWS));
        if n_recs > 0 {
            let top = if n > 0 { self.sep_y + p(2.0) } else { 0 };
            self.rec_label_y = top + if modern { label_off + p(6.0) } else { p(6.0) };
            place(&mut self.recs, self.rec_scroll, n_recs, top + first_off);
            self.rec_bar_rect = if self.recs.len() > MAX_REC_ROWS {
                [bar_x, top + first_off, bar_w, n_recs as i32 * step]
            } else {
                [0; 4]
            };
            self.rec_sep_y = top + if modern { p(48.0) } else { p(28.0) } + n_recs as i32 * step;
        } else {
            place(&mut self.recs, 0, 0, 0);
            self.rec_bar_rect = [0; 4];
            self.rec_sep_y = 0;
            self.rec_label_y = 0;
        }

        // Output list: under its selector, moved up as far as it needs to stay inside.
        if let Some(mut menu) = self.menu.take() {
            let (list, options) = match menu.kind {
                MenuKind::App => (&self.streams, self.sinks.len() + 1),
                MenuKind::Rec => (&self.recs, self.sources.len() + 1),
            };
            if let Some(st) = list.get(menu.stream).filter(|st| st.output_rect[2] > 0) {
                let item_h = p(26.0);
                let frame = p(1.0).max(1);
                let edge = p(8.0);
                let fit = (((h - edge * 2 - frame * 2) / item_h).max(1) as usize).min(options);
                menu.scroll = menu.scroll.min(options - fit);
                let mw = p(250.0).min(w - edge * 2);
                let mh = fit as i32 * item_h + frame * 2;
                let [ox, oy, ow, oh] = st.output_rect;
                let mx = (ox + ow - mw).max(edge);
                let my = (oy + oh + p(2.0)).min(h - edge - mh).max(edge);
                menu.rect = [mx, my, mw, mh];
                menu.rows = (0..fit)
                    .map(|i| {
                        let y = my + frame + i as i32 * item_h;
                        ([mx + frame, y, mw - frame * 2, item_h], menu.scroll + i)
                    })
                    .collect();
                self.menu = Some(menu);
            }
        }
    }

    /// Where an app plays: its remembered output while that exists, the output it was moved to by
    /// hand, else the default one.
    fn output_label(&self, st: &AudioAppStream) -> String {
        let by_route = self.sinks.iter().find(|s| st.route.as_ref() == Some(&s.name));
        let by_hand = self.sinks.iter().find(|s| st.sink == Some(s.index) && !s.is_default);
        by_route
            .or(by_hand)
            .map_or_else(|| i18n::tr("Default").to_string(), |s| s.desc.clone())
    }

    /// Where a recording stream listens: its source, or "Default".
    fn source_label(&self, st: &AudioAppStream) -> String {
        self.sources
            .iter()
            .find(|s| st.sink == Some(s.index) && !s.is_default)
            .map_or_else(|| i18n::tr("Default").to_string(), |s| s.desc.clone())
    }

    /// Name line (with the device selector), icon, slider and percent of every visible row of
    /// the app list or the recording list, plus its scrollbar.
    #[allow(clippy::too_many_arguments)]
    fn draw_rows(
        &self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        scale: f32,
        ink: &MixerInk,
        tok: Option<&ModernTokens>,
        slider: &SliderInk,
        kind: MenuKind,
        pct_x: i32,
        pct_w: i32,
        glass_bg: Option<&PopupGlassCache>,
    ) {
        let p = |l: f32| (l * scale).round() as i32;
        let (list, scroll, bar, shown_max) = match kind {
            MenuKind::App => (&self.streams, self.app_scroll, self.app_bar_rect, MAX_APP_ROWS),
            MenuKind::Rec => (&self.recs, self.rec_scroll, self.rec_bar_rect, MAX_REC_ROWS),
        };
        for (i, st) in list.iter().enumerate() {
            if st.row_rect[2] <= 0 {
                continue;
            }
            let [rx, ry, _, _] = st.row_rect;
            draw_text_centered_v(
                surf,
                engine,
                rx,
                ry,
                p(16.0),
                st.output_rect[0] - p(6.0),
                &st.name,
                10.5,
                scale,
                FontRole::UiRegular,
                ink.text,
            );
            let (out_hover, mute_hover) = match kind {
                MenuKind::App => (VolumeHover::Output(i), VolumeHover::StreamMute(i)),
                MenuKind::Rec => (VolumeHover::RecOutput(i), VolumeHover::RecMute(i)),
            };
            let open = self.menu.as_ref().is_some_and(|m| m.kind == kind && m.stream == i);
            let label = match kind {
                MenuKind::App => self.output_label(st),
                MenuKind::Rec => self.source_label(st),
            };
            draw_output_selector(surf, engine, st.output_rect, &label, scale, ink, open || self.hover == out_hover);

            let [mx, my, mw, mh] = st.mute_rect;
            if self.hover == mute_hover {
                if let Some(t) = tok {
                    let mr = ModernTokens::radius_px(t.r_tile, mw, mh, scale);
                    draw_modern_pill_ex(
                        surf,
                        mx,
                        my,
                        mw,
                        mh,
                        mr,
                        p(1.0).max(1),
                        ink.hover,
                        if t.is_light { (255, 255, 255, 190) } else { (255, 255, 255, 38) },
                        None,
                        None,
                        glass_bg,
                    );
                } else {
                    surf.fill_rect(mx, my, mw, mh, ink.hover);
                }
            }
            if let Some(ic) = &st.icon {
                let ix = mx + (mw - ic.w as i32) / 2;
                let iy = my + (mh - ic.h as i32) / 2;
                blit_straight_rgba_alpha(surf, ix, iy, ic, if st.muted { 0.35 } else { 1.0 });
                if st.muted {
                    crate::glyphs::draw_mute_slash(surf, ix, iy, ic.w as i32, ink.danger, ink.bg);
                }
            } else if kind == MenuKind::Rec {
                let col = if st.muted { ink.danger } else { ink.text };
                crate::glyphs::draw_mic_glyph(surf, mx + mw / 2, my + mh / 2, p(16.0), col, st.muted, ink.danger, ink.bg);
            } else {
                crate::glyphs::draw_speaker_glyph(
                    surf,
                    mx + mw / 2,
                    my + mh / 2,
                    p(16.0),
                    (crate::glyphs::glyph_height(scale) * 4) / 5,
                    st.level,
                    st.muted,
                    if st.muted { ink.danger } else { ink.text },
                );
            }
            let lvl = if st.muted { 0 } else { st.level as u16 };
            if let Some(t) = tok {
                draw_modern_boost_slider(
                    surf,
                    st.track_rect,
                    lvl,
                    self.boost_max,
                    scale,
                    t,
                    slider.danger,
                    slider.disabled,
                    st.adjustable,
                    true,
                    glass_bg,
                );
            } else {
                draw_sharp_slider(surf, st.track_rect, lvl, self.boost_max, scale, slider, st.adjustable);
            }
            let [_, sy, _, sh] = st.track_rect;
            draw_text_centered_hv(
                surf,
                engine,
                pct_x,
                sy,
                pct_w,
                sh,
                &if st.muted { "0".to_string() } else { st.level.to_string() },
                11.5,
                scale,
                FontRole::UiRegular,
                ink.text,
            );
        }
        draw_scrollbar(surf, bar, scroll, shown_max, list.len(), ink);
    }

    /// The control the keyboard focus is on.
    fn focus_rect(&self) -> Option<[i32; 4]> {
        let row = |list: &[AudioAppStream], i: usize, f: fn(&AudioAppStream) -> [i32; 4]| {
            list.get(i).map(f).filter(|r| r[2] > 0)
        };
        match self.focus? {
            Focus::AppOutput(i) => row(&self.streams, i, |s| s.output_rect),
            Focus::AppMute(i) => row(&self.streams, i, |s| s.mute_rect),
            Focus::AppSlider(i) => row(&self.streams, i, |s| s.track_rect),
            Focus::RecOutput(i) => row(&self.recs, i, |s| s.output_rect),
            Focus::RecMute(i) => row(&self.recs, i, |s| s.mute_rect),
            Focus::RecSlider(i) => row(&self.recs, i, |s| s.track_rect),
            Focus::InHeader => Some(self.in_header_rect),
            Focus::MicMute => Some(self.mic_mute_rect),
            Focus::MicSlider => Some(self.mic_track_rect),
            Focus::Noise => Some(self.noise_rect),
            Focus::Mixer => Some(self.mixer_rect),
            Focus::OutHeader => Some(self.header_rect),
            Focus::MasterMute => Some(self.mute_rect),
            Focus::Master => Some(self.track_rect),
        }
        .filter(|r| r[2] > 0)
    }

    /// Focus outline, boost warning: drawn last.
    fn draw_overlays(&self, surf: &mut ShmSurface, engine: &mut Option<TextEngine>, scale: f32, ink: &MixerInk) {
        if let Some(r) = self.focus_rect() {
            let b = snap::snap_border(1.0, scale);
            if ink.modern {
                let rad = ModernTokens::radius_px(8, r[2] + 2 * b, r[3] + 2 * b, scale);
                stroke_rounded_rect(surf, r[0] - b, r[1] - b, r[2] + 2 * b, r[3] + 2 * b, rad, b, ink.accent);
            } else {
                surf.stroke_rect(r[0] - b, r[1] - b, r[2] + 2 * b, r[3] + 2 * b, b, ink.accent);
            }
        }
        if self.boost_warned {
            let r = self.mixer_rect;
            if ink.modern {
                let rad = ModernTokens::radius_px(99, r[2], r[3], scale);
                fill_rounded_rect(surf, r[0], r[1], r[2], r[3], rad, ink.bg);
            } else {
                surf.fill_rect(r[0], r[1], r[2], r[3], ink.bg);
            }
            draw_text_centered_hv(
                surf,
                engine,
                r[0],
                r[1],
                r[2],
                r[3],
                tl("Volume above 100% can distort sound", "Гучність понад 100% може спотворювати звук"),
                10.0,
                scale,
                FontRole::UiBold,
                ink.danger,
            );
        }
    }

    /// `v` / `^` at the right of the output header while there is more than one output.
    fn draw_header_chevron(&self, surf: &mut ShmSurface, scale: f32, col: Rgb) {
        if self.sinks.len() < 2 {
            return;
        }
        let p = |l: f32| (l * scale).round() as i32;
        let [x, y, w, h] = self.header_rect;
        let edge = if self.outputs_open { BarEdge::Bottom } else { BarEdge::Top };
        crate::glyphs::draw_chevron_glyph(surf, x + w - p(16.0), y + h / 2, scale * 0.8, edge, col);
    }

    /// Open output list under the header: one row per output, the default one marked.
    fn draw_output_list(
        &self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        scale: f32,
        ink: &MixerInk,
        glass_bg: Option<&PopupGlassCache>,
    ) {
        let (Some(&(first, _)), Some(&(last, _))) = (self.out_rows.first(), self.out_rows.last()) else {
            return;
        };
        let p = |l: f32| (l * scale).round() as i32;
        let bdr = p(1.0).max(1);
        let (x, y, w) = (first[0], first[1], first[2]);
        let h = last[1] + last[3] - y;
        if ink.modern {
            let cr = ModernTokens::radius_px(8, w, h, scale);
            draw_modern_pill_ex(
                surf,
                x,
                y,
                w,
                h,
                cr,
                bdr,
                ink.bg,
                if ink.light { (255, 255, 255, 165) } else { (24, 24, 28, 175) },
                Some(ink.border),
                Some(if ink.light { (0, 0, 0, 42) } else { (255, 255, 255, 44) }),
                glass_bg,
            );
        } else {
            surf.fill_rect(x, y, w, h, ink.bg);
            surf.stroke_rect(x, y, w, h, bdr, ink.border);
        }
        for &(r, i) in &self.out_rows {
            let Some(sink) = self.sinks.get(i) else { continue };
            if self.hover == VolumeHover::OutRow(i) {
                let (ix, iy, iw, ih) = (r[0] + p(3.0), r[1] + p(2.0), r[2] - p(6.0), r[3] - p(4.0));
                if ink.modern {
                    let hr = ModernTokens::radius_px(6, iw, ih, scale);
                    draw_modern_pill_ex(
                        surf,
                        ix,
                        iy,
                        iw,
                        ih,
                        hr,
                        bdr,
                        ink.hover,
                        if ink.light { (255, 255, 255, 200) } else { (255, 255, 255, 38) },
                        None,
                        None,
                        glass_bg,
                    );
                } else {
                    surf.fill_rect(ix, iy, iw, ih, ink.hover);
                }
            }
            if sink.is_default {
                let bw = p(3.0).max(2);
                let bh = (r[3] - p(14.0)).max(p(8.0));
                if ink.modern {
                    fill_rounded_rect(surf, r[0] + p(7.0), r[1] + (r[3] - bh) / 2, bw, bh, bw / 2, ink.accent);
                } else {
                    surf.fill_rect(r[0] + p(7.0), r[1] + (r[3] - bh) / 2, bw, bh, ink.accent);
                }
            }
            draw_text_centered_v(
                surf,
                engine,
                r[0] + p(18.0),
                r[1],
                r[3],
                r[0] + r[2] - p(10.0),
                &sink.desc,
                11.0,
                scale,
                if sink.is_default { FontRole::UiBold } else { FontRole::UiRegular },
                ink.text,
            );
        }
    }

    /// Input card: device header (tag, name, list chevron, Live / Muted badge), the open device
    /// list, the microphone slider with its mute glyph, and the noise filter row.
    #[allow(clippy::too_many_arguments)]
    fn draw_mic_row(
        &self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        scale: f32,
        ink: &MixerInk,
        tok: Option<&ModernTokens>,
        slider: &SliderInk,
        pct_w: i32,
        glass_bg: Option<&PopupGlassCache>,
    ) {
        let Some(mic) = self.mic else { return };
        let p = |l: f32| (l * scale).round() as i32;
        let bdr = snap::snap_border(1.0, scale);
        let r = self.mic_rect;
        let down = self.hover == VolumeHover::Mic && self.pressed == Some(VolumeHover::Mic);
        let light = tok.map_or_else(
            || theme::contrast_ink(ink.bg) != (255, 255, 255),
            |t| t.is_light,
        );
        let row_bg = if let Some(t) = tok {
            mix_rgb(t.canvas, t.card2, 0.72)
        } else {
            crate::palette::blend_over(ink.bg, (0, 0, 0), if light { 0.04 } else { 0.16 })
        };
        let row_edge = if mic.muted { mix_rgb(ink.border, ink.danger, 0.65) } else { ink.border };
        if let Some(t) = tok {
            draw_modern_section_card_ex(
                surf,
                r[0],
                r[1],
                r[2],
                r[3],
                t.r_card,
                scale,
                t,
                glass_bg,
                false,
                mic.muted.then_some(row_edge),
            );
        } else {
            surf.fill_rect(r[0], r[1], r[2], r[3], row_bg);
            surf.stroke_rect(r[0], r[1], r[2], r[3], bdr, row_edge);
        }

        // Header: Input tag, device, chevron.
        let hdr = self.in_header_rect;
        let badge = self.mic_badge_rect;
        if self.hover == VolumeHover::InHeader && self.sources.len() > 1 {
            if let Some(t) = tok {
                let hw = badge[0] - hdr[0] - p(2.0);
                let hr = ModernTokens::radius_px(t.r_tile, hw, hdr[3], scale);
                draw_modern_pill_ex(
                    surf,
                    hdr[0],
                    hdr[1],
                    hw,
                    hdr[3],
                    hr,
                    bdr,
                    ink.hover,
                    if t.is_light { (255, 255, 255, 190) } else { (255, 255, 255, 36) },
                    None,
                    None,
                    glass_bg,
                );
            } else {
                surf.fill_rect(hdr[0], hdr[1], badge[0] - hdr[0] - p(2.0), hdr[3], ink.hover);
            }
        }
        let tag = [
            mix_rgb(row_bg, ink.accent, 0.16),
            mix_rgb(ink.border, ink.accent, 0.5),
            ink.accent,
        ];
        let lx = draw_tag_badge(surf, engine, hdr, scale, ink.modern, tl("Input", "Ввід"), tag, glass_bg);
        let multi = self.sources.len() > 1;
        let right = badge[0] - p(if multi { 22.0 } else { 6.0 });
        let dev = self
            .sources
            .iter()
            .find(|s| s.is_default)
            .map_or_else(|| i18n::tr("Microphone").to_string(), |s| s.desc.clone());
        draw_text_centered_v(surf, engine, lx, hdr[1], hdr[3], right, &dev, 10.5, scale, FontRole::UiBold, ink.text);
        if multi {
            let edge = if self.inputs_open { BarEdge::Bottom } else { BarEdge::Top };
            crate::glyphs::draw_chevron_glyph(surf, badge[0] - p(12.0), hdr[1] + hdr[3] / 2, scale * 0.8, edge, ink.dim);
        }

        // Live / Muted pill badge.
        let mut st = mic_badge_style(mic.muted, light, tok);
        if down {
            st.bg = mix_rgb(st.bg, (0, 0, 0), 0.16);
        }
        if let Some(t) = tok {
            let pr = ModernTokens::radius_px(t.r_pill, badge[2], badge[3], scale);
            draw_modern_pill_ex(
                surf,
                badge[0],
                badge[1],
                badge[2],
                badge[3],
                pr,
                bdr,
                st.bg,
                (st.bg.0, st.bg.1, st.bg.2, if light { 210 } else { 185 }),
                Some(st.border),
                Some((st.border.0, st.border.1, st.border.2, 220)),
                glass_bg,
            );
        } else {
            surf.fill_rect(badge[0], badge[1], badge[2], badge[3], st.bg);
            surf.stroke_rect(badge[0], badge[1], badge[2], badge[3], bdr, st.border);
        }
        let dot_d = p(6.0).max(5);
        let dot_x = badge[0] + p(9.0);
        let dot_y = badge[1] + (badge[3] - dot_d) / 2;
        if ink.modern {
            fill_rounded_rect(surf, dot_x, dot_y, dot_d, dot_d, dot_d / 2, st.dot);
        } else {
            surf.fill_rect(dot_x, dot_y, dot_d, dot_d, st.dot);
        }
        let text_x = dot_x + dot_d + p(4.0);
        let text_w = (badge[0] + badge[2] - p(6.0) - text_x).max(8);
        let [muted_txt, live_txt] = mic_badge_labels(i18n::current_locale());
        let badge_txt = if mic.muted { muted_txt } else { live_txt };
        draw_text_centered_hv(surf, engine, text_x, badge[1], text_w, badge[3], badge_txt, 10.0, scale, FontRole::UiBold, st.fg);

        // Open device list.
        if let (Some(&(first, _)), Some(&(last, _))) = (self.in_rows.first(), self.in_rows.last()) {
            let (x, y, w) = (first[0], first[1], first[2]);
            let h = last[1] + last[3] - y;
            if ink.modern {
                let cr = ModernTokens::radius_px(8, w, h, scale);
                draw_modern_pill_ex(
                    surf,
                    x,
                    y,
                    w,
                    h,
                    cr,
                    bdr,
                    ink.bg,
                    if light { (255, 255, 255, 165) } else { (24, 24, 28, 175) },
                    Some(ink.border),
                    Some(if light { (0, 0, 0, 42) } else { (255, 255, 255, 44) }),
                    glass_bg,
                );
            } else {
                surf.fill_rect(x, y, w, h, ink.bg);
                surf.stroke_rect(x, y, w, h, bdr, ink.border);
            }
            for &(rr, i) in &self.in_rows {
                let Some(src) = self.sources.get(i) else { continue };
                if self.hover == VolumeHover::InRow(i) {
                    let (ix, iy, iw, ih) = (rr[0] + p(3.0), rr[1] + p(2.0), rr[2] - p(6.0), rr[3] - p(4.0));
                    if ink.modern {
                        let hr = ModernTokens::radius_px(6, iw, ih, scale);
                        draw_modern_pill_ex(
                            surf,
                            ix,
                            iy,
                            iw,
                            ih,
                            hr,
                            bdr,
                            ink.hover,
                            if light { (255, 255, 255, 200) } else { (255, 255, 255, 38) },
                            None,
                            None,
                            glass_bg,
                        );
                    } else {
                        surf.fill_rect(ix, iy, iw, ih, ink.hover);
                    }
                }
                if src.is_default {
                    let bw = p(3.0).max(2);
                    let bh = (rr[3] - p(14.0)).max(p(8.0));
                    if ink.modern {
                        fill_rounded_rect(surf, rr[0] + p(7.0), rr[1] + (rr[3] - bh) / 2, bw, bh, bw / 2, ink.accent);
                    } else {
                        surf.fill_rect(rr[0] + p(7.0), rr[1] + (rr[3] - bh) / 2, bw, bh, ink.accent);
                    }
                }
                draw_text_centered_v(
                    surf,
                    engine,
                    rr[0] + p(18.0),
                    rr[1],
                    rr[3],
                    rr[0] + rr[2] - p(10.0),
                    &src.desc,
                    11.0,
                    scale,
                    if src.is_default { FontRole::UiBold } else { FontRole::UiRegular },
                    ink.text,
                );
            }
        }

        // Microphone slider: the glyph mutes.
        let mm = self.mic_mute_rect;
        if self.hover == VolumeHover::MicMute {
            if let Some(t) = tok {
                let mr = ModernTokens::radius_px(t.r_tile, mm[2], mm[3], scale);
                draw_modern_pill_ex(
                    surf,
                    mm[0],
                    mm[1],
                    mm[2],
                    mm[3],
                    mr,
                    bdr,
                    ink.hover,
                    if light { (255, 255, 255, 190) } else { (255, 255, 255, 38) },
                    None,
                    None,
                    glass_bg,
                );
            } else {
                surf.fill_rect(mm[0], mm[1], mm[2], mm[3], ink.hover);
            }
        }
        let ic = if mic.muted { ink.danger } else { ink.text };
        crate::glyphs::draw_mic_glyph(surf, mm[0] + mm[2] / 2, mm[1] + mm[3] / 2, p(18.0), ic, mic.muted, ink.danger, row_bg);
        let lvl = if mic.muted { 0 } else { mic.level };
        if let Some(t) = tok {
            draw_modern_boost_slider(
                surf,
                self.mic_track_rect,
                lvl,
                self.boost_max,
                scale,
                t,
                slider.danger,
                slider.disabled,
                true,
                true,
                glass_bg,
            );
        } else {
            draw_sharp_slider(surf, self.mic_track_rect, lvl, self.boost_max, scale, slider, true);
        }
        let t = self.mic_track_rect;
        draw_text_centered_hv(
            surf,
            engine,
            hdr[0] + hdr[2] - pct_w,
            t[1],
            pct_w,
            t[3],
            &if mic.muted { "0".to_string() } else { mic.level.to_string() },
            11.5,
            scale,
            FontRole::UiRegular,
            ink.text,
        );

        // Noise filter row.
        if let Some(nf) = self.noise {
            let nr = self.noise_rect;
            if self.hover == VolumeHover::Noise && nf.installed {
                if let Some(tm) = tok {
                    let rr = ModernTokens::radius_px(tm.r_tile, nr[2], nr[3], scale);
                    draw_modern_pill_ex(
                        surf,
                        nr[0],
                        nr[1],
                        nr[2],
                        nr[3],
                        rr,
                        bdr,
                        ink.hover,
                        if light { (255, 255, 255, 190) } else { (255, 255, 255, 38) },
                        None,
                        None,
                        glass_bg,
                    );
                } else {
                    surf.fill_rect(nr[0], nr[1], nr[2], nr[3], ink.hover);
                }
            }
            let state = if !nf.installed {
                tl("Not installed", "Не встановлено")
            } else if nf.on {
                i18n::tr("On")
            } else {
                i18n::tr("Off")
            };
            let sw = engine
                .as_mut()
                .map_or(p(40.0), |e| e.measure_width(state, 10.0, scale, FontRole::UiBold) + p(12.0));
            let box_d = p(12.0).max(8);
            let by = nr[1] + (nr[3] - box_d) / 2;
            let col = if nf.installed { ink.text } else { ink.dim };
            if ink.modern {
                let cr = p(3.0).max(2);
                stroke_rounded_rect(surf, nr[0] + p(6.0), by, box_d, box_d, cr, bdr, col);
                if nf.on && nf.installed {
                    let inset = (bdr * 2).max(2);
                    let id = (box_d - inset * 2).max(2);
                    fill_rounded_rect(surf, nr[0] + p(6.0) + inset, by + inset, id, id, (cr - 1).max(1), ink.accent);
                }
            } else {
                surf.stroke_rect(nr[0] + p(6.0), by, box_d, box_d, bdr, col);
                if nf.on && nf.installed {
                    let inset = (bdr * 2).max(2);
                    surf.fill_rect(nr[0] + p(6.0) + inset, by + inset, box_d - inset * 2, box_d - inset * 2, ink.accent);
                }
            }
            draw_text_centered_v(
                surf,
                engine,
                nr[0] + p(6.0) + box_d + p(8.0),
                nr[1],
                nr[3],
                nr[0] + nr[2] - sw,
                nf.label(),
                10.5,
                scale,
                FontRole::UiRegular,
                col,
            );
            draw_text_centered_hv(
                surf,
                engine,
                nr[0] + nr[2] - sw,
                nr[1],
                sw,
                nr[3],
                state,
                10.0,
                scale,
                FontRole::UiBold,
                if nf.on && nf.installed { ink.accent } else { ink.dim },
            );
        }
    }

    fn draw_output_menu(
        &self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        scale: f32,
        ink: &MixerInk,
        glass_bg: Option<&PopupGlassCache>,
    ) {
        let Some(menu) = &self.menu else { return };
        let (st, devices) = match menu.kind {
            MenuKind::App => (self.streams.get(menu.stream), &self.sinks),
            MenuKind::Rec => (self.recs.get(menu.stream), &self.sources),
        };
        let Some(st) = st else { return };
        let p = |l: f32| (l * scale).round() as i32;
        let bdr = snap::snap_border(1.0, scale);
        let [x, y, w, h] = menu.rect;
        if ink.modern {
            let cr = ModernTokens::radius_px(8, w, h, scale);
            draw_modern_pill_ex(
                surf,
                x,
                y,
                w,
                h,
                cr,
                bdr,
                ink.bg,
                if ink.light { (248, 249, 252, 232) } else { (26, 28, 34, 235) },
                Some(ink.border),
                Some(if ink.light { (0, 0, 0, 52) } else { (255, 255, 255, 58) }),
                glass_bg,
            );
        } else {
            surf.fill_rect(x, y, w, h, ink.bg);
        }
        let current = match menu.kind {
            MenuKind::App => self.sinks.iter().position(|s| st.route.as_ref() == Some(&s.name)),
            MenuKind::Rec => self.sources.iter().position(|s| st.sink == Some(s.index) && !s.is_default),
        }
        .map_or(0, |i| i + 1);
        for &(r, opt) in &menu.rows {
            if self.hover == VolumeHover::Option(opt) {
                if ink.modern {
                    let hr = ModernTokens::radius_px(6, r[2] - p(4.0), r[3] - p(2.0), scale);
                    fill_rounded_rect(surf, r[0] + p(2.0), r[1] + p(1.0), r[2] - p(4.0), r[3] - p(2.0), hr, ink.hover);
                } else {
                    surf.fill_rect(r[0], r[1], r[2], r[3], ink.hover);
                }
            }
            if opt == current {
                let bw = p(3.0).max(2);
                if ink.modern {
                    fill_rounded_rect(surf, r[0] + p(3.0), r[1] + p(5.0), bw, r[3] - p(10.0), bw / 2, ink.accent);
                } else {
                    surf.fill_rect(r[0], r[1] + p(5.0), bw, r[3] - p(10.0), ink.accent);
                }
            }
            let label = match opt.checked_sub(1).and_then(|i| devices.get(i)) {
                Some(s) => s.desc.as_str(),
                None => i18n::tr("Default"),
            };
            draw_text_centered_v(
                surf,
                engine,
                r[0] + p(10.0),
                r[1],
                r[3],
                r[0] + r[2] - p(8.0),
                label,
                11.0,
                scale,
                if opt == current { FontRole::UiBold } else { FontRole::UiRegular },
                ink.text,
            );
        }
        if !ink.modern {
            surf.stroke_rect(x, y, w, h, bdr, ink.border);
        }
    }

    /// Lay out and draw the whole flyout at `self.rect`'s size; returns the corner radius.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        level: u8,
        muted: bool,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) -> i32 {
        self.draw_with_glass(surf, engine, level, muted, scale, mode, flyout_bg, accent, ui_style, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_with_glass(
        &mut self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        level: u8,
        muted: bool,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
        glass_bg: Option<&PopupGlassCache>,
    ) -> i32 {
        let [_, _, w, h] = self.rect;
        if let Some(e) = engine.as_mut() {
            self.mic_badge_w = mic_badge_logical_w(e, scale, mic_badge_labels(i18n::current_locale()));
        }
        self.layout(w, h, scale, ui_style);
        let sink_lbl = self.active_sink_label();
        let multi_sink = self.sinks.len() > 1;
        let p = |l: f32| (l * scale).round() as i32;
        let bdr = p(1.0).max(1);
        let pad = p(14.0);
        let pct_w = p(38.0);
        let gh = crate::glyphs::glyph_height(scale);

        if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            let shape_r =
                draw_modern_flyout_frame_ex(surf, w, h, scale, &tok, flyout_bg, None, bdr, None, glass_bg);

            // Horizontal divider separating top controls / Audio Center from the Output card
            if glass_bg.is_some() {
                let lc = if tok.is_light { (0, 0, 0, 32) } else { (255, 255, 255, 36) };
                glass::blend_rounded_rect_rgba(surf, pad, self.output_sep_y, w - pad * 2, bdr, 0, lc);
            } else {
                surf.fill_rect(pad, self.output_sep_y, w - pad * 2, bdr, tok.border);
            }

            // Grouped Output card enclosing the Output device header + open list + master slider
            let oc = self.output_card_rect;
            draw_modern_section_card_ex(surf, oc[0], oc[1], oc[2], oc[3], tok.r_card, scale, &tok, glass_bg, false, None);

            let hdr_r = self.header_rect;
            let hdr_hot = self.hover == VolumeHover::Header;
            if hdr_hot {
                let hr = ModernTokens::radius_px(tok.r_tile, hdr_r[2], hdr_r[3], scale);
                draw_modern_pill_ex(
                    surf,
                    hdr_r[0],
                    hdr_r[1],
                    hdr_r[2],
                    hdr_r[3],
                    hr,
                    bdr,
                    tok.hover,
                    if tok.is_light { (255, 255, 255, 190) } else { (255, 255, 255, 36) },
                    Some(tok.accent),
                    Some((tok.accent.0, tok.accent.1, tok.accent.2, 220)),
                    glass_bg,
                );
            }
            let accent_ink = glass_accent_ink(&tok, glass_bg);
            let badge_border = mix_rgb(tok.border, accent_ink, 0.45);
            let lbl_x = draw_tag_badge(
                surf,
                engine,
                hdr_r,
                scale,
                true,
                i18n::tr("Output"),
                [tok.accent_soft, badge_border, accent_ink],
                glass_bg,
            );
            draw_text_centered_v(
                surf,
                engine,
                lbl_x,
                hdr_r[1],
                hdr_r[3],
                hdr_r[0] + hdr_r[2] - p(if multi_sink { 30.0 } else { 8.0 }),
                &sink_lbl,
                11.5,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            self.draw_header_chevron(surf, scale, if hdr_hot { tok.text } else { tok.muted });

            // Master slider row inside the Output card: rounded mute button, G2 slider, percentage
            let mute_r = self.mute_rect;
            let mute_hot = self.hover == VolumeHover::Mute;
            if mute_hot || muted {
                let mbg = if mute_hot { tok.hover } else { tok.card };
                let mbd = if muted { tok.danger } else { tok.border };
                let mr = ModernTokens::radius_px(tok.r_tile, mute_r[2], mute_r[3], scale);
                let gfill = if muted {
                    (tok.danger.0, tok.danger.1, tok.danger.2, 52)
                } else if tok.is_light {
                    (255, 255, 255, 190)
                } else {
                    (255, 255, 255, 36)
                };
                draw_modern_pill_ex(
                    surf,
                    mute_r[0],
                    mute_r[1],
                    mute_r[2],
                    mute_r[3],
                    mr,
                    bdr,
                    mbg,
                    gfill,
                    Some(mbd),
                    Some((mbd.0, mbd.1, mbd.2, 210)),
                    glass_bg,
                );
            }
            crate::glyphs::draw_speaker_glyph(
                surf,
                mute_r[0] + mute_r[2] / 2,
                mute_r[1] + mute_r[3] / 2,
                p(20.0),
                gh,
                level,
                muted,
                if muted { tok.danger } else { tok.text },
            );

            let [_, row_y, _, row_h] = self.track_rect;
            let slider = SliderInk {
                rail: mix_rgb(tok.card2, tok.border_strong, 0.7),
                fill: tok.accent,
                danger: tok.danger,
                edge: tok.card,
                disabled: tok.muted,
            };
            let eff_lvl = if muted { 0 } else { level as u16 };
            draw_modern_boost_slider(
                surf,
                self.track_rect,
                eff_lvl,
                self.boost_max,
                scale,
                &tok,
                slider.danger,
                slider.disabled,
                true,
                false,
                glass_bg,
            );

            let pct_str = if muted { "0%".to_string() } else { format!("{level}") };
            draw_text_centered_hv(
                surf,
                engine,
                w - pad - p(8.0) - pct_w,
                row_y,
                pct_w,
                row_h,
                &pct_str,
                13.0,
                scale,
                FontRole::UiBold,
                tok.text,
            );

            // Per-app mixer section card at the top, separator under it
            let ink = MixerInk {
                modern: true,
                light: tok.is_light,
                bg: tok.card2,
                border: tok.border_strong,
                hover: tok.hover,
                text: tok.text,
                dim: tok.muted,
                accent: tok.accent,
                danger: tok.danger,
                glass_bg,
            };
            let in_r = w - pad - p(10.0);
            for (kind, count, label, top) in [
                (MenuKind::App, self.streams.len().min(MAX_APP_ROWS), i18n::tr("Apps"), 0),
                (MenuKind::Rec, self.recs.len().min(MAX_REC_ROWS), tl("Recording", "Запис"), self.rec_label_y - p(16.0)),
            ] {
                if count == 0 {
                    continue;
                }
                let card_h = p(26.0) + count as i32 * p(48.0) + p(6.0);
                draw_modern_section_card_ex(surf, pad, top + p(10.0), w - pad * 2, card_h, tok.r_card, scale, &tok, glass_bg, false, None);
                draw_text_centered_v(
                    surf,
                    engine,
                    pad + p(10.0),
                    top + p(16.0),
                    p(16.0),
                    in_r,
                    label,
                    10.0,
                    scale,
                    FontRole::UiBold,
                    tok.muted,
                );
                self.draw_rows(surf, engine, scale, &ink, Some(&tok), &slider, kind, in_r - pct_w, pct_w, glass_bg);
            }
            if !self.streams.is_empty() {
                if glass_bg.is_some() {
                    let lc = if tok.is_light { (0, 0, 0, 32) } else { (255, 255, 255, 36) };
                    glass::blend_rounded_rect_rgba(surf, pad, self.sep_y, w - pad * 2, bdr, 0, lc);
                } else {
                    surf.fill_rect(pad, self.sep_y, w - pad * 2, bdr, tok.border);
                }
            }
            if !self.recs.is_empty() {
                if glass_bg.is_some() {
                    let lc = if tok.is_light { (0, 0, 0, 32) } else { (255, 255, 255, 36) };
                    glass::blend_rounded_rect_rgba(surf, pad, self.rec_sep_y, w - pad * 2, bdr, 0, lc);
                } else {
                    surf.fill_rect(pad, self.rec_sep_y, w - pad * 2, bdr, tok.border);
                }
            }
            self.draw_output_list(surf, engine, scale, &ink, glass_bg);
            self.draw_mic_row(surf, engine, scale, &ink, Some(&tok), &slider, pct_w, glass_bg);

            // Connected Bluetooth / controller peripheral batteries strip (under the output switcher)
            if self.dev_bat_rect[3] > 0 && !self.device_batteries.is_empty() {
                let br = self.dev_bat_rect;
                draw_modern_section_card_ex(surf, br[0], br[1], br[2], br[3], tok.r_tile, scale, &tok, glass_bg, false, None);
                let line_h = p(18.0);
                let mut ly = br[1] + p(3.0);
                for dev in self.device_batteries.iter().take(3) {
                    let line = dev.display_line();
                    draw_text_centered_v(
                        surf,
                        engine,
                        br[0] + p(10.0),
                        ly,
                        line_h,
                        br[0] + br[2] - p(10.0),
                        &line,
                        10.0,
                        scale,
                        FontRole::UiRegular,
                        tok.muted,
                    );
                    ly += line_h;
                }
            }

            // Compact Bluetooth A2DP Stereo Lock toggle row (when BT sink is present)
            if self.bt_lock_rect[3] > 0 {
                let tr = self.bt_lock_rect;
                let tr_hot = self.hover == VolumeHover::BtStereoLock;
                let edge = if tr_hot || self.bt_stereo_lock { Some(tok.accent) } else { None };
                draw_modern_section_card_ex(surf, tr[0], tr[1], tr[2], tr[3], tok.r_tile, scale, &tok, glass_bg, tr_hot, edge);
                let pill_w = p(36.0);
                let pill_h = p(18.0);
                let pill_x = tr[0] + tr[2] - p(8.0) - pill_w;
                let pill_y = tr[1] + (tr[3] - pill_h) / 2;
                let pill_r = pill_h / 2;
                let pill_bg = if self.bt_stereo_lock {
                    tok.accent
                } else {
                    mix_rgb(tok.card2, tok.border_strong, 0.7)
                };
                fill_rounded_rect(surf, pill_x, pill_y, pill_w, pill_h, pill_r, pill_bg);
                let knob = (pill_h - p(4.0)).max(6);
                let knob_x = if self.bt_stereo_lock {
                    pill_x + pill_w - knob - p(2.0)
                } else {
                    pill_x + p(2.0)
                };
                fill_rounded_rect(surf, knob_x, pill_y + (pill_h - knob) / 2, knob, knob, knob / 2, (255, 255, 255));
                draw_text_centered_v(
                    surf,
                    engine,
                    tr[0] + p(10.0),
                    tr[1],
                    tr[3],
                    pill_x - p(6.0),
                    i18n::tr("Keep BT Stereo (A2DP)"),
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    tok.text,
                );
            }

            // "Audio Center / Open Sound settings" pill between the output block and mic + master
            let mix_r = self.mixer_rect;
            let mix_hot = self.hover == VolumeHover::Mixer;
            let mr = ModernTokens::radius_px(tok.r_pill, mix_r[2], mix_r[3], scale);
            draw_modern_pill_ex(
                surf,
                mix_r[0],
                mix_r[1],
                mix_r[2],
                mix_r[3],
                mr,
                bdr,
                if mix_hot { tok.hover } else { tok.card2 },
                if tok.is_light {
                    if mix_hot { (255, 255, 255, 200) } else { (255, 255, 255, 138) }
                } else if mix_hot {
                    (255, 255, 255, 40)
                } else {
                    (255, 255, 255, 20)
                },
                Some(if mix_hot { tok.accent } else { tok.border }),
                Some(if mix_hot {
                    (tok.accent.0, tok.accent.1, tok.accent.2, 220)
                } else if tok.is_light {
                    (0, 0, 0, 38)
                } else {
                    (255, 255, 255, 42)
                }),
                glass_bg,
            );
            draw_text_centered_hv(
                surf,
                engine,
                mix_r[0],
                mix_r[1],
                mix_r[2],
                mix_r[3],
                i18n::tr("Audio Center / Open Sound settings"),
                11.0,
                scale,
                FontRole::UiRegular,
                glass_accent_ink(&tok, glass_bg),
            );
            self.draw_output_menu(surf, engine, scale, &ink, glass_bg);
            self.draw_overlays(surf, engine, scale, &ink);
            return shape_r;
        }

        // Classic mode
        let pal = popup_colors(mode, flyout_bg, accent);
        surf.clear(pal.bg);
        surf.stroke_rect(0, 0, w, h, bdr, pal.border);

        // Output header row right above the master speaker slider, clearly tagged "Output"
        let hdr_r = self.header_rect;
        if self.hover == VolumeHover::Header && multi_sink {
            surf.fill_rect(hdr_r[0], hdr_r[1], hdr_r[2], hdr_r[3], pal.hover);
        }
        let out_tag_bg = crate::palette::blend_over(pal.bg, pal.accent, 0.16);
        let out_tag_bdr = crate::palette::blend_over(pal.border, pal.accent, 0.50);
        let lbl_x = draw_output_badge(
            surf,
            engine,
            hdr_r,
            scale,
            false,
            out_tag_bg,
            out_tag_bdr,
            pal.accent,
        );
        draw_text_centered_v(
            surf,
            engine,
            lbl_x,
            hdr_r[1],
            hdr_r[3],
            hdr_r[0] + hdr_r[2] - p(if multi_sink { 28.0 } else { 4.0 }),
            &sink_lbl,
            11.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        self.draw_header_chevron(surf, scale, pal.text);

        // Master slider row: Mute button + Slider track + Percentage
        let mute_r = self.mute_rect;
        if self.hover == VolumeHover::Mute {
            surf.fill_rect(mute_r[0], mute_r[1], mute_r[2], mute_r[3], pal.hover);
        }
        crate::glyphs::draw_speaker_glyph(
            surf,
            mute_r[0] + mute_r[2] / 2,
            mute_r[1] + mute_r[3] / 2,
            p(20.0),
            gh,
            level,
            muted,
            pal.text,
        );

        let [_, row_y, _, row_h] = self.track_rect;

        let slider = SliderInk {
            rail: pal.border,
            fill: pal.accent,
            danger: theme::ensure_visible_on_bg((0xe8, 0x11, 0x23), pal.bg, 3.0),
            edge: pal.bg,
            disabled: pal.dim,
        };
        let eff_lvl = if muted { 0 } else { level as u16 };
        draw_sharp_slider(surf, self.track_rect, eff_lvl, self.boost_max, scale, &slider, true);

        let pct_str = if muted { "0%".to_string() } else { format!("{level}") };
        draw_text_centered_hv(
            surf,
            engine,
            w - pad - pct_w,
            row_y,
            pct_w,
            row_h,
            &pct_str,
            13.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );

        // Per-app volume mixer rows at the top, separator under them
        let ink = MixerInk {
            modern: false,
            light: mode == ThemeMode::Light,
            bg: pal.bg,
            border: pal.border,
            hover: pal.hover,
            text: pal.text,
            dim: pal.dim,
            accent: pal.accent,
            danger: theme::ensure_visible_on_bg((0xe8, 0x11, 0x23), pal.bg, 3.0),
            glass_bg: None,
        };
        for (kind, count, label, top) in [
            (MenuKind::App, self.streams.len(), i18n::tr("Apps"), p(6.0)),
            (MenuKind::Rec, self.recs.len(), tl("Recording", "Запис"), self.rec_label_y),
        ] {
            if count == 0 {
                continue;
            }
            draw_text_centered_v(surf, engine, pad, top, p(16.0), w - pad, label, 10.0, scale, FontRole::UiRegular, pal.dim);
            self.draw_rows(surf, engine, scale, &ink, None, &slider, kind, w - pad - pct_w, pct_w, None);
        }
        if !self.streams.is_empty() {
            surf.fill_rect(pad, self.sep_y, w - pad * 2, bdr, pal.border);
        }
        if !self.recs.is_empty() {
            surf.fill_rect(pad, self.rec_sep_y, w - pad * 2, bdr, pal.border);
        }
        self.draw_output_list(surf, engine, scale, &ink, None);
        self.draw_mic_row(surf, engine, scale, &ink, None, &slider, pct_w, None);

        // Connected peripheral batteries strip (Classic)
        if self.dev_bat_rect[3] > 0 && !self.device_batteries.is_empty() {
            let br = self.dev_bat_rect;
            surf.fill_rect(pad, br[1] - p(2.0), w - pad * 2, bdr, pal.border);
            let line_h = p(18.0);
            let mut ly = br[1] + p(2.0);
            for dev in self.device_batteries.iter().take(3) {
                let line = dev.display_line();
                draw_text_centered_v(
                    surf,
                    engine,
                    br[0] + p(2.0),
                    ly,
                    line_h,
                    br[0] + br[2] - p(2.0),
                    &line,
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
                ly += line_h;
            }
        }

        // Compact Bluetooth A2DP Stereo Lock toggle row (Classic)
        if self.bt_lock_rect[3] > 0 {
            let tr = self.bt_lock_rect;
            if self.hover == VolumeHover::BtStereoLock {
                surf.fill_rect(tr[0], tr[1], tr[2], tr[3], pal.hover);
            }
            let badge = if self.bt_stereo_lock {
                i18n::tr("On")
            } else {
                i18n::tr("Off")
            };
            let badge_w = engine
                .as_mut()
                .map_or(p(36.0), |e| (e.measure_width(badge, 10.0, scale, FontRole::UiBold) + p(12.0)).max(p(36.0)));
            let badge_x = tr[0] + tr[2] - badge_w;
            draw_text_centered_v(
                surf,
                engine,
                tr[0] + p(4.0),
                tr[1],
                tr[3],
                badge_x - p(4.0),
                i18n::tr("Keep BT Stereo (A2DP)"),
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            draw_text_centered_hv(
                surf,
                engine,
                badge_x,
                tr[1],
                badge_w,
                tr[3],
                badge,
                10.0,
                scale,
                FontRole::UiBold,
                if self.bt_stereo_lock { pal.accent } else { pal.dim },
            );
        }

        // Sound settings band above the Output divider: hairline above and edge-to-edge divider below.
        let mix_r = self.mixer_rect;
        let foot_y = mix_r[1] - p(3.0);
        surf.fill_rect(bdr, foot_y, w - bdr * 2, bdr, pal.border);
        surf.fill_rect(bdr, self.output_sep_y, w - bdr * 2, bdr, pal.border);
        if self.hover == VolumeHover::Mixer {
            surf.fill_rect(mix_r[0], mix_r[1], mix_r[2], mix_r[3], pal.hover);
        }
        draw_text_centered_v(
            surf,
            engine,
            mix_r[0] + p(4.0),
            mix_r[1],
            mix_r[3],
            mix_r[0] + mix_r[2],
            i18n::tr("Open Sound settings"),
            11.0,
            scale,
            FontRole::UiRegular,
            pal.accent,
        );
        self.draw_output_menu(surf, engine, scale, &ink, None);
        self.draw_overlays(surf, engine, scale, &ink);
        0
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        level: u8,
        muted: bool,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let Some((win, gc)) = self.win else { return };
        let (w, h) = self.compute_size(scale, ui_style);
        let p = |l: f32| (l * scale).round() as i32;
        let (x, y) = anchor_popup_pos_styled(
            self.anchor_root,
            w,
            h,
            self.anchor_edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        self.rect = [x, y, w, h];
        let Some(mut surf) = self.surf.take() else { return };
        let corner_r = if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            ModernTokens::radius_px(tok.r_window, w, h, scale)
        } else {
            0
        };
        let mut shaped_r = self.shaped_radius;
        let card_rect = self.rect;
        let mut host = std::mem::take(&mut self.glass);
        host.present_frame(
            conn,
            win,
            gc,
            depth,
            &mut surf,
            &mut shaped_r,
            card_rect,
            true,
            ui_style,
            corner_r,
            scale,
            mode,
            |s, glass_bg| self.draw_with_glass(s, engine, level, muted, scale, mode, flyout_bg, accent, ui_style, glass_bg),
        );
        self.glass = host;
        self.shaped_radius = shaped_r;
        self.surf = Some(surf);
    }

    /// Slider value under `mx` for the boost range, held at 100 % the first time a drag
    /// crosses it (with the warning shown); the next drag may go past.
    fn guarded_value(&mut self, rect: [i32; 4], mx: i32, current: u16) -> u16 {
        let v = value_in_rect(rect, mx, self.boost_max);
        if self.boost_max <= 100 || v <= 100 || current > 100 || self.boost_free {
            return v.min(self.boost_max.max(100));
        }
        self.boost_warned = true;
        100
    }

    fn set_stream_level(&mut self, i: usize, level: u8) -> bool {
        let Some(st) = self.streams.get_mut(i) else {
            return false;
        };
        if !st.adjustable || (st.level == level && !st.muted) {
            return false;
        }
        st.level = level;
        let unmute = std::mem::replace(&mut st.muted, false);
        let idx = st.index as u32;
        self.actions.push(MixerAction::StreamVolume(idx, level as u16, unmute));
        true
    }

    fn set_rec_level(&mut self, i: usize, level: u8) -> bool {
        let Some(st) = self.recs.get_mut(i) else {
            return false;
        };
        if !st.adjustable || (st.level == level && !st.muted) {
            return false;
        }
        st.level = level;
        let unmute = std::mem::replace(&mut st.muted, false);
        let idx = st.index as u32;
        self.actions.push(MixerAction::RecVolume(idx, level as u16, unmute));
        true
    }

    fn set_mic_level(&mut self, level: u16) -> bool {
        let Some(mic) = self.mic.as_mut() else {
            return false;
        };
        if mic.level == level && !mic.muted {
            return false;
        }
        mic.level = level;
        let unmute = std::mem::replace(&mut mic.muted, false);
        self.actions.push(MixerAction::MicVolume(level, unmute));
        true
    }

    /// Play the app of row `i` on option `opt` (0 = default output, forgets the route) from now on.
    fn choose_output(&mut self, i: usize, opt: usize) {
        let Some(key) = self.streams.get(i).map(|st| st.key.clone()) else {
            return;
        };
        let picked = opt.checked_sub(1).and_then(|n| self.sinks.get(n));
        let name = picked.map(|s| s.name.clone());
        let on_sink = picked
            .or_else(|| self.sinks.iter().find(|s| s.is_default))
            .map(|s| s.index);
        for st in self.streams.iter_mut().filter(|st| st.key == key) {
            st.route = name.clone();
            st.sink = on_sink;
            // A pinned app keeps its output when the default one changes; "Default" follows it.
            self.follow_inputs.retain(|&id| id != st.index);
            if name.is_none() {
                self.follow_inputs.push(st.index);
            }
        }
        self.actions.push(MixerAction::Route { key, sink: name });
    }

    /// Let recording row `i` listen to option `opt` (0 = the default input).
    fn choose_source(&mut self, i: usize, opt: usize) {
        let target = opt
            .checked_sub(1)
            .and_then(|n| self.sources.get(n))
            .or_else(|| self.sources.iter().find(|s| s.is_default))
            .map(|s| (s.index, s.name.clone()));
        let Some((src_idx, name)) = target else { return };
        if let Some(st) = self.recs.get_mut(i) {
            st.sink = Some(src_idx);
            self.actions.push(MixerAction::MoveRec(st.index as u32, name));
        }
    }

    fn hover_at(&self, mx: i32, my: i32) -> VolumeHover {
        let hit = |r: [i32; 4]| in_px_rect(r, mx, my);
        if let Some(menu) = &self.menu {
            if let Some(&(_, opt)) = menu.rows.iter().find(|(r, _)| hit(*r)) {
                return VolumeHover::Option(opt);
            }
            return VolumeHover::None;
        }
        if let Some(&(_, i)) = self.out_rows.iter().find(|(r, _)| hit(*r)) {
            return VolumeHover::OutRow(i);
        }
        if let Some(&(_, i)) = self.in_rows.iter().find(|(r, _)| hit(*r)) {
            return VolumeHover::InRow(i);
        }
        for (i, st) in self.streams.iter().enumerate() {
            if hit(st.output_rect) {
                return VolumeHover::Output(i);
            }
            if hit(st.mute_rect) {
                return VolumeHover::StreamMute(i);
            }
        }
        for (i, st) in self.recs.iter().enumerate() {
            if hit(st.output_rect) {
                return VolumeHover::RecOutput(i);
            }
            if hit(st.mute_rect) {
                return VolumeHover::RecMute(i);
            }
        }
        if hit(self.mute_rect) {
            VolumeHover::Mute
        } else if self.mic.is_some() && hit(self.mic_badge_rect) {
            VolumeHover::Mic
        } else if self.mic.is_some() && hit(self.mic_mute_rect) {
            VolumeHover::MicMute
        } else if self.mic.is_some() && hit(self.in_header_rect) && self.sources.len() > 1 {
            VolumeHover::InHeader
        } else if self.noise.is_some() && hit(self.noise_rect) {
            VolumeHover::Noise
        } else if self.has_bluetooth_sink() && hit(self.bt_lock_rect) {
            VolumeHover::BtStereoLock
        } else if hit(self.mixer_rect) {
            VolumeHover::Mixer
        } else if hit(self.header_rect) && self.sinks.len() > 1 {
            VolumeHover::Header
        } else {
            VolumeHover::None
        }
    }

    fn list_scrollbar(&self, kind: MenuKind) -> Option<nfua_common_rs::scrollbar::VScrollbar> {
        let (bar, scroll, shown, total) = match kind {
            MenuKind::App => (self.app_bar_rect, self.app_scroll, MAX_APP_ROWS, self.streams.len()),
            MenuKind::Rec => (self.rec_bar_rect, self.rec_scroll, MAX_REC_ROWS, self.recs.len()),
        };
        if bar[2] <= 0 || total <= shown {
            return None;
        }
        let min_thumb = nfua_common_rs::scrollbar::VScrollbar::min_thumb_px(bar[2], bar[3]);
        let min_hit = (bar[2] * 3).max(16);
        nfua_common_rs::scrollbar::VScrollbar::from_counts(
            bar[0],
            bar[1],
            bar[2],
            bar[3],
            shown as i32,
            total as i32,
            scroll as i32,
            min_thumb,
            min_hit,
        )
    }

    pub fn handle_motion(&mut self, mx: i32, my: i32) -> (bool, Option<u8>) {
        if let Some((kind, sb, grab)) = self.dragging_bar {
            let next = sb.drag_scroll(my, grab) as usize;
            let slot = match kind {
                MenuKind::App => &mut self.app_scroll,
                MenuKind::Rec => &mut self.rec_scroll,
            };
            let changed = *slot != next;
            *slot = next;
            return (changed, None);
        }
        if self.dragging_slider {
            // The taskbar knows the current level; the guard only needs to know it is <= 100.
            let v = self.guarded_value(self.track_rect, mx, 0);
            return (true, Some(v.min(255) as u8));
        }
        if let Some(si) = self.dragging_stream {
            let Some(st) = self.streams.get(si) else {
                return (false, None);
            };
            let (r, cur) = (st.track_rect, st.level as u16);
            let lvl = self.guarded_value(r, mx, cur) as u8;
            return (self.set_stream_level(si, lvl), None);
        }
        if let Some(ri) = self.dragging_rec {
            let Some(st) = self.recs.get(ri) else {
                return (false, None);
            };
            let (r, cur) = (st.track_rect, st.level as u16);
            let lvl = self.guarded_value(r, mx, cur) as u8;
            return (self.set_rec_level(ri, lvl), None);
        }
        if self.dragging_mic {
            let cur = self.mic.map_or(0, |m| m.level);
            let lvl = self.guarded_value(self.mic_track_rect, mx, cur);
            return (self.set_mic_level(lvl), None);
        }
        let next = self.hover_at(mx, my);
        let changed = next != self.hover;
        self.hover = next;
        (changed, None)
    }

    /// A drag, an open list or a pressed control: a fresh model would pull the rug.
    pub fn busy(&self) -> bool {
        self.dragging_slider
            || self.dragging_stream.is_some()
            || self.dragging_rec.is_some()
            || self.dragging_mic
            || self.dragging_bar.is_some()
            || self.menu.is_some()
            || self.pressed.is_some()
    }

    pub fn clear_hover(&mut self) -> bool {
        if self.hover != VolumeHover::None {
            self.hover = VolumeHover::None;
            return true;
        }
        false
    }

    /// Wheel over the open output list scrolls it. Over an app or recording row: on its name
    /// line (or the scrollbar) the list scrolls by a row when it is longer than the window, on
    /// its slider the stream's volume changes. Over the input card the microphone changes.
    /// `false`: anywhere else, the master volume is meant.
    pub fn handle_wheel(&mut self, mx: i32, my: i32, dir: i32, step: i32) -> bool {
        let options = match self.menu.as_ref().map(|m| m.kind) {
            Some(MenuKind::Rec) => self.sources.len() + 1,
            _ => self.sinks.len() + 1,
        };
        if let Some(menu) = &mut self.menu {
            let last = options.saturating_sub(menu.rows.len());
            menu.scroll = if dir > 0 {
                menu.scroll.saturating_sub(1)
            } else {
                (menu.scroll + 1).min(last)
            };
            return true;
        }
        let scroll_by = |scroll: &mut usize, total: usize, shown: usize| {
            let last = total.saturating_sub(shown);
            *scroll = if dir > 0 { scroll.saturating_sub(1) } else { (*scroll + 1).min(last) };
        };
        if in_px_rect(self.app_bar_rect, mx, my) {
            scroll_by(&mut self.app_scroll, self.streams.len(), MAX_APP_ROWS);
            return true;
        }
        if in_px_rect(self.rec_bar_rect, mx, my) {
            scroll_by(&mut self.rec_scroll, self.recs.len(), MAX_REC_ROWS);
            return true;
        }
        if let Some(i) = self.streams.iter().position(|st| in_px_rect(st.row_rect, mx, my)) {
            if my < self.streams[i].track_rect[1] && self.streams.len() > MAX_APP_ROWS {
                scroll_by(&mut self.app_scroll, self.streams.len(), MAX_APP_ROWS);
                return true;
            }
            let max = self.boost_max.max(100) as i32;
            let next = (self.streams[i].level as i32 + dir * step).clamp(0, max.min(255)) as u8;
            self.set_stream_level(i, next);
            return true;
        }
        if let Some(i) = self.recs.iter().position(|st| in_px_rect(st.row_rect, mx, my)) {
            if my < self.recs[i].track_rect[1] && self.recs.len() > MAX_REC_ROWS {
                scroll_by(&mut self.rec_scroll, self.recs.len(), MAX_REC_ROWS);
                return true;
            }
            let max = self.boost_max.max(100) as i32;
            let next = (self.recs[i].level as i32 + dir * step).clamp(0, max.min(255)) as u8;
            self.set_rec_level(i, next);
            return true;
        }
        if let Some(mic) = self.mic.filter(|_| in_px_rect(self.mic_rect, mx, my)) {
            let next = (mic.level as i32 + dir * step).clamp(0, self.boost_max.max(100) as i32) as u16;
            self.set_mic_level(next);
            return true;
        }
        false
    }

    /// Left button down. Sliders start dragging at once; every other target only remembers
    /// itself and acts in `handle_release` if the button comes up over it again.
    pub fn handle_press(&mut self, mx: i32, my: i32) -> VolumeFlyoutHit {
        let hit = |r: [i32; 4]| in_px_rect(r, mx, my);
        self.pressed = None;
        self.focus = None;
        if self.menu.is_none() {
            for kind in [MenuKind::App, MenuKind::Rec] {
                if let Some((sb, (grab, jumped))) =
                    self.list_scrollbar(kind).and_then(|sb| sb.on_press(mx, my).map(|r| (sb, r)))
                {
                    self.dragging_bar = Some((kind, sb, grab));
                    if let Some(next) = jumped {
                        match kind {
                            MenuKind::App => self.app_scroll = next as usize,
                            MenuKind::Rec => self.rec_scroll = next as usize,
                        }
                    }
                    return VolumeFlyoutHit::StreamChanged;
                }
            }
            if hit(self.track_rect) {
                self.dragging_slider = true;
                let v = self.guarded_value(self.track_rect, mx, 0);
                return VolumeFlyoutHit::SetLevel(v.min(255) as u8);
            }
            if let Some(i) = self.streams.iter().position(|st| hit(st.track_rect)) {
                let (r, cur) = (self.streams[i].track_rect, self.streams[i].level as u16);
                let lvl = self.guarded_value(r, mx, cur) as u8;
                self.dragging_stream = Some(i);
                self.set_stream_level(i, lvl);
                return VolumeFlyoutHit::StreamChanged;
            }
            if let Some(i) = self.recs.iter().position(|st| hit(st.track_rect)) {
                let (r, cur) = (self.recs[i].track_rect, self.recs[i].level as u16);
                let lvl = self.guarded_value(r, mx, cur) as u8;
                self.dragging_rec = Some(i);
                self.set_rec_level(i, lvl);
                return VolumeFlyoutHit::StreamChanged;
            }
            if self.mic.is_some() && hit(self.mic_track_rect) {
                let cur = self.mic.map_or(0, |m| m.level);
                let lvl = self.guarded_value(self.mic_track_rect, mx, cur);
                self.dragging_mic = true;
                self.set_mic_level(lvl);
                return VolumeFlyoutHit::StreamChanged;
            }
        }
        let target = self.hover_at(mx, my);
        self.pressed = Some(target);
        self.hover = target;
        VolumeFlyoutHit::StreamChanged
    }

    /// Left button up: ends a slider drag, or acts on the pressed target when the pointer is
    /// still over it (dragged off = cancelled).
    pub fn handle_release(&mut self, mx: i32, my: i32) -> VolumeFlyoutHit {
        if self.dragging_bar.take().is_some() {
            self.pressed = None;
            return VolumeFlyoutHit::None;
        }
        if self.dragging_slider || self.dragging_stream.is_some() || self.dragging_rec.is_some() || self.dragging_mic {
            self.dragging_slider = false;
            self.dragging_stream = None;
            self.dragging_rec = None;
            self.dragging_mic = false;
            self.pressed = None;
            // After the warning, the next drag may pass 100 %.
            self.boost_free |= self.boost_warned;
            return VolumeFlyoutHit::None;
        }
        let Some(pressed) = self.pressed.take() else {
            return VolumeFlyoutHit::None;
        };
        let here = self.hover_at(mx, my);
        self.hover = here;
        // An open per-app output list takes every click: a row picks it, a click beside it
        // closes it, a press dragged between the two does nothing.
        if self.menu.is_some() {
            match (pressed, here) {
                (VolumeHover::Option(a), VolumeHover::Option(b)) if a == b => {
                    if let Some(menu) = self.menu.take() {
                        match menu.kind {
                            MenuKind::App => self.choose_output(menu.stream, a),
                            MenuKind::Rec => self.choose_source(menu.stream, a),
                        }
                    }
                }
                (VolumeHover::Option(_), _) | (_, VolumeHover::Option(_)) => {}
                _ => self.menu = None,
            }
            self.hover = self.hover_at(mx, my);
            return VolumeFlyoutHit::StreamChanged;
        }
        if pressed != here {
            return VolumeFlyoutHit::StreamChanged;
        }
        match here {
            VolumeHover::Header => {
                self.outputs_open = !self.outputs_open;
                VolumeFlyoutHit::StreamChanged
            }
            VolumeHover::OutRow(n) => {
                if self.switch_output(n) {
                    VolumeFlyoutHit::SwitchSink
                } else {
                    VolumeFlyoutHit::StreamChanged
                }
            }
            VolumeHover::Mute => VolumeFlyoutHit::ToggleMute,
            VolumeHover::Mic => {
                self.toggle_mic();
                VolumeFlyoutHit::StreamChanged
            }
            VolumeHover::StreamMute(i) => {
                if let Some(st) = self.streams.get_mut(i) {
                    st.muted = !st.muted;
                    self.actions.push(MixerAction::StreamMute(st.index as u32, st.muted));
                }
                VolumeFlyoutHit::StreamChanged
            }
            VolumeHover::Output(i) | VolumeHover::RecOutput(i) => {
                let kind = if here == VolumeHover::Output(i) { MenuKind::App } else { MenuKind::Rec };
                self.menu = Some(OutputMenu {
                    kind,
                    stream: i,
                    scroll: 0,
                    rect: [0; 4],
                    rows: Vec::new(),
                });
                self.hover = VolumeHover::None;
                VolumeFlyoutHit::StreamChanged
            }
            VolumeHover::BtStereoLock => {
                self.bt_stereo_lock = !self.bt_stereo_lock;
                VolumeFlyoutHit::ToggleBtStereoLock
            }
            VolumeHover::Mixer => VolumeFlyoutHit::OpenMixer,
            VolumeHover::InHeader => {
                self.inputs_open = !self.inputs_open;
                VolumeFlyoutHit::StreamChanged
            }
            VolumeHover::InRow(n) => {
                self.switch_input(n);
                VolumeFlyoutHit::StreamChanged
            }
            VolumeHover::MicMute => {
                self.toggle_mic();
                VolumeFlyoutHit::StreamChanged
            }
            VolumeHover::Noise => {
                if self.noise.is_some_and(|n| n.installed) {
                    self.actions.push(MixerAction::ToggleNoiseFilter);
                }
                VolumeFlyoutHit::StreamChanged
            }
            VolumeHover::RecMute(i) => {
                if let Some(st) = self.recs.get_mut(i) {
                    st.muted = !st.muted;
                    self.actions.push(MixerAction::RecMute(st.index as u32, st.muted));
                }
                VolumeFlyoutHit::StreamChanged
            }
            VolumeHover::None | VolumeHover::Option(_) => VolumeFlyoutHit::None,
        }
    }

    /// Press and release at one spot, as a quick click does.
    #[cfg(test)]
    fn handle_click(&mut self, mx: i32, my: i32) -> VolumeFlyoutHit {
        let down = self.handle_press(mx, my);
        if self.dragging_slider || self.dragging_stream.is_some() {
            return down;
        }
        self.handle_release(mx, my)
    }

    /// Makes `sinks[n]` the default output and moves every stream that follows the default
    /// (all but the apps pinned to another output) there at once, so a running game or voice
    /// chat switches instantly. `false` when it already was the default.
    fn switch_output(&mut self, n: usize) -> bool {
        self.outputs_open = false;
        let Some(target) = self.sinks.get(n).cloned() else {
            return false;
        };
        if target.is_default {
            return false;
        }
        for (i, s) in self.sinks.iter_mut().enumerate() {
            s.is_default = i == n;
        }
        for st in self.streams.iter_mut() {
            if self.follow_inputs.contains(&st.index) {
                st.sink = Some(target.index);
            }
        }
        self.actions.push(MixerAction::DefaultSink(target.name.clone()));
        for id in &self.follow_inputs {
            self.actions.push(MixerAction::MoveStream(*id as u32, target.name.clone()));
        }
        true
    }

    /// Mutes or unmutes the default microphone (`[M]` or a click); `false` without one.
    pub fn toggle_mic(&mut self) -> bool {
        let Some(mic) = self.mic.as_mut() else {
            return false;
        };
        mic.muted = !mic.muted;
        self.actions.push(MixerAction::MicMute(mic.muted));
        true
    }

    /// Makes `sources[n]` the default input.
    fn switch_input(&mut self, n: usize) {
        self.inputs_open = false;
        let Some(target) = self.sources.get(n).cloned() else { return };
        if target.is_default {
            return;
        }
        for (i, s) in self.sources.iter_mut().enumerate() {
            s.is_default = i == n;
        }
        self.actions.push(MixerAction::DefaultSource(target.name));
    }

    /// Close an open device list or menu; `false` when none was open (Esc then closes the
    /// flyout).
    pub fn close_menu(&mut self) -> bool {
        let open = self.menu.is_some() || self.outputs_open || self.inputs_open;
        self.menu = None;
        self.outputs_open = false;
        self.inputs_open = false;
        open
    }

    /// Every control in reading order (top to bottom), for Tab.
    fn focus_order(&self) -> Vec<Focus> {
        let mut v = Vec::new();
        for i in 0..self.streams.len() {
            v.extend([Focus::AppOutput(i), Focus::AppMute(i), Focus::AppSlider(i)]);
        }
        for i in 0..self.recs.len() {
            v.extend([Focus::RecOutput(i), Focus::RecMute(i), Focus::RecSlider(i)]);
        }
        if self.mic.is_some() {
            if self.sources.len() > 1 {
                v.push(Focus::InHeader);
            }
            v.extend([Focus::MicMute, Focus::MicSlider]);
            if self.noise.is_some_and(|n| n.installed) {
                v.push(Focus::Noise);
            }
        }
        v.push(Focus::Mixer);
        if self.sinks.len() > 1 {
            v.push(Focus::OutHeader);
        }
        v.extend([Focus::MasterMute, Focus::Master]);
        v
    }

    /// Keep the focused row inside the visible window of its list.
    fn scroll_to_focus(&mut self) {
        match self.focus {
            Some(Focus::AppOutput(i) | Focus::AppMute(i) | Focus::AppSlider(i)) => {
                if i < self.app_scroll {
                    self.app_scroll = i;
                } else if i >= self.app_scroll + MAX_APP_ROWS {
                    self.app_scroll = i + 1 - MAX_APP_ROWS;
                }
            }
            Some(Focus::RecOutput(i) | Focus::RecMute(i) | Focus::RecSlider(i)) => {
                if i < self.rec_scroll {
                    self.rec_scroll = i;
                } else if i >= self.rec_scroll + MAX_REC_ROWS {
                    self.rec_scroll = i + 1 - MAX_REC_ROWS;
                }
            }
            _ => {}
        }
    }

    /// Keyboard: Tab / Shift+Tab move the focus; arrows, PgUp / PgDn, Home / End change the
    /// focused slider (`step`, 10, 0 / 100); Space / Enter activate. `None`: the key is not the
    /// flyout's. `master` is the taskbar's current output level.
    pub fn handle_key(&mut self, sym: u32, shift: bool, step: i32, master: u8) -> Option<VolumeFlyoutHit> {
        const TAB: u32 = 0xff09;
        const ISO_LEFT_TAB: u32 = 0xfe20;
        const HOME: u32 = 0xff50;
        const LEFT: u32 = 0xff51;
        const UP: u32 = 0xff52;
        const RIGHT: u32 = 0xff53;
        const DOWN: u32 = 0xff54;
        const PG_UP: u32 = 0xff55;
        const PG_DOWN: u32 = 0xff56;
        const END: u32 = 0xff57;
        const RETURN: u32 = 0xff0d;
        const KP_ENTER: u32 = 0xff8d;
        const SPACE: u32 = 0x20;

        // An open per-row device menu: arrows walk it, Enter picks.
        if let Some(menu) = &self.menu {
            let options = match menu.kind {
                MenuKind::App => self.sinks.len() + 1,
                MenuKind::Rec => self.sources.len() + 1,
            };
            let cur = match self.hover {
                VolumeHover::Option(o) => o,
                _ => 0,
            };
            match sym {
                UP | DOWN => {
                    let next = if sym == UP { cur.saturating_sub(1) } else { (cur + 1).min(options - 1) };
                    self.hover = VolumeHover::Option(next);
                    if let Some(m) = &mut self.menu {
                        if next < m.scroll {
                            m.scroll = next;
                        } else if next >= m.scroll + m.rows.len().max(1) {
                            m.scroll = next + 1 - m.rows.len().max(1);
                        }
                    }
                }
                RETURN | KP_ENTER | SPACE => {
                    if let Some(m) = self.menu.take() {
                        match m.kind {
                            MenuKind::App => self.choose_output(m.stream, cur),
                            MenuKind::Rec => self.choose_source(m.stream, cur),
                        }
                    }
                }
                _ => return None,
            }
            return Some(VolumeFlyoutHit::StreamChanged);
        }

        if sym == TAB || sym == ISO_LEFT_TAB {
            let order = self.focus_order();
            let back = shift || sym == ISO_LEFT_TAB;
            let pos = self.focus.and_then(|f| order.iter().position(|&o| o == f));
            let next = match (pos, back) {
                (None, false) => 0,
                (None, true) => order.len() - 1,
                (Some(p), false) => (p + 1) % order.len(),
                (Some(p), true) => (p + order.len() - 1) % order.len(),
            };
            self.focus = order.get(next).copied();
            self.scroll_to_focus();
            return Some(VolumeFlyoutHit::StreamChanged);
        }
        let focus = self.focus?;
        let max = self.boost_max.max(100) as i32;
        let adjust = |cur: i32| -> Option<i32> {
            Some(match sym {
                LEFT | DOWN => cur - step,
                RIGHT | UP => cur + step,
                PG_DOWN => cur - 10,
                PG_UP => cur + 10,
                HOME => 0,
                END => 100,
                _ => return None,
            })
        };
        let activate = matches!(sym, RETURN | KP_ENTER | SPACE);
        match focus {
            Focus::Master => {
                let next = adjust(master as i32)?.clamp(0, max);
                Some(VolumeFlyoutHit::SetLevel(next.min(255) as u8))
            }
            Focus::AppSlider(i) => {
                let cur = self.streams.get(i)?.level as i32;
                let next = adjust(cur)?.clamp(0, max.min(255));
                self.set_stream_level(i, next as u8);
                Some(VolumeFlyoutHit::StreamChanged)
            }
            Focus::RecSlider(i) => {
                let cur = self.recs.get(i)?.level as i32;
                let next = adjust(cur)?.clamp(0, max.min(255));
                self.set_rec_level(i, next as u8);
                Some(VolumeFlyoutHit::StreamChanged)
            }
            Focus::MicSlider => {
                let cur = self.mic?.level as i32;
                let next = adjust(cur)?.clamp(0, max);
                self.set_mic_level(next as u16);
                Some(VolumeFlyoutHit::StreamChanged)
            }
            _ if !activate => None,
            Focus::MasterMute => Some(VolumeFlyoutHit::ToggleMute),
            Focus::Mixer => Some(VolumeFlyoutHit::OpenMixer),
            Focus::OutHeader => {
                self.outputs_open = !self.outputs_open;
                Some(VolumeFlyoutHit::StreamChanged)
            }
            Focus::InHeader => {
                self.inputs_open = !self.inputs_open;
                Some(VolumeFlyoutHit::StreamChanged)
            }
            Focus::MicMute => {
                self.toggle_mic();
                Some(VolumeFlyoutHit::StreamChanged)
            }
            Focus::Noise => {
                // A filter whose plugin is missing does nothing, from the keyboard too.
                if !self.noise.is_some_and(|n| n.installed) {
                    return None;
                }
                self.actions.push(MixerAction::ToggleNoiseFilter);
                Some(VolumeFlyoutHit::StreamChanged)
            }
            Focus::AppMute(i) => {
                let st = self.streams.get_mut(i)?;
                st.muted = !st.muted;
                self.actions.push(MixerAction::StreamMute(st.index as u32, st.muted));
                Some(VolumeFlyoutHit::StreamChanged)
            }
            Focus::RecMute(i) => {
                let st = self.recs.get_mut(i)?;
                st.muted = !st.muted;
                self.actions.push(MixerAction::RecMute(st.index as u32, st.muted));
                Some(VolumeFlyoutHit::StreamChanged)
            }
            Focus::AppOutput(i) | Focus::RecOutput(i) => {
                let kind = if matches!(focus, Focus::AppOutput(_)) { MenuKind::App } else { MenuKind::Rec };
                self.menu = Some(OutputMenu { kind, stream: i, scroll: 0, rect: [0; 4], rows: Vec::new() });
                self.hover = VolumeHover::Option(0);
                Some(VolumeFlyoutHit::StreamChanged)
            }
        }
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.dragging_slider = false;
        self.dragging_stream = None;
        self.dragging_rec = None;
        self.dragging_mic = false;
        self.dragging_bar = None;
        self.inputs_open = false;
        self.focus = None;
        self.boost_free = false;
        self.boost_warned = false;
        self.hover = VolumeHover::None;
        self.pressed = None;
        self.outputs_open = false;
        self.menu = None;
        self.rect = [0; 4];
        self.shaped_radius = 0;
        self.glass.clear(conn);
    }
}

// ---------------------------------------------------------------------------
// 6. BatteryFlyoutPopup (Zero-Flicker Laptop Battery + Power Mode + Brightness)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatteryFlyoutHit {
    SetProfile(&'static str),
    SetBrightness(u8),
    OpenSettings,
    None,
}

pub struct BatteryFlyoutPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub rect: [i32; 4],
    mode_rects: [[i32; 4]; 3],
    bright_track: [i32; 4],
    settings_rect: [i32; 4],
    pub active_profile: String,
    pub brightness: Option<u8>,
    pub dragging_bright: bool,
    hover_item: u8, // 0=none, 1..=3=mode, 4=settings
    pressed: Option<BatteryFlyoutHit>,
    anchor_root: [i32; 4],
    anchor_edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    shaped_radius: i32,
    glass: PopupGlassHost,
}

impl BatteryFlyoutPopup {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            rect: [0; 4],
            mode_rects: [[0; 4]; 3],
            bright_track: [0; 4],
            settings_rect: [0; 4],
            active_profile: "balanced".into(),
            brightness: None,
            dragging_bright: false,
            hover_item: 0,
            pressed: None,
            anchor_root: [0; 4],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 1080,
            shaped_radius: 0,
            glass: PopupGlassHost::default(),
        }
    }

    pub fn set_glass(&mut self, cfg: GlassConfig, fullscreen_active: bool) {
        self.glass.set_glass(cfg, fullscreen_active);
    }

    pub fn to_card_xy(&self, wx: i32, wy: i32) -> (i32, i32) {
        self.glass.to_card_xy(wx, wy)
    }

    pub fn refresh_wallpaper_glass(&mut self, reader: &mut WallpaperBlurReader) -> bool {
        self.glass.refresh_wallpaper_glass(reader, self.rect)
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    fn compute_size(&self, scale: f32, ui_style: UiStyle) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        if ui_style.is_modern() {
            let w = p(324.0);
            let h = if self.brightness.is_some() { p(252.0) } else { p(192.0) };
            return (w, h);
        }
        let w = p(312.0);
        let h = if self.brightness.is_some() { p(236.0) } else { p(176.0) };
        (w, h)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        info: &crate::battery::BatteryInfo,
        profile: &str,
        brightness: Option<u8>,
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
        glass_cfg: GlassConfig,
        fullscreen_active: bool,
    ) {
        self.glass.screen_num = screen_num;
        self.glass.set_glass(glass_cfg, fullscreen_active);
        self.active_profile = profile.to_string();
        self.brightness = brightness;
        let p = |l: f32| (l * scale).round() as i32;
        let scr = &conn.setup().roots[screen_num];
        self.anchor_root = anchor_root;
        self.anchor_edge = edge;
        self.scr_w = scr.width_in_pixels as i32;
        self.scr_h = scr.height_in_pixels as i32;
        let (w, h) = self.compute_size(scale, ui_style);
        let (x, y) = anchor_popup_pos_styled(
            anchor_root,
            w,
            h,
            edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        let was_mapped = self.visible();
        self.rect = [x, y, w, h];

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::LEAVE_WINDOW
                    | flyout_key_events(),
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        let Some((win, gc)) = self.win else { return };
        let Some(mut surf) = self.surf.take() else { return };
        let corner_r = if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            ModernTokens::radius_px(tok.r_window, w, h, scale)
        } else {
            0
        };
        let mut shaped_r = self.shaped_radius;
        let card_rect = self.rect;
        let mut host = std::mem::take(&mut self.glass);
        host.present_frame(
            conn,
            win,
            gc,
            depth,
            &mut surf,
            &mut shaped_r,
            card_rect,
            was_mapped,
            ui_style,
            corner_r,
            scale,
            mode,
            |s, glass_bg| {
                self.render_pixels_on(s, engine, info, scale, mode, flyout_bg, accent, ui_style, glass_bg)
            },
        );
        self.glass = host;
        self.shaped_radius = shaped_r;
        self.surf = Some(surf);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pixels_on(
        &mut self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        info: &crate::battery::BatteryInfo,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
        glass_bg: Option<&PopupGlassCache>,
    ) -> i32 {
        let w = self.rect[2];
        let h = self.rect[3];
        let p = |l: f32| (l * scale).round() as i32;
        let bdr = p(1.0).max(1);
        let pad = p(14.0);

        if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            let shape_r =
                draw_modern_flyout_frame_ex(surf, w, h, scale, &tok, flyout_bg, None, bdr, None, glass_bg);

            // Header: Big percentage + battery glyph + description + rounded battery bar
            let pct_str = format!("{}%", info.percent);
            crate::battery::draw_battery_glyph(
                surf,
                pad + p(14.0),
                p(27.0),
                scale * 1.25,
                info,
                tok.text,
                !tok.is_light,
            );
            draw_text_centered_v(
                surf,
                engine,
                pad + p(38.0),
                p(10.0),
                p(32.0),
                w - pad,
                &pct_str,
                22.0,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            draw_text_centered_v(
                surf,
                engine,
                pad,
                p(42.0),
                p(18.0),
                w - pad,
                &info.describe(),
                11.0,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );

            // Full-pill battery charge bar
            let bar_y = p(64.0);
            let bar_h = p(8.0).max(6);
            let bar_w = w - pad * 2;
            let bar_r = bar_h / 2;
            fill_rounded_rect(surf, pad, bar_y, bar_w, bar_h, bar_r, tok.card2);
            stroke_rounded_rect(surf, pad, bar_y, bar_w, bar_h, bar_r, bdr, tok.border);
            let charge_col = if !info.plugged && info.percent <= 10 {
                tok.danger
            } else if !info.plugged && info.percent <= 20 {
                tok.warning
            } else if info.state == crate::battery::ChargeState::Charging
                || info.state == crate::battery::ChargeState::Full
            {
                tok.success
            } else {
                tok.accent
            };
            let fill_w = ((bar_w as f32) * (info.percent.min(100) as f32 / 100.0)).round() as i32;
            if fill_w > 0 {
                fill_rounded_rect(
                    surf,
                    pad,
                    bar_y,
                    fill_w.max(bar_h).min(bar_w),
                    bar_h,
                    bar_r,
                    charge_col,
                );
            }

            // Power mode segmented pills inside rounded track
            draw_text_centered_v(
                surf,
                engine,
                pad,
                p(82.0),
                p(18.0),
                w - pad,
                i18n::tr("Power mode"),
                11.0,
                scale,
                FontRole::UiBold,
                tok.muted,
            );
            let modes = [
                ("power-saver", i18n::tr("Power saver")),
                ("balanced", i18n::tr("Balanced")),
                ("performance", i18n::tr("Performance")),
            ];
            let my = p(104.0);
            let mh = p(34.0);
            let track_w = w - pad * 2;
            let track_r = ModernTokens::radius_px(tok.r_pill, track_w, mh, scale);
            draw_modern_pill_ex(
                surf,
                pad,
                my,
                track_w,
                mh,
                track_r,
                bdr,
                tok.card2,
                if tok.is_light { (255, 255, 255, 130) } else { (255, 255, 255, 18) },
                Some(tok.border),
                Some(if tok.is_light { (0, 0, 0, 38) } else { (255, 255, 255, 42) }),
                glass_bg,
            );

            let seg_pad = p(3.0).max(2);
            let seg_gap = p(3.0);
            let inner_w = track_w - seg_pad * 2;
            let mw = (inner_w - seg_gap * 2) / 3;
            let seg_h = (mh - seg_pad * 2).max(16);
            let seg_y = my + seg_pad;
            for (i, (id, lbl)) in modes.iter().enumerate() {
                let rx = pad + seg_pad + i as i32 * (mw + seg_gap);
                let sw = if i == 2 {
                    (pad + track_w - seg_pad - rx).max(mw)
                } else {
                    mw
                };
                let r = [rx, seg_y, sw, seg_h];
                self.mode_rects[i] = r;
                let active = self.active_profile == *id;
                let hot = self.hover_item == (i as u8 + 1);
                let pr = ModernTokens::radius_px(tok.r_pill, sw, seg_h, scale);
                if active {
                    fill_rounded_rect(surf, rx, seg_y, sw, seg_h, pr, tok.accent);
                } else if hot {
                    draw_modern_pill_ex(
                        surf,
                        rx,
                        seg_y,
                        sw,
                        seg_h,
                        pr,
                        bdr,
                        tok.hover,
                        if tok.is_light { (255, 255, 255, 180) } else { (255, 255, 255, 34) },
                        None,
                        None,
                        glass_bg,
                    );
                }
                let fg = if active {
                    tok.accent_ink
                } else if hot {
                    tok.text
                } else {
                    tok.muted
                };
                let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
                let pt = if engine.as_mut().is_some_and(|e| {
                    e.measure_width(lbl, 10.0, scale, role) > sw - p(6.0)
                }) {
                    8.5
                } else {
                    10.0
                };
                draw_text_centered_hv(surf, engine, rx, seg_y, sw, seg_h, lbl, pt, scale, role, fg);
            }

            // Optional screen brightness slider when laptop backlight exists
            if let Some(br) = self.brightness {
                let by = p(148.0);
                draw_text_centered_v(
                    surf,
                    engine,
                    pad,
                    by,
                    p(18.0),
                    w - pad,
                    i18n::tr("Screen brightness"),
                    11.0,
                    scale,
                    FontRole::UiBold,
                    tok.muted,
                );
                let row_y = by + p(20.0);
                let row_h = p(28.0);
                let pct_w = p(38.0);
                let tr_w = (w - pad * 2 - pct_w - p(8.0)).max(p(40.0));
                self.bright_track = [pad, row_y, tr_w, row_h];
                draw_modern_slider(
                    surf,
                    pad,
                    row_y,
                    tr_w,
                    row_h,
                    br.min(100) as f32 / 100.0,
                    scale,
                    &tok,
                    false,
                );
                let bs = format!("{br}%");
                draw_text_centered_hv(
                    surf,
                    engine,
                    w - pad - pct_w,
                    row_y,
                    pct_w,
                    row_h,
                    &bs,
                    11.5,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
            } else {
                self.bright_track = [0; 4];
            }

            // Pill footer button
            let foot_y = h - p(42.0);
            let set_r = [pad, foot_y + p(6.0), w - pad * 2, p(28.0)];
            self.settings_rect = set_r;
            let set_rad = ModernTokens::radius_px(tok.r_pill, set_r[2], set_r[3], scale);
            let set_hot = self.hover_item == 4;
            draw_modern_pill_ex(
                surf,
                set_r[0],
                set_r[1],
                set_r[2],
                set_r[3],
                set_rad,
                bdr,
                if set_hot { tok.hover } else { tok.card2 },
                if tok.is_light {
                    if set_hot { (255, 255, 255, 200) } else { (255, 255, 255, 138) }
                } else if set_hot {
                    (255, 255, 255, 40)
                } else {
                    (255, 255, 255, 20)
                },
                Some(if set_hot { tok.accent } else { tok.border }),
                Some(if set_hot {
                    (tok.accent.0, tok.accent.1, tok.accent.2, 220)
                } else if tok.is_light {
                    (0, 0, 0, 38)
                } else {
                    (255, 255, 255, 42)
                }),
                glass_bg,
            );
            draw_text_centered_hv(
                surf,
                engine,
                set_r[0],
                set_r[1],
                set_r[2],
                set_r[3],
                i18n::tr("Battery settings"),
                11.0,
                scale,
                FontRole::UiRegular,
                glass_accent_ink(&tok, glass_bg),
            );
            return shape_r;
        }

        // Classic mode — 100% pixel-identical
        let pal = popup_colors(mode, flyout_bg, accent);
        surf.clear(pal.bg);
        surf.stroke_rect(0, 0, w, h, bdr, pal.border);

        // Header: Big percentage + battery glyph + description
        let pct_str = format!("{}%", info.percent);
        crate::battery::draw_battery_glyph(
            surf,
            pad + p(14.0),
            p(28.0),
            scale * 1.25,
            info,
            pal.text,
            mode == ThemeMode::Dark,
        );
        draw_text_centered_v(
            surf,
            engine,
            pad + p(38.0),
            p(10.0),
            p(34.0),
            w - pad,
            &pct_str,
            22.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        draw_text_centered_v(
            surf,
            engine,
            pad,
            p(44.0),
            p(18.0),
            w - pad,
            &info.describe(),
            11.0,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        surf.fill_rect(bdr, p(68.0), w - bdr * 2, bdr, pal.border);

        // Power mode selector (Power saver / Balanced / Performance)
        draw_text_centered_v(
            surf,
            engine,
            pad,
            p(74.0),
            p(18.0),
            w - pad,
            i18n::tr("Power mode"),
            11.0,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        let modes = [
            ("power-saver", i18n::tr("Power saver")),
            ("balanced", i18n::tr("Balanced")),
            ("performance", i18n::tr("Performance")),
        ];
        let gap = p(6.0);
        let mw = (w - pad * 2 - gap * 2) / 3;
        let my = p(96.0);
        let mh = p(30.0);
        for (i, (id, lbl)) in modes.iter().enumerate() {
            let rx = pad + i as i32 * (mw + gap);
            let r = [rx, my, mw, mh];
            self.mode_rects[i] = r;
            let active = self.active_profile == *id;
            let bg = if active {
                pal.accent
            } else if self.hover_item == (i as u8 + 1) {
                pal.hover
            } else {
                pal.active
            };
            let fg = if active { theme::contrast_ink(pal.accent) } else { pal.text };
            draw_rounded_tile(surf, rx, my, mw, mh, p(3.0) as f32, bg, None);
            let pt = if engine.as_mut().is_some_and(|e| {
                e.measure_width(lbl, 10.5, scale, FontRole::UiRegular) > mw - p(6.0)
            }) {
                8.5
            } else {
                10.5
            };
            draw_text_centered_hv(surf, engine, rx, my, mw, mh, lbl, pt, scale, FontRole::UiRegular, fg);
        }

        // Optional screen brightness slider when laptop backlight exists
        if let Some(br) = self.brightness {
            let by = p(136.0);
            draw_text_centered_v(
                surf,
                engine,
                pad,
                by,
                p(18.0),
                w - pad,
                i18n::tr("Screen brightness"),
                11.0,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
            let row_y = by + p(20.0);
            let row_h = p(26.0);
            let pct_w = p(38.0);
            let tr_w = (w - pad * 2 - pct_w - p(6.0)).max(p(40.0));
            self.bright_track = [pad, row_y, tr_w, row_h];
            let lh = p(3.0).max(2);
            let ly = row_y + (row_h - lh) / 2;
            surf.fill_rect(pad, ly, tr_w, lh, pal.border);
            let fill_w = ((tr_w as f32) * (br.min(100) as f32 / 100.0)).round() as i32;
            if fill_w > 0 {
                surf.fill_rect(pad, ly, fill_w, lh, pal.accent);
            }
            let kw = p(8.0).max(6);
            let kh = p(16.0).max(12);
            let kx = (pad + fill_w - kw / 2).clamp(pad, pad + tr_w - kw);
            let ky = row_y + (row_h - kh) / 2;
            draw_rounded_tile(surf, kx, ky, kw, kh, p(3.0) as f32, pal.accent, None);
            let bs = format!("{br}%");
            draw_text_centered_hv(surf, engine, w - pad - pct_w, row_y, pct_w, row_h, &bs, 11.5, scale, FontRole::UiRegular, pal.text);
        } else {
            self.bright_track = [0; 4];
        }

        // Footer link
        let foot_y = h - p(34.0);
        surf.fill_rect(bdr, foot_y, w - bdr * 2, bdr, pal.border);
        let set_r = [pad, foot_y + p(3.0), w - pad * 2, p(28.0)];
        self.settings_rect = set_r;
        if self.hover_item == 4 {
            surf.fill_rect(set_r[0], set_r[1], set_r[2], set_r[3], pal.hover);
        }
        draw_text_centered_v(
            surf,
            engine,
            set_r[0] + p(4.0),
            set_r[1],
            set_r[3],
            set_r[0] + set_r[2],
            i18n::tr("Battery settings"),
            11.5,
            scale,
            FontRole::UiRegular,
            pal.accent,
        );
        0
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        info: &crate::battery::BatteryInfo,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let Some((win, gc)) = self.win else { return };
        let (w, h) = self.compute_size(scale, ui_style);
        let p = |l: f32| (l * scale).round() as i32;
        let (x, y) = anchor_popup_pos_styled(
            self.anchor_root,
            w,
            h,
            self.anchor_edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        self.rect = [x, y, w, h];
        let Some(mut surf) = self.surf.take() else { return };
        let corner_r = if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            ModernTokens::radius_px(tok.r_window, w, h, scale)
        } else {
            0
        };
        let mut shaped_r = self.shaped_radius;
        let card_rect = self.rect;
        let mut host = std::mem::take(&mut self.glass);
        host.present_frame(
            conn,
            win,
            gc,
            depth,
            &mut surf,
            &mut shaped_r,
            card_rect,
            true,
            ui_style,
            corner_r,
            scale,
            mode,
            |s, glass_bg| {
                self.render_pixels_on(s, engine, info, scale, mode, flyout_bg, accent, ui_style, glass_bg)
            },
        );
        self.glass = host;
        self.shaped_radius = shaped_r;
        self.surf = Some(surf);
    }

    pub fn brightness_for_x(&self, mx: i32) -> u8 {
        let [tx, _, tw, _] = self.bright_track;
        if tw <= 0 {
            return 50;
        }
        let frac = ((mx - tx) as f32 / tw as f32).clamp(0.0, 1.0);
        ((frac * 100.0).round() as u8).clamp(5, 100)
    }

    pub fn handle_motion(&mut self, mx: i32, my: i32) -> (bool, Option<u8>) {
        if self.dragging_bright && self.bright_track[2] > 0 {
            let b = self.brightness_for_x(mx);
            self.brightness = Some(b);
            return (true, Some(b));
        }
        let hit = |r: [i32; 4]| r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        let nh = if hit(self.mode_rects[0]) {
            1
        } else if hit(self.mode_rects[1]) {
            2
        } else if hit(self.mode_rects[2]) {
            3
        } else if hit(self.settings_rect) {
            4
        } else {
            0
        };
        if nh != self.hover_item {
            self.hover_item = nh;
            return (true, None);
        }
        (false, None)
    }

    pub fn clear_hover(&mut self) -> bool {
        if self.hover_item != 0 {
            self.hover_item = 0;
            return true;
        }
        false
    }

    fn hit_button(&self, mx: i32, my: i32) -> BatteryFlyoutHit {
        let hit = |r: [i32; 4]| r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        if hit(self.mode_rects[0]) {
            BatteryFlyoutHit::SetProfile("power-saver")
        } else if hit(self.mode_rects[1]) {
            BatteryFlyoutHit::SetProfile("balanced")
        } else if hit(self.mode_rects[2]) {
            BatteryFlyoutHit::SetProfile("performance")
        } else if hit(self.settings_rect) {
            BatteryFlyoutHit::OpenSettings
        } else {
            BatteryFlyoutHit::None
        }
    }

    pub fn handle_press(&mut self, mx: i32, my: i32) -> BatteryFlyoutHit {
        let hit = |r: [i32; 4]| r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3];
        if hit(self.bright_track) {
            self.pressed = None;
            self.dragging_bright = true;
            let b = self.brightness_for_x(mx);
            self.brightness = Some(b);
            BatteryFlyoutHit::SetBrightness(b)
        } else {
            let btn = self.hit_button(mx, my);
            self.pressed = (btn != BatteryFlyoutHit::None).then_some(btn);
            BatteryFlyoutHit::None
        }
    }

    pub fn has_press(&self) -> bool {
        self.pressed.is_some() || self.dragging_bright
    }

    pub fn handle_release(&mut self, mx: i32, my: i32) -> BatteryFlyoutHit {
        if self.dragging_bright {
            self.dragging_bright = false;
            self.pressed = None;
            return BatteryFlyoutHit::None;
        }
        let Some(p) = self.pressed.take() else {
            return BatteryFlyoutHit::None;
        };
        let cur = self.hit_button(mx, my);
        if cur == p {
            if let BatteryFlyoutHit::SetProfile(prof) = cur {
                self.active_profile = prof.into();
            }
            cur
        } else {
            BatteryFlyoutHit::None
        }
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.dragging_bright = false;
        self.hover_item = 0;
        self.pressed = None;
        self.rect = [0; 4];
        self.shaped_radius = 0;
        self.glass.clear(conn);
    }
}

// ---------------------------------------------------------------------------
// 7. Removable Drives / Safely Remove Hardware Flyout (`drives.py` parity)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrivesFlyoutHit {
    None,
    Eject(usize),
}

pub struct DrivesFlyoutPopup {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    pub rect: [i32; 4],
    pub drives: Vec<crate::drives::RemovableDrive>,
    eject_rects: Vec<[i32; 4]>,
    hover_idx: Option<usize>,
    pressed: Option<DrivesFlyoutHit>,
    anchor_root: [i32; 4],
    anchor_edge: BarEdge,
    scr_w: i32,
    scr_h: i32,
    shaped_radius: i32,
    glass: PopupGlassHost,
}

impl DrivesFlyoutPopup {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            rect: [0; 4],
            drives: Vec::new(),
            eject_rects: Vec::new(),
            hover_idx: None,
            pressed: None,
            anchor_root: [0; 4],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 1080,
            shaped_radius: 0,
            glass: PopupGlassHost::default(),
        }
    }

    pub fn set_glass(&mut self, cfg: GlassConfig, fullscreen_active: bool) {
        self.glass.set_glass(cfg, fullscreen_active);
    }

    pub fn to_card_xy(&self, wx: i32, wy: i32) -> (i32, i32) {
        self.glass.to_card_xy(wx, wy)
    }

    pub fn refresh_wallpaper_glass(&mut self, reader: &mut WallpaperBlurReader) -> bool {
        self.glass.refresh_wallpaper_glass(reader, self.rect)
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    pub fn visible(&self) -> bool {
        self.win.is_some()
    }

    fn compute_size(&self, scale: f32) -> (i32, i32) {
        let p = |l: f32| (l * scale).round() as i32;
        let w = p(336.0);
        let header_h = p(38.0);
        let row_h = p(60.0);
        let rows = self.drives.len().max(1) as i32;
        let h = (header_h + rows * row_h + p(14.0)).min(p(420.0));
        (w, h)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        engine: &mut Option<TextEngine>,
        drives: Vec<crate::drives::RemovableDrive>,
        anchor_root: [i32; 4],
        edge: BarEdge,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
        glass_cfg: GlassConfig,
        fullscreen_active: bool,
    ) {
        self.glass.screen_num = screen_num;
        self.glass.set_glass(glass_cfg, fullscreen_active);
        self.drives = drives;
        self.pressed = None;
        let p = |l: f32| (l * scale).round() as i32;
        let scr = &conn.setup().roots[screen_num];
        self.anchor_root = anchor_root;
        self.anchor_edge = edge;
        self.scr_w = scr.width_in_pixels as i32;
        self.scr_h = scr.height_in_pixels as i32;
        let (w, h) = self.compute_size(scale);
        let (x, y) = anchor_popup_pos_styled(
            anchor_root,
            w,
            h,
            edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        let was_mapped = self.visible();
        self.rect = [x, y, w, h];

        if self.win.is_none() {
            let Ok((win, gc)) = create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::LEAVE_WINDOW
                    | flyout_key_events(),
            ) else {
                return;
            };
            let _ = conn.change_window_attributes(
                win,
                &ChangeWindowAttributesAux::new().save_under(1),
            );
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        let Some((win, gc)) = self.win else { return };
        let Some(mut surf) = self.surf.take() else { return };
        let corner_r = if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            ModernTokens::radius_px(tok.r_window, w, h, scale)
        } else {
            0
        };
        let mut shaped_r = self.shaped_radius;
        let card_rect = self.rect;
        let mut host = std::mem::take(&mut self.glass);
        host.present_frame(
            conn,
            win,
            gc,
            depth,
            &mut surf,
            &mut shaped_r,
            card_rect,
            was_mapped,
            ui_style,
            corner_r,
            scale,
            mode,
            |s, glass_bg| self.render_pixels_on(s, engine, scale, mode, flyout_bg, accent, ui_style, glass_bg),
        );
        self.glass = host;
        self.shaped_radius = shaped_r;
        self.surf = Some(surf);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        conn: &RustConnection,
        depth: u8,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
    ) {
        let Some((win, gc)) = self.win else { return };
        let (w, h) = self.compute_size(scale);
        let p = |l: f32| (l * scale).round() as i32;
        let (x, y) = anchor_popup_pos_styled(
            self.anchor_root,
            w,
            h,
            self.anchor_edge,
            self.scr_w,
            self.scr_h,
            p(2.0),
            scale,
            ui_style,
        );
        self.rect = [x, y, w, h];
        let Some(mut surf) = self.surf.take() else { return };
        let corner_r = if ui_style.is_modern() {
            let tok = modern_tokens_for(mode, accent);
            ModernTokens::radius_px(tok.r_window, w, h, scale)
        } else {
            0
        };
        let mut shaped_r = self.shaped_radius;
        let card_rect = self.rect;
        let mut host = std::mem::take(&mut self.glass);
        host.present_frame(
            conn,
            win,
            gc,
            depth,
            &mut surf,
            &mut shaped_r,
            card_rect,
            true,
            ui_style,
            corner_r,
            scale,
            mode,
            |s, glass_bg| self.render_pixels_on(s, engine, scale, mode, flyout_bg, accent, ui_style, glass_bg),
        );
        self.glass = host;
        self.shaped_radius = shaped_r;
        self.surf = Some(surf);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pixels_on(
        &mut self,
        surf: &mut ShmSurface,
        engine: &mut Option<TextEngine>,
        scale: f32,
        mode: ThemeMode,
        flyout_bg: Option<Rgb>,
        accent: Rgb,
        ui_style: UiStyle,
        glass_bg: Option<&PopupGlassCache>,
    ) -> i32 {
        let w = self.rect[2].max(1);
        let h = self.rect[3].max(1);
        let p = |l: f32| (l * scale).round() as i32;
        let dark = mode == ThemeMode::Dark;
        let is_modern = ui_style.is_modern();
        let tok_opt = is_modern.then(|| modern_tokens_for(mode, accent));
        let bg = flyout_bg.unwrap_or(if dark { (0x1f, 0x1f, 0x1f) } else { (0xf3, 0xf3, 0xf3) });
        let border = tok_opt
            .map(|t| t.border)
            .unwrap_or(if dark { (0x3a, 0x3a, 0x3a) } else { (0xcc, 0xcc, 0xcc) });
        let fg = tok_opt
            .map(|t| t.text)
            .unwrap_or(if dark { (0xff, 0xff, 0xff) } else { (0x11, 0x11, 0x11) });
        let sub = tok_opt
            .map(|t| t.muted)
            .unwrap_or(if dark { (0xaa, 0xaa, 0xaa) } else { (0x55, 0x55, 0x55) });
        let card_bg = tok_opt
            .map(|t| t.card2)
            .unwrap_or(if dark { (0x29, 0x29, 0x29) } else { (0xff, 0xff, 0xff) });
        let btn_bg = tok_opt
            .map(|t| t.hover)
            .unwrap_or(if dark { (0x38, 0x38, 0x38) } else { (0xe4, 0xe4, 0xe4) });
        let btn_hover = tok_opt
            .map(|t| t.accent)
            .unwrap_or_else(|| theme::ensure_visible_on_bg(accent, card_bg, 3.5));

        let bdr = p(1.0).max(1);
        let shape_r = if let Some(tok) = tok_opt {
            draw_modern_flyout_frame_ex(surf, w, h, scale, &tok, flyout_bg, None, bdr, None, glass_bg)
        } else {
            surf.fill_rect(0, 0, w, h, bg);
            surf.stroke_rect(0, 0, w, h, bdr, border);
            0
        };

        let pad = p(14.0);
        draw_text_centered_v(
            surf,
            engine,
            pad,
            p(4.0),
            p(32.0),
            w - pad,
            i18n::tr("Safely Remove Hardware"),
            12.0,
            scale,
            FontRole::UiBold,
            fg,
        );
        if is_modern && glass_bg.is_some() {
            let lc = if dark { (255, 255, 255, 36) } else { (0, 0, 0, 32) };
            glass::blend_rounded_rect_rgba(surf, pad, p(37.0), w - pad * 2, bdr, 0, lc);
        } else {
            surf.fill_rect(pad, p(37.0), w - pad * 2, bdr, border);
        }

        self.eject_rects.clear();
        if self.drives.is_empty() {
            draw_text_centered_v(
                surf,
                engine,
                pad,
                p(44.0),
                p(40.0),
                w - pad,
                i18n::tr("No removable drives connected"),
                11.0,
                scale,
                FontRole::UiRegular,
                sub,
            );
            return shape_r;
        }

        let row_h = p(54.0);
        let gap = p(6.0);
        let mut cy = p(44.0);
        let eject_lbl = i18n::tr("Eject");
        let btn_w = engine.as_mut().map_or(p(68.0), |e| {
            (e.measure_width(eject_lbl, 11.0, scale, FontRole::UiRegular) + p(18.0))
                .max(p(68.0))
                .min(p(116.0))
        });
        for (idx, d) in self.drives.iter().enumerate() {
            let rx = pad;
            let rw = w - pad * 2;
            if let Some(tok) = tok_opt {
                draw_modern_section_card_ex(surf, rx, cy, rw, row_h, tok.r_card, scale, &tok, glass_bg, false, None);
            } else {
                surf.fill_rect(rx, cy, rw, row_h, card_bg);
                surf.stroke_rect(rx, cy, rw, row_h, bdr, border);
            }

            let btn_h = p(28.0);
            let bx = rx + rw - btn_w - p(10.0);
            let by = cy + (row_h - btn_h) / 2;
            let btn_rect = [bx, by, btn_w, btn_h];
            self.eject_rects.push(btn_rect);

            let hovered = self.hover_idx == Some(idx);
            let bfill = if hovered { btn_hover } else { btn_bg };
            let bfg = if hovered { theme::contrast_ink(bfill) } else { fg };
            if let Some(tok) = tok_opt {
                let pr = ModernTokens::radius_px(tok.r_pill, btn_w, btn_h, scale);
                let gfill = if hovered {
                    (btn_hover.0, btn_hover.1, btn_hover.2, 235)
                } else if dark {
                    (255, 255, 255, 28)
                } else {
                    (255, 255, 255, 160)
                };
                draw_modern_pill_ex(surf, bx, by, btn_w, btn_h, pr, bdr, bfill, gfill, None, None, glass_bg);
            } else {
                surf.fill_rect(bx, by, btn_w, btn_h, bfill);
            }
            draw_text_centered_hv(
                surf,
                engine,
                bx,
                by,
                btn_w,
                btn_h,
                eject_lbl,
                11.0,
                scale,
                FontRole::UiRegular,
                bfg,
            );

            let title = d.title();
            let parts_desc = d.places();

            let tx = rx + p(10.0);
            let tmax = bx - p(8.0);
            draw_text_centered_v(
                surf,
                engine,
                tx,
                cy + p(4.0),
                p(24.0),
                tmax,
                &title,
                11.5,
                scale,
                FontRole::UiRegular,
                fg,
            );
            draw_text_centered_v(
                surf,
                engine,
                tx,
                cy + p(27.0),
                p(22.0),
                tmax,
                &parts_desc,
                10.0,
                scale,
                FontRole::UiRegular,
                sub,
            );
            cy += row_h + gap;
        }
        shape_r
    }

    pub fn handle_motion(&mut self, mx: i32, my: i32) -> bool {
        let hit = self.eject_rects.iter().position(|r| {
            r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3]
        });
        if hit != self.hover_idx {
            self.hover_idx = hit;
            return true;
        }
        false
    }

    pub fn clear_hover(&mut self) -> bool {
        if self.hover_idx.is_some() {
            self.hover_idx = None;
            return true;
        }
        false
    }

    pub fn handle_click(&self, mx: i32, my: i32) -> DrivesFlyoutHit {
        if let Some(idx) = self.eject_rects.iter().position(|r| {
            r[2] > 0 && mx >= r[0] && mx < r[0] + r[2] && my >= r[1] && my < r[1] + r[3]
        }) {
            DrivesFlyoutHit::Eject(idx)
        } else {
            DrivesFlyoutHit::None
        }
    }

    pub fn handle_press(&mut self, mx: i32, my: i32) {
        let hit = self.handle_click(mx, my);
        self.pressed = (hit != DrivesFlyoutHit::None).then_some(hit);
    }

    pub fn has_press(&self) -> bool {
        self.pressed.is_some()
    }

    pub fn handle_release(&mut self, mx: i32, my: i32) -> DrivesFlyoutHit {
        let Some(p) = self.pressed.take() else {
            return DrivesFlyoutHit::None;
        };
        let cur = self.handle_click(mx, my);
        if cur == p { cur } else { DrivesFlyoutHit::None }
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            shm_surface::trim_heap();
        }
        self.hover_idx = None;
        self.pressed = None;
        self.eject_rects.clear();
        self.rect = [0; 4];
        self.shaped_radius = 0;
        self.glass.clear(conn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_overflow_flyout_icons_fill_tray_icon_px() {
        for (scale, style) in [(1.0f32, UiStyle::Classic), (2.0, UiStyle::Classic), (2.0, UiStyle::Modern)] {
            let ico = crate::glyphs::tray_icon_px(scale) as i32;
            // A padded 22 px app pixmap, resolved the way the taskbar hands it to the flyout.
            let mut raw = IconRgba { w: 22, h: 22, rgba: vec![0; 22 * 22 * 4] };
            for y in 3..19 {
                for x in 3..19 {
                    let o = (y * 22 + x) * 4;
                    raw.rgba[o..o + 4].copy_from_slice(&[230, 20, 20, 255]);
                }
            }
            let icon = crate::glyphs::fit_icon_content(&raw, ico as u32);
            let mut pop = TrayOverflowPopup::new();
            pop.slots = vec![OverflowSlot {
                id: "sampleapp".into(),
                bus: String::new(),
                path: String::new(),
                title: "Sample".into(),
                icon: Some(icon),
                rect: [0; 4],
            }];
            pop.recompute_slot_layout(scale, style);
            let [_, _, w, h] = pop.rect;
            let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
            pop.draw(&mut surf, &mut None, scale, ThemeMode::Dark, None, (0x00, 0x78, 0xd7), style);
            let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
            for y in 0..h {
                for x in 0..w {
                    let o = ((y * w + x) * 4) as usize;
                    let b = &surf.pixels()[o..o + 3];
                    if b[2] > 200 && b[1] < 60 && b[0] < 60 {
                        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
                    }
                }
            }
            assert_eq!(
                (x1 - x0, y1 - y0),
                (ico, ico),
                "{style:?} at {scale}x: flyout icon must be the full {ico}px tray icon size"
            );
            let [sx, sy, sw, sh] = pop.slots[0].rect;
            assert_eq!((x0 - sx, y0 - sy), ((sw - ico) / 2, (sh - ico) / 2), "centred in its cell");
            let max_box = (38.0 * scale).round() as i32;
            assert!(w <= max_box && h <= max_box, "{style:?} at {scale}x: single-icon box {w}x{h} should be compact (<={max_box})");
        }
    }

    #[test]
    fn test_dual_mode_floating_inset_anchor_positions() {
        // Bottom taskbar at y=2080 on 3840x2160 (200% HiDPI, scale=2.0)
        let anchor = [3600, 2080, 156, 80];
        let (cx, cy) = anchor_popup_pos_styled(
            anchor,
            656,
            800,
            BarEdge::Bottom,
            3840,
            2160,
            4,
            2.0,
            UiStyle::Classic,
        );
        // Classic: 4px screen edge clamp, classic_gap = 4px
        assert_eq!(cx, 3840 - 656 - 4);
        assert_eq!(cy, 2080 - 800 - 4);

        let (mx, my) = anchor_popup_pos_styled(
            anchor,
            656,
            800,
            BarEdge::Bottom,
            3840,
            2160,
            4,
            2.0,
            UiStyle::Modern,
        );
        // Modern: 6 lpx * 2.0 = 12px floating gap from taskbar & screen edge
        assert_eq!(mx, 3840 - 656 - 12);
        assert_eq!(my, 2080 - 800 - 12);
    }

    #[test]
    fn test_modern_tokens_radii_and_flyout_sizes() {
        let dark = modern_tokens_for(ThemeMode::Dark, (0x00, 0x00, 0x00));
        assert_eq!(dark.r_window, 14);
        assert_eq!(dark.r_card, 12);
        assert_eq!(dark.r_tile, 10);
        assert_eq!(dark.r_pill, 999);
        // Near-black accent auto-lifts on dark surface
        assert_eq!(dark.accent, (76, 194, 255));

        let light = modern_tokens_for(ThemeMode::Light, (0x00, 0x78, 0xd7));
        assert!(light.is_light);
        assert_eq!(light.card, (0xff, 0xff, 0xff));

        let clk = ClockFlyoutPopup::new();
        assert_eq!(clk.compute_size(None, 1.0, UiStyle::Classic), (328, 432));
        assert_eq!(clk.compute_size(None, 1.0, UiStyle::Modern), (328, 448));

        let vol = VolumeFlyoutPopup::new();
        assert_eq!(vol.compute_size(1.0, UiStyle::Classic), (330, 108));
        assert_eq!(vol.compute_size(1.0, UiStyle::Modern), (340, 140));

        let bat = BatteryFlyoutPopup::new();
        assert_eq!(bat.compute_size(1.0, UiStyle::Classic), (312, 176));
        assert_eq!(bat.compute_size(1.0, UiStyle::Modern), (324, 192));
    }

    // ---- volume flyout ----

    /// A native snapshot: three outputs, `apps` playback streams.
    fn sample_snapshot(apps: usize) -> Snapshot {
        use nfua_common_rs::pulse::fake::FakeState;
        let mut st = FakeState::default();
        st.server.default_sink = "out.speakers".into();
        st.add_sink(1, "out.speakers", "Speakers", 70);
        st.add_sink(2, "out.headphones", "Headphones", 50);
        st.add_sink(3, "out.display", "Display Audio Digital Stereo Output", 50);
        for i in 0..apps {
            // Rows 0 and 2 belong to the same app.
            let app = ["browser", "voice-app", "browser", "player", "game", "radio"][i % 6];
            st.add_sink_input(40 + i as u32, &format!("Sample {app}"), app, 1, 0);
            let si = st.sink_inputs.last_mut().unwrap();
            si.mute = i == 1;
            si.volume = vec![nfua_common_rs::pulse::model::raw_of(80 - i as u16), nfua_common_rs::pulse::model::raw_of(20)];
            si.props.set("application.process.id", "4242");
            si.props.set("application.icon_name", "sample-icon");
        }
        Snapshot {
            server: st.server,
            sinks: st.sinks,
            sources: st.sources,
            sink_inputs: st.sink_inputs,
            source_outputs: st.source_outputs,
        }
    }

    /// Snapshot with capture devices and recording streams on top of [`sample_snapshot`].
    fn capture_snapshot(apps: usize, recs: usize) -> Snapshot {
        use nfua_common_rs::pulse::fake::FakeState;
        let mut snap = sample_snapshot(apps);
        let mut st = FakeState::default();
        st.add_source(10, "in.mic", "USB Microphone", 70, None);
        st.add_source(11, "in.headset", "Headset Microphone", 100, None);
        st.add_source(12, "out.speakers.monitor", "Monitor of Speakers", 100, Some(1));
        for i in 0..recs {
            st.add_source_output(60 + i as u32, &format!("Rec {i}"), &format!("rec-{i}"), 10, 90);
        }
        // Never listed: a capture of a monitor, a peak meter, the gate's own capture side.
        st.add_source_output(90, "Meter", "meter", 12, 100);
        st.add_source_output(91, "Peaks", "peaks", 10, 100);
        st.source_outputs.last_mut().unwrap().props.set("media.name", "Peak detect");
        st.add_source_output(92, "", "", 10, 100);
        st.source_outputs.last_mut().unwrap().props.set("node.name", "nfua_mic_gate.capture");
        snap.sources = st.sources;
        snap.source_outputs = st.source_outputs;
        snap.server.default_source = "in.mic".into();
        snap
    }

    fn capture_mixer(apps: usize, recs: usize) -> VolumeFlyoutPopup {
        let mut vol = VolumeFlyoutPopup::new();
        vol.set_snapshot(&capture_snapshot(apps, recs), &Routes::new());
        vol.noise = Some(NoiseFilterState { on: false, installed: true, suppression: false });
        vol
    }

    #[test]
    fn test_capture_side_lists_real_inputs_and_app_recordings_only() {
        let vol = capture_mixer(1, 2);
        let names: Vec<_> = vol.sources.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["in.mic", "in.headset"], "monitors are no inputs");
        assert!(vol.sources[0].is_default);
        let recs: Vec<_> = vol.recs.iter().map(|r| r.index).collect();
        assert_eq!(recs, [60, 61], "meters, peak detectors and the gate's capture are hidden");
        assert_eq!(vol.mic, Some(MicState { muted: false, level: 70 }));
        assert_eq!(vol.source_label(&vol.recs[0]), "Default");
    }

    #[test]
    fn test_long_lists_scroll_by_wheel_and_keep_rows_inside() {
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                let mut vol = capture_mixer(9, 5);
                let (_, h) = lay(&mut vol, scale, style);
                let ctx = format!("{style:?} {scale}");
                let shown: Vec<usize> = (0..9).filter(|&i| vol.streams[i].row_rect[2] > 0).collect();
                assert_eq!(shown, [0, 1, 2, 3, 4], "{ctx}");
                assert!(vol.app_bar_rect[2] > 0 && vol.rec_bar_rect[2] > 0, "{ctx}");
                assert_eq!(vol.recs.iter().filter(|r| r.row_rect[2] > 0).count(), MAX_REC_ROWS, "{ctx}");
                // Recording rows sit between the apps and the input card.
                let last_app = vol.streams[4].track_rect;
                let first_rec = vol.recs[0].output_rect;
                assert!(bottom(last_app) <= first_rec[1], "{ctx}");
                assert!(bottom(vol.recs[2].track_rect) <= vol.mic_rect[1], "{ctx}");
                assert!(bottom(vol.track_rect) <= h, "{ctx}");

                // Wheel on a name line scrolls the list by one row; on a slider it sets volume.
                let r = vol.streams[0].row_rect;
                assert!(vol.handle_wheel(r[0] + 4, r[1] + 2, -1, 5));
                lay(&mut vol, scale, style);
                assert_eq!(vol.app_scroll, 1, "{ctx}");
                assert!(vol.streams[0].row_rect[2] == 0 && vol.streams[5].row_rect[2] > 0, "{ctx}");
                let t = vol.streams[5].track_rect;
                vol.take_actions();
                assert!(vol.handle_wheel(t[0] + 4, t[1] + t[3] / 2, 1, 5));
                assert_eq!(vol.take_actions(), [MixerAction::StreamVolume(45, 80, false)], "{ctx}");
                for _ in 0..20 {
                    vol.handle_wheel(vol.app_bar_rect[0], vol.app_bar_rect[1] + 1, -1, 5);
                }
                assert_eq!(vol.app_scroll, 4, "stops at the last row ({ctx})");
            }
        }
    }

    #[test]
    fn test_long_lists_scrollbar_thumb_drag_and_track_jump() {
        for style in [UiStyle::Classic, UiStyle::Modern] {
            let mut vol = capture_mixer(9, 5);
            lay(&mut vol, 1.5, style);

            // App list scrollbar: thumb drag (including off-track X) + release + track click jump
            let app_sb = vol.list_scrollbar(MenuKind::App).expect("app scrollbar");
            vol.handle_press(app_sb.track_x + 1, app_sb.thumb_y + 2);
            assert!(vol.busy());
            let (changed, _) = vol.handle_motion(app_sb.track_x - 30, app_sb.track_y + app_sb.track_h + 40);
            assert!(changed);
            assert_eq!(vol.app_scroll, 9 - MAX_APP_ROWS);
            vol.handle_release(app_sb.track_x - 30, app_sb.track_y + app_sb.track_h + 40);
            assert!(!vol.busy());
            // Track click near top jumps back toward 0
            lay(&mut vol, 1.5, style);
            let app_sb2 = vol.list_scrollbar(MenuKind::App).expect("app scrollbar scrolled");
            vol.handle_press(app_sb2.hit_x + 1, app_sb2.track_y + 2);
            assert_eq!(vol.app_scroll, 0);
            vol.handle_release(app_sb2.hit_x + 1, app_sb2.track_y + 2);

            // Recording list scrollbar: track click jump + thumb drag
            let rec_sb = vol.list_scrollbar(MenuKind::Rec).expect("rec scrollbar");
            vol.handle_press(rec_sb.hit_x + 1, rec_sb.track_y + rec_sb.track_h - 2);
            assert_eq!(vol.rec_scroll, 5 - MAX_REC_ROWS);
            let (changed, _) = vol.handle_motion(rec_sb.track_x + 20, rec_sb.track_y - 20);
            assert!(changed);
            assert_eq!(vol.rec_scroll, 0);
            vol.handle_release(rec_sb.track_x + 20, rec_sb.track_y - 20);
            assert!(!vol.busy());
        }
    }

    #[test]
    fn test_recording_rows_mute_set_volume_and_move() {
        let _guard = crate::tests::LocaleTestGuard::acquire("en");
        for style in [UiStyle::Classic, UiStyle::Modern] {
            let mut vol = capture_mixer(1, 1);
            lay(&mut vol, 1.5, style);
            let (x, y) = mid(vol.recs[0].mute_rect);
            assert_eq!(vol.hover_at(x, y), VolumeHover::RecMute(0));
            vol.handle_click(x, y);
            let t = vol.recs[0].track_rect;
            vol.handle_press(t[0] + t[2] / 2, t[1] + t[3] / 2);
            vol.handle_release(t[0] + t[2] / 2, t[1] + t[3] / 2);
            let (x, y) = mid(vol.recs[0].output_rect);
            vol.handle_click(x, y);
            lay(&mut vol, 1.5, style);
            let menu = vol.menu.as_ref().expect("source list");
            assert_eq!((menu.kind, menu.rows.len()), (MenuKind::Rec, 3), "Default + 2 inputs");
            let (x, y) = mid(menu.rows[2].0);
            vol.handle_click(x, y);
            assert_eq!(
                vol.take_actions(),
                [
                    MixerAction::RecMute(60, true),
                    MixerAction::RecVolume(60, 50, true),
                    MixerAction::MoveRec(60, "in.headset".into()),
                ]
            );
            assert_eq!(vol.source_label(&vol.recs[0]), "Headset Microphone");
        }
    }

    #[test]
    fn test_input_card_selector_slider_and_noise_filter() {
        let _guard = crate::tests::LocaleTestGuard::acquire("en");
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                let ctx = format!("{style:?} {scale}");
                let mut vol = capture_mixer(0, 0);
                let (w, _) = lay(&mut vol, scale, style);
                let c = vol.mic_rect;
                for r in [vol.in_header_rect, vol.mic_badge_rect, vol.mic_mute_rect, vol.mic_track_rect, vol.noise_rect] {
                    assert!(r[2] > 0 && r[0] >= c[0] && r[0] + r[2] <= c[0] + c[2], "{ctx} {r:?}");
                    assert!(r[1] >= c[1] && bottom(r) <= bottom(c), "{ctx} {r:?}");
                }
                assert!(c[0] + c[2] <= w);
                assert!(bottom(vol.in_header_rect) <= vol.mic_track_rect[1], "{ctx}");
                assert!(bottom(vol.mic_track_rect) <= vol.noise_rect[1], "{ctx}");

                // Header opens the device list; a row makes that input the default.
                let (x, y) = (vol.in_header_rect[0] + 4, vol.in_header_rect[1] + 4);
                assert_eq!(vol.hover_at(x, y), VolumeHover::InHeader, "{ctx}");
                vol.handle_click(x, y);
                lay(&mut vol, scale, style);
                assert_eq!(vol.in_rows.len(), 2, "{ctx}");
                assert!(bottom(vol.in_rows[1].0) <= vol.mic_track_rect[1], "list pushes the slider down ({ctx})");
                let (x, y) = mid(vol.in_rows[1].0);
                vol.handle_click(x, y);
                // Slider drag, glyph mutes, the filter row toggles.
                lay(&mut vol, scale, style);
                let t = vol.mic_track_rect;
                vol.handle_press(t[0], t[1] + t[3] / 2);
                vol.handle_motion(t[0] + t[2], 0);
                vol.handle_release(-1, -1);
                let (x, y) = mid(vol.mic_mute_rect);
                vol.handle_click(x, y);
                let (x, y) = mid(vol.noise_rect);
                vol.handle_click(x, y);
                assert_eq!(
                    vol.take_actions(),
                    [
                        MixerAction::DefaultSource("in.headset".into()),
                        MixerAction::MicVolume(0, false),
                        MixerAction::MicVolume(100, false),
                        MixerAction::MicMute(true),
                        MixerAction::ToggleNoiseFilter,
                    ],
                    "{ctx}"
                );
                // A filter whose plugin is missing does nothing.
                vol.noise = Some(NoiseFilterState { on: false, installed: false, suppression: true });
                let (x, y) = mid(vol.noise_rect);
                vol.handle_click(x, y);
                assert!(vol.take_actions().is_empty(), "{ctx}");
            }
        }
    }

    #[test]
    fn test_boost_needs_a_second_drag_past_100() {
        let mut vol = capture_mixer(1, 0);
        vol.boost_max = 150;
        lay(&mut vol, 1.0, UiStyle::Classic);
        let t = vol.streams[0].track_rect;
        let x = |v: f32| t[0] + (t[2] as f32 * v / 150.0).round() as i32;
        let y = t[1] + t[3] / 2;
        vol.handle_press(x(80.0), y);
        vol.handle_motion(x(140.0), y);
        assert_eq!(vol.streams[0].level, 100, "held at 100 the first time");
        assert!(vol.boost_warned);
        vol.handle_release(x(140.0), y);
        vol.handle_press(x(80.0), y);
        vol.handle_motion(x(140.0), y);
        assert_eq!(vol.streams[0].level, 140, "the second drag may pass");
        vol.handle_release(x(140.0), y);
        // Without a boost range a slider ends at 100.
        let mut flat = capture_mixer(1, 0);
        lay(&mut flat, 1.0, UiStyle::Classic);
        let t = flat.streams[0].track_rect;
        flat.handle_press(t[0] + t[2] - 1, t[1] + 2);
        flat.handle_motion(t[0] + t[2] + 50, t[1] + 2);
        assert_eq!(flat.streams[0].level, 100);
        assert!(!flat.boost_warned);
    }

    /// Every corner pixel of `r` is the colour of its edge's middle: drawn square, not rounded.
    fn assert_square(surf: &ShmSurface, w: i32, r: [i32; 4], ctx: &str) {
        let [x, y, rw, rh] = r;
        assert!(rw > 2 && rh > 2, "{ctx}: empty {r:?}");
        let left = px_at(surf, w, x, y + rh / 2);
        let right = px_at(surf, w, x + rw - 1, y + rh / 2);
        for (cx, cy, want) in [(x, y, left), (x, y + rh - 1, left), (x + rw - 1, y, right), (x + rw - 1, y + rh - 1, right)] {
            assert_eq!(px_at(surf, w, cx, cy), want, "{ctx}: corner {cx},{cy} of {r:?}");
        }
    }

    #[test]
    fn test_mixer_flyout_has_square_corners_at_every_scale() {
        let hovers = [
            VolumeHover::None,
            VolumeHover::OutRow(1),
            VolumeHover::Output(0),
            VolumeHover::Mute,
            VolumeHover::Mixer,
            VolumeHover::BtStereoLock,
        ];
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                for hover in hovers {
                    let mut vol = sample_mixer(2);
                    vol.sinks.push(AudioSinkEntry {
                        index: 9,
                        name: "bluez_output.AA_BB.a2dp-sink".into(),
                        desc: "Wireless Headphones".into(),
                        is_default: false,
                    });
                    vol.outputs_open = true;
                    vol.hover = hover;
                    let (w, h) = vol.compute_size(scale, UiStyle::Classic);
                    vol.rect = [0, 0, w, h];
                    let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                    vol.draw(&mut surf, &mut None, 65, false, scale, mode, None, (0x00, 0x78, 0xd7), UiStyle::Classic);
                    let ctx = format!("{mode:?} {scale} {hover:?}");
                    let p = |l: f32| (l * scale).round() as i32;
                    let (first, last) = (vol.out_rows[0].0, vol.out_rows.last().unwrap().0);
                    let mut rects = vec![
                        [0, 0, w, h],
                        [first[0], first[1], first[2], last[1] + last[3] - first[1]],
                    ];
                    match hover {
                        VolumeHover::OutRow(i) => {
                            let r = vol.out_rows[i].0;
                            rects.push([r[0] + p(3.0), r[1] + p(2.0), r[2] - p(6.0), r[3] - p(4.0)]);
                        }
                        VolumeHover::Output(i) => rects.push(vol.streams[i].output_rect),
                        VolumeHover::Mute => rects.push(vol.mute_rect),
                        VolumeHover::BtStereoLock => rects.push(vol.bt_lock_rect),
                        VolumeHover::Mixer => rects.push(vol.mixer_rect),
                        _ => {}
                    }
                    for r in rects {
                        assert_square(&surf, w, r, &ctx);
                    }
                }
            }
        }
    }

    #[test]
    fn test_mixer_flyout_modern_has_rounded_corners_and_glass_bleed() {
        let _guard = crate::tests::LocaleTestGuard::acquire("en");
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            for scale in [1.0, 1.5, 2.0] {
                let mut vol = sample_mixer(2);
                vol.mic = Some(MicState { muted: false, level: 72 });
                vol.outputs_open = true;
                let (w, h) = vol.compute_size(scale, UiStyle::Modern);
                vol.rect = [0, 0, w, h];
                let mut eng = TextEngine::new(None);
                let tok = modern_tokens_for(mode, (0x00, 0x78, 0xd7));

                // 1. Solid Modern mode: outer corners clipped to tok.canvas, positive radius
                let mut solid = ShmSurface::new_offscreen(w as u32, h as u32);
                let r = vol.draw(&mut solid, &mut eng, 65, false, scale, mode, None, (0x00, 0x78, 0xd7), UiStyle::Modern);
                assert!(r > 0, "{mode:?} {scale}: Modern volume flyout must have rounded corners");
                let px = |s: &ShmSurface, x: i32, y: i32| {
                    let o = ((y * s.width() as i32 + x) * 4) as usize;
                    let b = &s.pixels()[o..o + 3];
                    (b[2], b[1], b[0])
                };
                assert_eq!(px(&solid, 0, 0), tok.canvas, "outer top-left corner cleared to canvas");
                assert_ne!(px(&solid, r, r), tok.canvas, "interior inside card");

                // 2. Liquid Glass mode: vivid green backdrop bleeds through frosted glass + shadow pad
                let corner_r = ModernTokens::radius_px(tok.r_window, w, h, scale);
                let pad = glass::shadow_pad_px(scale, true, true);
                let ww = w as u32 + (pad as u32) * 2;
                let wh = h as u32 + (pad as u32) * 2;
                let mut cap_bgra = vec![0u8; (ww as usize) * (wh as usize) * 4];
                for px in cap_bgra.as_chunks_mut::<4>().0.iter_mut() {
                    px[0] = 140;
                    px[1] = 210;
                    px[2] = 20;
                    px[3] = 255;
                }
                let cap = glass::BackdropCapture {
                    width: ww,
                    height: wh,
                    bgra: cap_bgra,
                };
                let mut gcache = PopupGlassCache::default();
                assert!(gcache.prepare_card_from_capture(
                    &cap,
                    pad,
                    pad,
                    w as u32,
                    h as u32,
                    corner_r,
                    scale,
                    mode == ThemeMode::Light,
                    GlassConfig {
                        glass_enabled: true,
                        glass_strength: nfua_common_rs::glass::GlassStrength::Balanced,
                        ..GlassConfig::default()
                    },
                ));
                let mut card_s = ShmSurface::new_offscreen(w as u32, h as u32);
                gcache.blit_card_into(&mut card_s);
                vol.draw_with_glass(&mut card_s, &mut eng, 65, false, scale, mode, None, (0x00, 0x78, 0xd7), UiStyle::Modern, Some(&gcache));
                let mut win_s = ShmSurface::new_offscreen(ww, wh);
                assert!(gcache.composite_card_into(&card_s, &mut win_s));
                let p_card = px(&win_s, pad + 8, pad + 8);
                assert!(p_card.1 > p_card.0 && p_card.1 > p_card.2, "green aurora backdrop should bleed through glass: {p_card:?}");
            }
        }
    }

    #[test]
    fn test_overflow_flyout_small_box_clamps_radius_and_has_no_top_bar() {
        for scale in [1.0, 1.5, 2.0] {
            let mut pop = TrayOverflowPopup::new();
            pop.slots = vec![OverflowSlot {
                id: "s".into(),
                bus: String::new(),
                path: String::new(),
                title: "S".into(),
                icon: None,
                rect: [0; 4],
            }];
            pop.recompute_slot_layout(scale, UiStyle::Modern);
            let [_, _, w, h] = pop.rect;
            let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
            let r = pop.draw(&mut surf, &mut None, scale, ThemeMode::Dark, None, (0x00, 0x78, 0xd7), UiStyle::Modern);
            let p = |l: f32| (l * scale).round() as i32;
            assert!(r <= p(12.0) && r <= w.min(h) / 4 + 1, "small 1-icon overflow box radius {r} too big for {w}x{h}");
            // Verify zero stray highlight bar right under the top border!
            let tok = modern_tokens_for(ThemeMode::Dark, (0x00, 0x78, 0xd7));
            let bdr = p(1.0).max(1);
            let o = (((bdr + 1) * w + w / 2) * 4) as usize;
            let b = &surf.pixels()[o..o + 3];
            let below_bdr = (b[2], b[1], b[0]);
            assert_eq!(below_bdr, tok.card, "no stray highlight bar below top border at {scale}x");
        }
    }

    #[test]
    fn test_popup_glass_host_hit_test_offset_with_shadow_pad() {
        let scale = 2.0;
        let pad = glass::shadow_pad_px(scale, true, true);
        assert!(pad > 0);
        let mut vol = sample_mixer(1);
        let (cw_i, ch_i) = vol.compute_size(scale, UiStyle::Modern);
        let cw = cw_i as u32;
        let ch = ch_i as u32;
        let ww = cw + (pad as u32) * 2;
        let wh = ch + (pad as u32) * 2;
        let mut cap_bgra = vec![0u8; (ww as usize) * (wh as usize) * 4];
        for px in cap_bgra.as_chunks_mut::<4>().0.iter_mut() {
            px[0] = 150;
            px[1] = 190;
            px[2] = 20;
            px[3] = 255;
        }
        let cap = glass::BackdropCapture {
            width: ww,
            height: wh,
            bgra: cap_bgra,
        };
        let mut host = PopupGlassHost::default();
        assert!(host.cache.prepare_card_from_capture(
            &cap,
            pad,
            pad,
            cw,
            ch,
            24,
            scale,
            false,
            GlassConfig {
                glass_enabled: true,
                glass_strength: nfua_common_rs::glass::GlassStrength::Balanced,
                ..GlassConfig::default()
            },
        ));
        vol.rect = [0, 0, cw_i, ch_i];
        vol.layout(cw_i, ch_i, scale, UiStyle::Modern);
        let m = vol.mute_rect;
        let win_mx = m[0] + m[2] / 2 + pad;
        let win_my = m[1] + m[3] / 2 + pad;
        assert_ne!(vol.hover_at(win_mx, win_my), VolumeHover::Mute);
        let (cx, cy) = host.to_card_xy(win_mx, win_my);
        assert_eq!((cx, cy), (m[0] + m[2] / 2, m[1] + m[3] / 2));
        assert!(matches!(vol.handle_click(cx, cy), VolumeFlyoutHit::ToggleMute));
    }

    #[test]
    fn test_mixer_layout_edges_are_snapped_from_their_side() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for style in [UiStyle::Classic, UiStyle::Modern] {
                let ctx = format!("{style:?} {scale}");
                let mut vol = sample_mixer(3);
                vol.outputs_open = true;
                let (w, h) = lay(&mut vol, scale, style);
                // Rows of the open output list and of the app list meet without a gap or overlap.
                for pair in vol.out_rows.windows(2) {
                    assert_eq!(bottom(pair[0].0), pair[1].0[1], "{ctx}");
                }
                for pair in vol.streams.windows(2) {
                    assert_eq!(bottom(pair[0].row_rect), pair[1].row_rect[1], "{ctx}");
                }
                // Left and right edges mirror each other: one rounding per edge, from its side.
                let s = |d: f32| snap::snap(d, scale);
                for r in [vol.mixer_rect, vol.streams[0].row_rect, vol.header_rect] {
                    assert_eq!(r[0], w - (r[0] + r[2]), "{ctx}: {r:?} is not centred");
                }
                assert_eq!(vol.mixer_rect[0], s(14.0), "{ctx}");
                let inset = if style.is_modern() { 22.0 } else { 14.0 };
                let mute_w = if style.is_modern() { 32.0 } else { 30.0 };
                assert_eq!(vol.mute_rect[0], s(inset), "{ctx}");
                assert_eq!(vol.mute_rect[0] + vol.mute_rect[2], s(inset + mute_w), "{ctx}");
                assert_eq!(vol.track_rect[0], s(inset + mute_w + 8.0), "{ctx}");
                assert_eq!(vol.track_rect[0] + vol.track_rect[2], w - s(inset + 38.0 + 6.0), "{ctx}");
                assert_eq!(h - bottom(vol.track_rect), s(if style.is_modern() { 16.0 } else { 6.0 }), "{ctx}");
                if style.is_modern() {
                    let c = vol.output_card_rect;
                    assert_eq!((c[0], c[0] + c[2], h - bottom(c)), (s(14.0), w - s(14.0), s(10.0)), "{ctx}");
                }
            }
        }
    }

    #[test]
    fn test_keyboard_noise_toggle_needs_the_plugin() {
        const RETURN: u32 = 0xff0d;
        let mut vol = capture_mixer(1, 0);
        lay(&mut vol, 1.0, UiStyle::Modern);
        vol.focus = Some(Focus::Noise);
        assert!(vol.handle_key(RETURN, false, 5, 50).is_some());
        assert_eq!(vol.take_actions(), [MixerAction::ToggleNoiseFilter]);
        // The plugin went missing while the row had the focus.
        vol.noise = Some(NoiseFilterState { on: false, installed: false, suppression: false });
        assert!(vol.handle_key(RETURN, false, 5, 50).is_none());
        assert!(vol.take_actions().is_empty());
    }

    #[test]
    fn test_keyboard_tab_order_sliders_and_menus() {
        let mut vol = capture_mixer(2, 1);
        lay(&mut vol, 1.0, UiStyle::Classic);
        const TAB: u32 = 0xff09;
        const RIGHT: u32 = 0xff53;
        const END: u32 = 0xff57;
        const DOWN: u32 = 0xff54;
        const RETURN: u32 = 0xff0d;
        assert!(vol.handle_key(RIGHT, false, 5, 50).is_none(), "no focus: not the flyout's key");
        vol.handle_key(TAB, false, 5, 50);
        assert_eq!(vol.focus, Some(Focus::AppOutput(0)));
        vol.handle_key(TAB, false, 5, 50);
        vol.handle_key(TAB, false, 5, 50);
        assert_eq!(vol.focus, Some(Focus::AppSlider(0)));
        assert!(vol.focus_rect().is_some());
        vol.handle_key(RIGHT, false, 5, 50);
        vol.handle_key(END, false, 5, 50);
        // Shift+Tab back to the output selector, open it, pick the second output.
        for _ in 0..2 {
            vol.handle_key(TAB, true, 5, 50);
        }
        assert_eq!(vol.focus, Some(Focus::AppOutput(0)));
        vol.handle_key(RETURN, false, 5, 50);
        assert!(vol.menu.is_some());
        vol.handle_key(DOWN, false, 5, 50);
        vol.handle_key(DOWN, false, 5, 50);
        vol.handle_key(RETURN, false, 5, 50);
        assert!(vol.menu.is_none());
        assert_eq!(
            vol.take_actions(),
            [
                MixerAction::StreamVolume(40, 85, false),
                MixerAction::StreamVolume(40, 100, false),
                MixerAction::Route { key: "browser".into(), sink: Some("out.headphones".into()) },
            ]
        );
        // Master slider through the keyboard, wrapping backwards from the first control.
        vol.focus = None;
        vol.handle_key(TAB, true, 5, 50);
        assert_eq!(vol.focus, Some(Focus::Master));
        assert!(matches!(vol.handle_key(RIGHT, false, 5, 50), Some(VolumeFlyoutHit::SetLevel(55))));
        // Esc closes an open list first.
        vol.outputs_open = true;
        assert!(vol.close_menu());
        assert!(!vol.close_menu());
    }

    fn px_at(surf: &ShmSurface, w: i32, x: i32, y: i32) -> Rgb {
        let o = ((y * w + x) * 4) as usize;
        let b = &surf.pixels()[o..o + 3];
        (b[2], b[1], b[0])
    }

    #[test]
    fn test_sliders_are_square_and_snapped_at_every_scale() {
        let ink = SliderInk {
            rail: (60, 60, 60),
            fill: (0, 120, 215),
            danger: (232, 17, 35),
            edge: (20, 20, 20),
            disabled: (120, 120, 120),
        };
        let bg = (20, 20, 20);
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for (value, max) in [(0u16, 100u16), (37, 100), (100, 100), (120, 150), (150, 150)] {
                let track = snap::snap_rect(10.5, 3.25, 173.25, 24.0, scale);
                let w = (track[0] + track[2] + 20) as u32;
                let h = (track[1] + track[3] + 10) as u32;
                let mut surf = ShmSurface::new_offscreen(w, h);
                surf.clear(bg);
                draw_sharp_slider(&mut surf, track, value, max, scale, &ink, true);
                // The thumb: every pixel of its bounding box is outline or fill, so all four
                // corners are drawn (no rounding) and nothing is blended.
                let thumb_fill = if value > 100 { ink.danger } else { ink.fill };
                let mut xs = Vec::new();
                let mut ys = Vec::new();
                for y in 0..h as i32 {
                    for x in 0..w as i32 {
                        let c = px_at(&surf, w as i32, x, y);
                        assert!(
                            [bg, ink.rail, ink.fill, ink.danger, ink.edge, mix_rgb(ink.rail, ink.danger, 0.35)].contains(&c),
                            "foreign colour {c:?} at {x},{y} scale {scale}"
                        );
                        if c == thumb_fill && (y < track[1] + track[3] / 2 - (4.0 * scale) as i32 || y > track[1] + track[3] / 2 + (4.0 * scale) as i32) {
                            xs.push(x);
                            ys.push(y);
                        }
                    }
                }
                let (x0, x1) = (*xs.iter().min().unwrap(), *xs.iter().max().unwrap());
                let (y0, y1) = (*ys.iter().min().unwrap(), *ys.iter().max().unwrap());
                let b = snap::snap_border(1.0, scale);
                for (cx, cy) in [(x0, y0), (x1, y0), (x0, y1), (x1, y1)] {
                    assert_eq!(px_at(&surf, w as i32, cx, cy), thumb_fill, "inner corner {cx},{cy} at {scale}");
                }
                for (cx, cy) in [(x0 - b, y0 - b), (x1 + b, y0 - b), (x0 - b, y1 + b), (x1 + b, y1 + b)] {
                    assert_eq!(px_at(&surf, w as i32, cx, cy), ink.edge, "square outline corner {cx},{cy} at {scale}");
                }
            }
        }
    }

    fn sample_mixer(apps: usize) -> VolumeFlyoutPopup {
        let routes = Routes::from([("voice-app".to_string(), "out.headphones".to_string())]);
        let mut vol = VolumeFlyoutPopup::new();
        vol.set_snapshot(&sample_snapshot(apps), &routes);
        vol
    }

    fn lay(vol: &mut VolumeFlyoutPopup, scale: f32, style: UiStyle) -> (i32, i32) {
        let (w, h) = vol.compute_size(scale, style);
        vol.rect = [0, 0, w, h];
        vol.layout(w, h, scale, style);
        (w, h)
    }

    fn mid(r: [i32; 4]) -> (i32, i32) {
        (r[0] + r[2] / 2, r[1] + r[3] / 2)
    }

    #[test]
    fn test_parse_mixer_streams_and_routes() {
        let _guard = crate::tests::LocaleTestGuard::acquire("en");
        let vol = sample_mixer(9);
        assert_eq!((vol.sinks.len(), vol.streams.len()), (3, 9), "every app is listed, the list scrolls");
        let st = &vol.streams[1];
        assert_eq!((st.index, st.key.as_str(), st.name.as_str()), (41, "voice-app", "Sample voice-app"));
        assert_eq!((st.level, st.muted, st.pid, st.sink), (79, true, 4242, Some(1)));
        assert_eq!(st.route.as_deref(), Some("out.headphones"));
        assert_eq!(vol.output_label(st), "Headphones");
        assert_eq!(vol.output_label(&vol.streams[0]), "Default");
        let mut gone = st.clone();
        gone.route = Some("out.unplugged".into());
        assert_eq!(vol.output_label(&gone), "Default");
        gone.sink = Some(3);
        assert!(vol.output_label(&gone).starts_with("Display Audio"));
        let (s, i) = mixer_from_snapshot(&Snapshot::default(), &Routes::new());
        assert!(s.is_empty() && i.is_empty());
    }

    fn bottom(r: [i32; 4]) -> i32 {
        r[1] + r[3]
    }

    /// Unmistakable visual hierarchy + Fitts's law, top to bottom:
    /// Apps < Microphone (inset sub-card) < BT batteries & lock < Audio Center <
    /// Output divider < Output header (+ open list) < Master speaker slider at the bottom.
    #[test]
    fn test_volume_flyout_bottom_up_order_apps_output_center_mic_master() {
        let _guard = crate::tests::LocaleTestGuard::acquire("en");
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                for apps in [0usize, 1, 3, 6] {
                    for (mic, bt, open) in [(false, false, false), (true, false, false), (true, true, false), (true, true, true)] {
                        let mut vol = sample_mixer(apps);
                        if mic {
                            vol.mic = Some(MicState { muted: false, level: 72 });
                        }
                        if bt {
                            vol.sinks.push(AudioSinkEntry {
                                index: 9,
                                name: "bluez_output.AA_BB.a2dp-sink".into(),
                                desc: "Wireless Headphones".into(),
                                is_default: false,
                            });
                            vol.set_device_batteries(vec![DeviceBattery {
                                name: "Wireless Controller".into(),
                                percent: 85,
                                status: "Discharging".into(),
                            }]);
                        }
                        vol.outputs_open = open;
                        let (w, h) = lay(&mut vol, scale, style);
                        let ctx = format!("{style:?} {scale} apps={apps} mic={mic} bt={bt} open={open}");

                        // 1. Apps
                        let mut y = 0;
                        for st in vol.streams.iter().filter(|st| st.row_rect[2] > 0) {
                            assert!(st.output_rect[1] >= y, "{ctx}");
                            assert!(bottom(st.output_rect) <= st.mute_rect[1], "{ctx}");
                            assert!(st.mute_rect[0] + st.mute_rect[2] < st.track_rect[0], "{ctx}");
                            y = bottom(st.track_rect);
                        }
                        if apps > 0 {
                            assert!(y <= vol.sep_y, "{ctx}");
                            y = vol.sep_y;
                        }
                        // 2. Microphone inset sub-card (cleanly separated from Output below)
                        if mic {
                            assert!(y <= vol.mic_rect[1], "{ctx}");
                            y = bottom(vol.mic_rect);
                        } else {
                            assert_eq!(vol.mic_rect, [0; 4], "{ctx}");
                        }
                        // 3. BT batteries & stereo lock
                        for r in [vol.dev_bat_rect, vol.bt_lock_rect] {
                            assert_eq!(r[3] > 0, bt, "{ctx}");
                            if bt {
                                assert!(r[1] >= y, "{ctx}");
                                y = bottom(r);
                            }
                        }
                        // 4. Audio Center pill + Output divider
                        assert!(y <= vol.mixer_rect[1], "{ctx}");
                        assert!(bottom(vol.mixer_rect) <= vol.output_sep_y, "{ctx}");
                        // 5. Open output list (above header when bottom-docked) + Output header
                        let mut y = vol.output_sep_y;
                        assert_eq!(vol.out_rows.len(), if open { 4 } else { 0 }, "{ctx}");
                        for &(r, _) in &vol.out_rows {
                            assert!(r[1] >= y, "{ctx}");
                            y = bottom(r);
                        }
                        assert!(y < vol.header_rect[1], "{ctx}");
                        let y = bottom(vol.header_rect);
                        // 6. Master speaker slider at the bottom
                        assert!(y < vol.track_rect[1] && y < vol.mute_rect[1], "{ctx}");
                        assert!(bottom(vol.track_rect) <= h && bottom(vol.mute_rect) <= h, "{ctx}");
                        if style.is_modern() {
                            if let Some(&(first_out, _)) = vol.out_rows.first() {
                                assert!(vol.output_card_rect[1] <= first_out[1], "{ctx}");
                            }
                            assert!(vol.output_card_rect[1] <= vol.header_rect[1], "{ctx}");
                            assert!(bottom(vol.track_rect) <= bottom(vol.output_card_rect), "{ctx}");
                        }
                        for r in [vol.header_rect, vol.mixer_rect, vol.track_rect, vol.mic_rect, vol.bt_lock_rect] {
                            assert!(r[0] >= 0 && r[0] + r[2] <= w, "{ctx}");
                        }

                        // The master slider AND Output header never move on bottom-docked bars:
                        // same distance from the bottom edge whatever is shown above them.
                        let mut bare = sample_mixer(0);
                        let (_, bh) = lay(&mut bare, scale, style);
                        assert_eq!(h - vol.track_rect[1], bh - bare.track_rect[1], "{ctx}");
                        assert_eq!(h - vol.header_rect[1], bh - bare.header_rect[1], "{ctx}");
                        let out_h = vol.middle_heights(scale, style).0;
                        assert_eq!(h - vol.mixer_rect[1], bh - bare.mixer_rect[1] + out_h, "{ctx}");
                        assert!(h - bottom(vol.track_rect) <= p_of(scale, 10.0) + p_of(scale, 6.0), "{ctx}");
                    }
                }
            }
        }
    }

    /// The whole esport strip (3 apps, mic sub-card, controller battery, BT lock, Output section)
    /// renders in both themes and styles at 100-200 % with every section in its own band.
    #[test]
    fn test_volume_flyout_bottom_up_order_renders_both_themes() {
        let _guard = crate::tests::LocaleTestGuard::acquire("en");
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                    let mut vol = sample_mixer(3);
                    vol.mic = Some(MicState { muted: false, level: 72 });
                    vol.sinks.push(AudioSinkEntry {
                        index: 9,
                        name: "bluez_output.AA_BB.a2dp-sink".into(),
                        desc: "Wireless Headphones".into(),
                        is_default: false,
                    });
                    vol.set_device_batteries(vec![DeviceBattery {
                        name: "Wireless Controller".into(),
                        percent: 85,
                        status: "Discharging".into(),
                    }]);
                    let (w, h) = vol.compute_size(scale, style);
                    vol.rect = [0, 0, w, h];
                    let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                    let mut eng = TextEngine::new(None);
                    vol.draw(&mut surf, &mut eng, 65, false, scale, mode, None, (0x00, 0x78, 0xd7), style);
                    let ctx = format!("{style:?} {mode:?} {scale}");
                    if let Some(dir) = std::env::var_os("NFUA_AUDIO_ORDER_SHOTS") {
                        let dir = std::path::Path::new(&dir);
                        let name = if style.is_modern() && scale == 2.0 {
                            format!("audio-order-{}.png", if mode == ThemeMode::Dark { "dark" } else { "light" })
                        } else {
                            format!("audio-order-{style:?}-{mode:?}-{scale}.png")
                        };
                        surf.save_png(&dir.join(name)).unwrap();
                    }
                    let px = |x: i32, y: i32| {
                        let o = ((y * w + x) * 4) as usize;
                        let b = &surf.pixels()[o..o + 3];
                        (b[2], b[1], b[0])
                    };
                    // Bands, top to bottom, never touch each other.
                    let bands = [
                        vol.streams.last().unwrap().row_rect,
                        vol.mic_rect,
                        vol.dev_bat_rect,
                        vol.bt_lock_rect,
                        vol.mixer_rect,
                        vol.header_rect,
                        vol.track_rect,
                    ];
                    for pair in bands.windows(2) {
                        assert!(bottom(pair[0]) <= pair[1][1], "{ctx}: {:?} overlaps {:?}", pair[0], pair[1]);
                    }
                    // The master slider's filled part shows the accent, right above the bottom edge.
                    let t = vol.track_rect;
                    let tok_opt = if style.is_modern() {
                        Some(modern_tokens_for(mode, (0x00, 0x78, 0xd7)))
                    } else {
                        None
                    };
                    let accent = tok_opt.as_ref().map_or_else(
                        || popup_colors(mode, None, (0x00, 0x78, 0xd7)).accent,
                        |t| t.accent,
                    );
                    assert_eq!(px(t[0] + t[2] / 4, t[1] + t[3] / 2), accent, "{ctx}");
                    // The mic badge is drawn in the mic inset sub-card with refined tinted bg.
                    let b = vol.mic_badge_rect;
                    let light = mode == ThemeMode::Light;
                    let want = mic_badge_style(false, light, tok_opt.as_ref()).bg;
                    assert_eq!(px(b[0] + p_of(scale, 5.0), b[1] + b[3] / 2), want, "{ctx}");
                }
            }
        }
    }

    #[test]
    fn test_volume_flyout_hits_follow_the_layout() {
        for style in [UiStyle::Classic, UiStyle::Modern] {
            let mut vol = sample_mixer(3);
            lay(&mut vol, 2.0, style);

            let (x, y) = mid(vol.mute_rect);
            assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::ToggleMute));
            assert_eq!(vol.hover_at(x, y), VolumeHover::Mute);
            let (x, y) = mid(vol.mixer_rect);
            assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::OpenMixer));
            let (x, y) = mid(vol.track_rect);
            assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::SetLevel(50)));
            assert_eq!(vol.handle_motion(vol.track_rect[0] + vol.track_rect[2], 0).1, Some(100));
            vol.dragging_slider = false;
            assert!(!vol.handle_wheel(x, y, 1, 5), "wheel on the master row means the master");

            let (x, y) = mid(vol.header_rect);
            assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::StreamChanged));
            assert!(vol.outputs_open, "the header opens the output list");
            lay(&mut vol, 2.0, style);
            let (x, y) = mid(vol.out_rows[1].0);
            assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::SwitchSink));
            assert!(vol.sinks[1].is_default && !vol.outputs_open);
            lay(&mut vol, 2.0, style);

            for i in 0..3 {
                let (x, y) = mid(vol.streams[i].mute_rect);
                let was = vol.streams[i].muted;
                assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::StreamChanged));
                assert_eq!(vol.streams[i].muted, !was);
                assert_eq!(vol.hover_at(x, y), VolumeHover::StreamMute(i));

                let (x, y) = mid(vol.streams[i].track_rect);
                vol.handle_click(x, y);
                assert_eq!((vol.dragging_stream, vol.streams[i].level), (Some(i), 50));
                assert!(vol.handle_motion(0, 0).0);
                assert_eq!(vol.streams[i].level, 0);
                vol.dragging_stream = None;
                assert!(vol.handle_wheel(x, y, 1, 5));
                assert_eq!(vol.streams[i].level, 5);
            }
        }
    }

    #[test]
    fn test_volume_flyout_output_list_picks_for_every_stream_of_the_app() {
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for (apps, scale) in [(1usize, 1.0), (3, 2.0)] {
                let mut vol = sample_mixer(apps);
                let (w, h) = lay(&mut vol, scale, style);
                let (x, y) = mid(vol.streams[0].output_rect);
                assert_eq!(vol.hover_at(x, y), VolumeHover::Output(0));
                vol.handle_click(x, y);
                lay(&mut vol, scale, style);
                let menu = vol.menu.as_ref().expect("list open");
                assert_eq!(menu.rows.len(), 4);
                let [mx, my, mw, mh] = menu.rect;
                assert!(mx >= 0 && my >= 0 && mx + mw <= w && my + mh <= h);

                let (x, y) = mid(menu.rows[2].0);
                assert_eq!(vol.hover_at(x, y), VolumeHover::Option(2));
                assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::StreamChanged));
                assert!(vol.menu.is_none());
                for st in vol.streams.iter().filter(|s| s.key == "browser") {
                    assert_eq!((st.route.as_deref(), st.sink), (Some("out.headphones"), Some(2)));
                }

                // Back to the default output
                let (x, y) = mid(vol.streams[0].output_rect);
                vol.handle_click(x, y);
                lay(&mut vol, scale, style);
                let (x, y) = mid(vol.menu.as_ref().unwrap().rows[0].0);
                vol.handle_click(x, y);
                assert_eq!((vol.streams[0].route.clone(), vol.streams[0].sink), (None, Some(1)));

                // A click beside the open list only closes it
                let (x, y) = mid(vol.streams[0].output_rect);
                vol.handle_click(x, y);
                lay(&mut vol, scale, style);
                assert!(matches!(vol.handle_click(0, 0), VolumeFlyoutHit::StreamChanged));
                assert!(vol.menu.is_none());
            }
        }
    }

    #[test]
    fn test_volume_flyout_long_output_list_scrolls() {
        let mut vol = sample_mixer(1);
        for i in 4..24 {
            vol.sinks.push(AudioSinkEntry {
                index: i,
                name: format!("out.{i}"),
                desc: format!("Output {i}"),
                is_default: false,
            });
        }
        lay(&mut vol, 1.0, UiStyle::Classic);
        let (x, y) = mid(vol.streams[0].output_rect);
        vol.handle_click(x, y);
        let (_, h) = lay(&mut vol, 1.0, UiStyle::Classic);
        for _ in 0..60 {
            assert!(vol.handle_wheel(x, y, -1, 5));
            lay(&mut vol, 1.0, UiStyle::Classic);
        }
        let menu = vol.menu.as_ref().unwrap();
        assert_eq!(menu.rows.last().unwrap().1, vol.sinks.len());
        assert!(menu.rect[1] + menu.rect[3] <= h);
        assert_eq!(vol.streams[0].level, 80, "the wheel over the list must not change the volume");
    }

    #[test]
    fn test_volume_flyout_draws_app_icon_and_mute_mark() {
        let render = |style: UiStyle, mode: ThemeMode, muted: bool, open: bool| {
            let mut vol = sample_mixer(3);
            for st in &mut vol.streams {
                st.muted = muted;
                st.icon = Some(IconRgba { w: 40, h: 40, rgba: [0, 200, 80, 255].repeat(1600) });
            }
            let (w, h) = vol.compute_size(2.0, style);
            vol.rect = [0, 0, w, h];
            if open {
                vol.menu = Some(OutputMenu { kind: MenuKind::App, stream: 0, scroll: 0, rect: [0; 4], rows: Vec::new() });
            }
            let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
            let mut eng = TextEngine::new(None);
            vol.draw(&mut surf, &mut eng, 65, false, 2.0, mode, None, (0x00, 0x78, 0xd7), style);
            // Look at the pictures with NFUA_TEST_SHOTS=<folder>.
            if let Some(dir) = std::env::var_os("NFUA_TEST_SHOTS") {
                let f = format!("volume-{style:?}-{mode:?}-muted{muted}-open{open}.png");
                surf.save_png(&std::path::Path::new(&dir).join(f)).unwrap();
            }
            let [x, y, mw, mh] = vol.streams[0].mute_rect;
            let px = |x: i32, y: i32| {
                let o = ((y * w + x) * 4) as usize;
                let b = &surf.pixels()[o..o + 3];
                (b[2], b[1], b[0])
            };
            (px(x + mw / 2, y + mh / 2), px(x + mw / 2 + 12, y + mh / 2 - 12))
        };
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                let green = (0, 200, 80);
                assert_eq!(render(style, mode, false, false), (green, green));
                let (slash, dimmed) = render(style, mode, true, false);
                assert!(slash.0 > 180 && slash.1 < 120, "red slash, got {slash:?}");
                assert_ne!(dimmed, green);
                render(style, mode, false, true);
            }
        }
    }

    #[test]
    fn test_volume_flyout_bt_stereo_lock_and_device_batteries_layout_and_click() {
        for style in [UiStyle::Classic, UiStyle::Modern] {
            let mut vol = sample_mixer(1);
            // Without BT sink or device batteries, extra rows stay hidden.
            let (_, base_h) = lay(&mut vol, 2.0, style);
            assert!(!vol.has_bluetooth_sink());
            assert_eq!(vol.bt_lock_rect, [0; 4]);
            assert_eq!(vol.dev_bat_rect, [0; 4]);

            // Add a Bluetooth sink + a game controller battery.
            vol.sinks.push(AudioSinkEntry {
                index: 9,
                name: "bluez_output.AA_BB_CC.a2dp-sink".into(),
                desc: "Wireless Headphones".into(),
                is_default: false,
            });
            vol.set_device_batteries(vec![DeviceBattery {
                name: "Wireless Controller".into(),
                percent: 85,
                status: "Discharging".into(),
            }]);

            let (w, h) = lay(&mut vol, 2.0, style);
            assert!(vol.has_bluetooth_sink());
            assert!(h > base_h, "flyout must expand cleanly for BT lock + peripheral battery");
            assert!(vol.dev_bat_rect[3] > 0);
            assert!(vol.bt_lock_rect[3] > 0);
            // Above Audio Center and the Output header + master slider.
            assert!(bottom(vol.dev_bat_rect) <= vol.bt_lock_rect[1]);
            assert!(bottom(vol.bt_lock_rect) <= vol.mixer_rect[1]);
            assert!(bottom(vol.mixer_rect) <= vol.output_sep_y);
            assert!(vol.output_sep_y < vol.header_rect[1]);
            assert!(bottom(vol.header_rect) < vol.track_rect[1]);

            let (bx, by) = mid(vol.bt_lock_rect);
            assert_eq!(vol.hover_at(bx, by), VolumeHover::BtStereoLock);
            assert!(!vol.bt_stereo_lock);
            assert!(matches!(vol.handle_click(bx, by), VolumeFlyoutHit::ToggleBtStereoLock));
            assert!(vol.bt_stereo_lock);

            // Render both Dark & Light modes cleanly without panic.
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                let mut eng = TextEngine::new(None);
                vol.draw(&mut surf, &mut eng, 70, false, 2.0, mode, None, (0x00, 0x78, 0xd7), style);
            }
        }
    }

    // ---- esport audio strip: outputs, microphone, mouse-up ----

    #[test]
    fn test_parse_sinks_names_descriptions_and_default() {
        use nfua_common_rs::pulse::fake::FakeState;
        let mut st = FakeState::default();
        st.add_sink(5, "out.analog", "Speakers", 50);
        st.add_sink(6, "out.usb", "", 50);
        st.add_sink(7, "", "No name, skipped", 50);
        let mut snap = Snapshot { sinks: st.sinks, ..Default::default() };
        snap.server.default_sink = "out.usb".into();
        let (s, _) = mixer_from_snapshot(&snap, &Routes::new());
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].index, s[0].name.as_str(), s[0].desc.as_str(), s[0].is_default), (5, "out.analog", "Speakers", false));
        assert_eq!((s[1].desc.as_str(), s[1].is_default), ("out.usb", true), "no description: the name");
    }

    #[test]
    fn test_parse_mic_source_mute_and_volume() {
        use nfua_common_rs::pulse::fake::FakeState;
        use nfua_common_rs::pulse::model::raw_of;
        let mut st = FakeState::default();
        st.add_source(1, "in.headset-mic", "Headset", 80, None);
        st.sources[0].volume = vec![raw_of(80), raw_of(70)];
        st.add_source(2, "in.mic", "Mic", 150, None);
        st.sources[1].mute = true;
        st.add_source(3, "out.speakers.monitor", "Monitor", 100, Some(9));
        let mut snap = Snapshot { sources: st.sources, ..Default::default() };
        let mic = |snap: &mut Snapshot, def: &str| {
            snap.server.default_source = def.into();
            mic_from_snapshot(snap)
        };
        assert_eq!(mic(&mut snap, "in.headset-mic"), Some(MicState { muted: false, level: 80 }));
        assert_eq!(mic(&mut snap, "in.mic"), Some(MicState { muted: true, level: 150 }));
        assert_eq!(mic(&mut snap, ""), None, "no capture source");
        assert_eq!(mic(&mut snap, "out.speakers.monitor"), None, "a monitor is no mic");
        assert_eq!(mic(&mut snap, "in.gone"), None, "the source went away");
    }

    fn stream(index: i64, key: &str, corked: bool, route: Option<&str>) -> AudioAppStream {
        AudioAppStream {
            index,
            key: key.into(),
            name: key.into(),
            binary: key.into(),
            icon_name: String::new(),
            pid: 0,
            level: 50,
            muted: false,
            corked,
            adjustable: true,
            sink: Some(1),
            route: route.map(Into::into),
            icon: None,
            row_rect: [0; 4],
            mute_rect: [0; 4],
            track_rect: [0; 4],
            output_rect: [0; 4],
        }
    }

    #[test]
    fn test_split_rows_prefers_playing_apps_and_lists_followers() {
        let sinks = vec![
            AudioSinkEntry { index: 1, name: "out.speakers".into(), desc: "Speakers".into(), is_default: true },
            AudioSinkEntry { index: 2, name: "out.headphones".into(), desc: "Headphones".into(), is_default: false },
        ];
        let all = vec![
            stream(10, "paused-a", true, None),
            stream(11, "game", false, None),
            stream(12, "voice", false, Some("out.headphones")),
            stream(13, "paused-b", true, None),
            stream(14, "browser", false, Some("out.unplugged")),
            stream(15, "player", false, None),
            stream(16, "radio", false, None),
        ];
        let (shown, follow) = split_rows(all, &sinks);
        let ids: Vec<i64> = shown.iter().map(|s| s.index).collect();
        assert_eq!(ids, vec![11, 12, 14, 15, 16, 10, 13], "playing apps first, then paused, order kept");
        assert_eq!(follow, vec![10, 11, 13, 14, 15, 16], "pinned to a present output stays put");

        let (shown, _) = split_rows(vec![stream(1, "a", true, None), stream(2, "b", false, None)], &sinks);
        assert_eq!(shown.len(), 2, "with room, paused apps show too");
    }

    #[test]
    fn test_output_switcher_moves_following_streams_and_keeps_pinned_ones() {
        let _guard = crate::tests::LocaleTestGuard::acquire("en");
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for scale in [1.0, 1.25, 1.5, 2.0] {
                let mut vol = sample_mixer(3);
                let (_, closed_h) = lay(&mut vol, scale, style);
                assert!(vol.out_rows.is_empty());
                let (x, y) = mid(vol.header_rect);
                assert_eq!(vol.hover_at(x, y), VolumeHover::Header);
                vol.handle_click(x, y);
                let (w, h) = lay(&mut vol, scale, style);
                let ctx = format!("{style:?} {scale}");
                assert_eq!(vol.out_rows.len(), 3, "{ctx}");
                assert!(h > closed_h, "the open list grows the flyout ({ctx})");
                // Bottom-docked: out_rows render ABOVE header_rect so header stays stationary.
                let mut y_prev = vol.output_sep_y;
                for &(r, _) in &vol.out_rows {
                    assert!(r[1] >= y_prev && r[0] + r[2] <= w, "{ctx}");
                    y_prev = r[1] + r[3];
                }
                assert!(
                    y_prev < vol.header_rect[1],
                    "bottom-docked output list sits strictly above Output header ({ctx})"
                );
                assert!(
                    vol.header_rect[1] + vol.header_rect[3] < vol.track_rect[1],
                    "Output header sits above master slider ({ctx})"
                );

                // The current output: nothing to switch, the list closes.
                let (x, y) = mid(vol.out_rows[0].0);
                assert_eq!(vol.hover_at(x, y), VolumeHover::OutRow(0));
                assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::StreamChanged));
                assert!(!vol.outputs_open && vol.sinks[0].is_default);

                // Headphones: default switches, following apps go along, the pinned one stays.
                let (x, y) = mid(vol.header_rect);
                vol.handle_click(x, y);
                lay(&mut vol, scale, style);
                let (x, y) = mid(vol.out_rows[1].0);
                assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::SwitchSink));
                assert_eq!(vol.sinks.iter().filter(|s| s.is_default).count(), 1);
                assert!(vol.sinks[1].is_default);
                assert_eq!(vol.streams[0].sink, Some(2), "{ctx}");
                assert_eq!(vol.streams[2].sink, Some(2), "{ctx}");
                assert_eq!(vol.follow_inputs, vec![40, 42]);
                assert_eq!(vol.active_sink_label(), "Headphones");
                assert_eq!(lay(&mut vol, scale, style).1, closed_h, "closed again, compact again");
            }
        }
    }

    #[test]
    fn test_single_output_header_is_not_an_expander() {
        let mut vol = sample_mixer(0);
        vol.sinks.truncate(1);
        lay(&mut vol, 1.0, UiStyle::Modern);
        let (x, y) = mid(vol.header_rect);
        assert_eq!(vol.hover_at(x, y), VolumeHover::None);
        assert!(matches!(vol.handle_click(x, y), VolumeFlyoutHit::None));
        assert!(!vol.outputs_open);
    }

    #[test]
    fn test_mic_row_layout_toggle_and_key() {
        let _guard = crate::tests::LocaleTestGuard::acquire("en");
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                for apps in [0usize, 2, 5] {
                    let mut vol = sample_mixer(apps);
                    let (_, bare_h) = lay(&mut vol, scale, style);
                    assert_eq!(vol.mic_rect, [0; 4], "no mic, no row");
                    assert!(!vol.toggle_mic());
                    vol.mic = Some(MicState { muted: false, level: 80 });
                    vol.sinks.push(AudioSinkEntry {
                        index: 9,
                        name: "bluez_output.00_11.a2dp-sink".into(),
                        desc: "Wireless Headphones".into(),
                        is_default: false,
                    });
                    vol.set_device_batteries(vec![DeviceBattery {
                        name: "Wireless Controller".into(),
                        percent: 60,
                        status: "Discharging".into(),
                    }]);
                    let (w, h) = lay(&mut vol, scale, style);
                    let ctx = format!("{style:?} {scale} {apps}");
                    assert!(h > bare_h, "{ctx}");
                    let m = vol.mic_rect;
                    let b = vol.mic_badge_rect;
                    // Mic sub-card < BT rows < Audio Center < Output divider < Output header < Master slider.
                    assert!(bottom(m) <= vol.dev_bat_rect[1], "{ctx}");
                    assert!(bottom(vol.dev_bat_rect) <= vol.bt_lock_rect[1], "{ctx}");
                    assert!(bottom(vol.bt_lock_rect) <= vol.mixer_rect[1], "{ctx}");
                    assert!(bottom(vol.mixer_rect) <= vol.output_sep_y, "{ctx}");
                    assert!(vol.output_sep_y < vol.header_rect[1], "{ctx}");
                    assert!(bottom(vol.header_rect) < vol.track_rect[1], "{ctx}");
                    assert!(bottom(vol.track_rect) <= h && m[0] + m[2] <= w, "{ctx}");
                    assert!(b[0] > m[0] && b[0] + b[2] <= m[0] + m[2], "{ctx}");
                    assert!(b[1] >= m[1] && b[1] + b[3] <= m[1] + m[3], "{ctx}");

                    let (x, y) = mid(b);
                    assert_eq!(vol.hover_at(x, y), VolumeHover::Mic, "{ctx}");
                    vol.handle_click(x, y);
                    assert!(vol.mic.unwrap().muted, "{ctx}");
                    let y = m[1] + m[3] / 2;
                    vol.handle_click(m[0] + p_of(scale, 4.0), y);
                    assert!(!vol.mic.unwrap().muted, "the whole row is the button ({ctx})");
                    assert!(vol.toggle_mic(), "the [M] key");
                    assert!(vol.mic.unwrap().muted);
                }
            }
        }
    }

    fn p_of(scale: f32, l: f32) -> i32 {
        (l * scale).round() as i32
    }

    #[test]
    fn test_buttons_act_on_release_and_cancel_when_dragged_off() {
        for style in [UiStyle::Classic, UiStyle::Modern] {
            let mut vol = sample_mixer(2);
            vol.mic = Some(MicState { muted: false, level: 100 });
            lay(&mut vol, 1.5, style);
            // The Live / Muted badge is the microphone's button.
            let (mx, my) = mid(vol.mic_badge_rect);
            let (ox, oy) = mid(vol.mixer_rect);

            // Press does nothing yet; release over it acts.
            assert!(matches!(vol.handle_press(mx, my), VolumeFlyoutHit::StreamChanged));
            assert!(!vol.mic.unwrap().muted);
            vol.handle_release(mx, my);
            assert!(vol.mic.unwrap().muted);

            // Dragged off: cancelled, both ways.
            vol.handle_press(mx, my);
            assert!(matches!(vol.handle_release(ox, oy), VolumeFlyoutHit::StreamChanged));
            vol.handle_press(ox, oy);
            assert!(matches!(vol.handle_release(mx, my), VolumeFlyoutHit::StreamChanged));
            assert!(vol.mic.unwrap().muted);
            // Released outside the window (another window got the release).
            vol.handle_press(mx, my);
            vol.handle_release(-1, -1);
            assert!(vol.mic.unwrap().muted);

            let (x, y) = mid(vol.mute_rect);
            assert!(matches!(vol.handle_press(x, y), VolumeFlyoutHit::StreamChanged));
            assert!(matches!(vol.handle_release(x, y), VolumeFlyoutHit::ToggleMute));
            assert!(matches!(vol.handle_press(ox, oy), VolumeFlyoutHit::StreamChanged));
            assert!(matches!(vol.handle_release(ox, oy), VolumeFlyoutHit::OpenMixer));

            let (x, y) = mid(vol.streams[0].mute_rect);
            vol.handle_press(x, y);
            vol.handle_release(ox, oy);
            assert!(!vol.streams[0].muted, "app mute dragged off: cancelled");
            vol.handle_press(x, y);
            vol.handle_release(x, y);
            assert!(vol.streams[0].muted);

            // Sliders follow the press at once and keep dragging until release.
            let t = vol.streams[1].track_rect;
            vol.handle_press(t[0], t[1] + t[3] / 2);
            assert_eq!(vol.streams[1].level, 0);
            vol.handle_motion(t[0] + t[2], 0);
            assert_eq!(vol.streams[1].level, 100);
            assert!(matches!(vol.handle_release(-1, -1), VolumeFlyoutHit::None));
            assert_eq!(vol.dragging_stream, None);
            let (x, y) = mid(vol.track_rect);
            assert!(matches!(vol.handle_press(x, y), VolumeFlyoutHit::SetLevel(50)));
            assert_eq!(vol.handle_motion(vol.track_rect[0], y).1, Some(0));
            vol.handle_release(x, y);
            assert!(!vol.dragging_slider);
        }
    }

    #[test]
    fn test_mic_badge_and_output_list_render_in_both_themes() {
        let _guard = crate::tests::LocaleTestGuard::acquire("en");
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                for scale in [1.0, 1.5, 2.0] {
                    for muted in [false, true] {
                        let mut vol = sample_mixer(2);
                        vol.mic = Some(MicState { muted, level: 72 });
                        vol.outputs_open = true;
                        let (w, h) = vol.compute_size(scale, style);
                        vol.rect = [0, 0, w, h];
                        let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                        let mut eng = TextEngine::new(None);
                        vol.draw(&mut surf, &mut eng, 65, false, scale, mode, None, (0x00, 0x78, 0xd7), style);
                        if let Some(dir) = std::env::var_os("NFUA_TEST_SHOTS") {
                            let f = format!("audio-strip-{style:?}-{mode:?}-{scale}-mic{muted}.png");
                            surf.save_png(&std::path::Path::new(&dir).join(f)).unwrap();
                        }
                        let px = |x: i32, y: i32| {
                            let o = ((y * w + x) * 4) as usize;
                            let b = &surf.pixels()[o..o + 3];
                            (b[2], b[1], b[0])
                        };
                        let b = vol.mic_badge_rect;
                        let got = px(b[0] + p_of(scale, 5.0), b[1] + b[3] / 2);
                        let light = mode == ThemeMode::Light;
                        let tok_opt = if style.is_modern() {
                            Some(modern_tokens_for(mode, (0x00, 0x78, 0xd7)))
                        } else {
                            None
                        };
                        let st = mic_badge_style(muted, light, tok_opt.as_ref());
                        let ctx = format!("{style:?} {mode:?} {scale} muted={muted}");
                        assert_eq!(got, st.bg, "{ctx}");
                        // Badge ink and status dot read clearly on the badge.
                        assert!(theme::contrast_ratio_rgb(st.bg, st.fg) >= 4.5, "{ctx}");
                        assert!(theme::contrast_ratio_rgb(st.bg, st.dot) >= 3.0, "{ctx}");
                        let dot_d = p_of(scale, 6.0).max(5);
                        let dot_px = px(b[0] + p_of(scale, 9.0) + dot_d / 2, b[1] + b[3] / 2);
                        assert_eq!(dot_px, st.dot, "{ctx}");
                        // The current output is marked with the accent bar.
                        let r0 = vol.out_rows[0].0;
                        let accent = tok_opt.as_ref().map_or_else(
                            || popup_colors(mode, None, (0x00, 0x78, 0xd7)).accent,
                            |t| t.accent,
                        );
                        let bar = px(r0[0] + p_of(scale, 7.0) + 1, r0[1] + r0[3] / 2);
                        assert_eq!(bar, accent, "{ctx}");
                    }
                }
            }
        }
    }

    #[test]
    fn test_no_apps_no_mixer_box() {
        for style in [UiStyle::Classic, UiStyle::Modern] {
            let mut vol = sample_mixer(0);
            vol.mic = Some(MicState { muted: false, level: 100 });
            let (_, h) = lay(&mut vol, 1.0, style);
            let base = VolumeFlyoutPopup::new().compute_size(1.0, style).1;
            let mic_h = vol.middle_heights(1.0, style).1;
            assert_eq!(h, base + mic_h, "{style:?}: only the mic row is added");
            assert_eq!(vol.sep_y, 0);
        }
    }

    #[test]
    fn test_volume_flyout_uk_i18n_renders_cleanly_at_1x_and_2x() {
        let _guard = crate::tests::LocaleTestGuard::acquire("uk");
        let empty = VolumeFlyoutPopup::new();
        assert_eq!(empty.active_sink_label(), i18n::tr("Speakers (Default Output)"));

        for style in [UiStyle::Classic, UiStyle::Modern] {
            for scale in [1.0, 2.0] {
                let mut vol = sample_mixer(2);
                vol.mic = Some(MicState { muted: true, level: 80 });
                vol.sinks.push(AudioSinkEntry {
                    index: 9,
                    name: "bluez_output.AA_BB.a2dp-sink".into(),
                    desc: "Wireless Headphones".into(),
                    is_default: false,
                });
                vol.set_device_batteries(vec![DeviceBattery {
                    name: "Controller".into(),
                    percent: 75,
                    status: "Discharging".into(),
                }]);
                assert_eq!(vol.output_label(&vol.streams[0]), i18n::tr("Default"));
                let (w, h) = vol.compute_size(scale, style);
                vol.rect = [0, 0, w, h];
                let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                let mut eng = TextEngine::new(None);
                vol.draw(&mut surf, &mut eng, 70, false, scale, ThemeMode::Dark, None, (0x00, 0x78, 0xd7), style);
                assert!(vol.mic_badge_rect[0] > vol.mic_rect[0]);
                assert!(vol.mic_badge_rect[0] + vol.mic_badge_rect[2] <= vol.mic_rect[0] + vol.mic_rect[2]);
            }
        }
    }

    #[test]
    fn test_battery_brightness_slider_clamps_minimum_to_5_percent() {
        let mut bat = BatteryFlyoutPopup::new();
        bat.bright_track = [20, 100, 200, 26];
        assert_eq!(bat.brightness_for_x(0), 5);
        assert_eq!(bat.brightness_for_x(20), 5);
        assert_eq!(bat.brightness_for_x(24), 5);
        assert_eq!(bat.brightness_for_x(120), 50);
        assert_eq!(bat.brightness_for_x(220), 100);
        assert_eq!(bat.brightness_for_x(300), 100);
    }

    #[test]
    fn test_volume_flyout_bottom_docked_header_stationary_on_toggle() {
        let anchor = [1700, 2080, 48, 80];
        for style in [UiStyle::Classic, UiStyle::Modern] {
            for scale in [1.0, 2.0] {
                let mut vol = sample_mixer(2);
                vol.anchor_edge = BarEdge::Bottom;
                let (w0, h0) = lay(&mut vol, scale, style);
                let (_, y0) = anchor_popup_pos_styled(anchor, w0, h0, BarEdge::Bottom, 3840, 2160, p_of(scale, 2.0), scale, style);
                let hdr_screen_y_closed = y0 + vol.header_rect[1];
                let (hx, hy_closed) = mid(vol.header_rect);
                let click_screen_y = y0 + hy_closed;

                // First click opens the list.
                assert!(matches!(vol.handle_click(hx, hy_closed), VolumeFlyoutHit::StreamChanged));
                assert!(vol.outputs_open);
                let (w1, h1) = lay(&mut vol, scale, style);
                let (_, y1) = anchor_popup_pos_styled(anchor, w1, h1, BarEdge::Bottom, 3840, 2160, p_of(scale, 2.0), scale, style);
                let hdr_screen_y_open = y1 + vol.header_rect[1];
                assert_eq!(
                    hdr_screen_y_open, hdr_screen_y_closed,
                    "header_rect must not jump when output list opens ({style:?} {scale})"
                );

                // Second click at the EXACT same screen coordinate must hit header_rect and close it
                // instead of switching audio output!
                let local_y_open = click_screen_y - y1;
                assert_eq!(vol.hover_at(hx, local_y_open), VolumeHover::Header);
                assert!(matches!(vol.handle_click(hx, local_y_open), VolumeFlyoutHit::StreamChanged));
                assert!(!vol.outputs_open, "second click at same cursor pos must close output list");
                assert!(vol.sinks[0].is_default, "default sink must remain unchanged");

                // Top-docked keeps out_rows below header_rect.
                vol.anchor_edge = BarEdge::Top;
                vol.outputs_open = true;
                lay(&mut vol, scale, style);
                assert!(vol.out_rows[0].0[1] >= vol.header_rect[1] + vol.header_rect[3]);
            }
        }
    }

    #[test]
    fn test_popup_clear_hover_resets_all_four_flyouts() {
        let mut ov = TrayOverflowPopup::new();
        ov.hover_idx = Some(1);
        assert!(ov.clear_hover());
        assert!(!ov.clear_hover());
        assert_eq!(ov.hover_idx, None);

        let mut vol = sample_mixer(1);
        vol.hover = VolumeHover::Mute;
        assert!(vol.clear_hover());
        assert!(!vol.clear_hover());
        assert_eq!(vol.hover, VolumeHover::None);

        let mut bat = BatteryFlyoutPopup::new();
        bat.hover_item = 2;
        assert!(bat.clear_hover());
        assert!(!bat.clear_hover());
        assert_eq!(bat.hover_item, 0);

        let mut drv = DrivesFlyoutPopup::new();
        drv.hover_idx = Some(0);
        assert!(drv.clear_hover());
        assert!(!drv.clear_hover());
        assert_eq!(drv.hover_idx, None);
    }

    #[test]
    fn test_preview_and_flyouts_press_release_matching_and_scrollable_list() {
        // 1. WindowPreviewPopup: >6 windows switches to compact scrollable list & press-release matches
        let mut prev = WindowPreviewPopup {
            win: None,
            surf: None,
            group_id: "term".into(),
            rect: [0; 4],
            cards: (1..=10)
                .map(|i| PreviewCard {
                    xid: i,
                    title: format!("Window {i}"),
                    active: i == 1,
                    icon: None,
                    thumb: None,
                    card_rect: [0; 4],
                    close_rect: [0; 4],
                })
                .collect(),
            hover_card: None,
            hover_close: None,
            pressed: None,
            list_mode: false,
            scroll_offset: 0,
            visible_rows: 0,
            redirected_frames: HashMap::new(),
            thumb_cache: HashMap::new(),
            composite_ok: false,
            anchor_root: [100, 1000, 48, 40],
            anchor_edge: BarEdge::Bottom,
            scr_w: 1920,
            scr_h: 420,
            shaped_radius: 0,
            last_style: UiStyle::Modern,
            last_scale: 1.0,
            last_with_previews: true,
            scrollbar: None,
            dragging_sb: None,
            glass: PopupGlassHost::default(),
        };
        prev.recompute_card_layout(1.0, true, UiStyle::Modern);
        assert!(prev.list_mode, ">6 windows must switch to compact vertical list");
        assert!(prev.visible_rows < 10, "short screen must paginate scrollable list");
        assert!(prev.cards[0].card_rect[2] > 0);
        assert_eq!(prev.cards[9].card_rect[2], 0, "off-screen row must not be hittable");
        let psb = prev.scrollbar.expect("list preview must compute interactive scrollbar");
        assert!(psb.thumb_h >= nfua_common_rs::scrollbar::VScrollbar::MIN_THUMB_PX);
        assert!(psb.hit_w >= 16);
        assert!(prev.handle_press(psb.track_x + 1, psb.thumb_y + 2, 1));
        assert!(prev.handle_motion(psb.track_x - 40, psb.track_y + psb.track_h + 20));
        assert!(prev.scroll_offset > 0);
        assert_eq!(prev.handle_release(-1, -1, 1), PreviewHit::None);
        prev.scroll_offset = 0;
        prev.recompute_card_layout(1.0, true, UiStyle::Modern);

        // Wheel down scrolls the list so later cards become visible
        assert!(prev.handle_wheel(-1, 1.0, true, UiStyle::Modern));
        assert!(prev.scroll_offset > 0);
        assert_eq!(prev.cards[0].card_rect[2], 0);

        // Press on visible card, release outside -> cancelled
        let vis_idx = prev.scroll_offset;
        let cr = prev.cards[vis_idx].card_rect;
        let clr = prev.cards[vis_idx].close_rect;
        prev.handle_press(cr[0] + 4, cr[1] + 4, 1);
        assert!(prev.has_press());
        assert_eq!(prev.handle_release(-1, -1, 1), PreviewHit::None);
        assert!(!prev.has_press());

        // Matching press+release commits Activate and Close
        prev.handle_press(cr[0] + 4, cr[1] + 4, 1);
        assert_eq!(
            prev.handle_release(cr[0] + 4, cr[1] + 4, 1),
            PreviewHit::Activate(prev.cards[vis_idx].xid)
        );
        prev.handle_press(clr[0] + 4, clr[1] + 4, 1);
        assert_eq!(
            prev.handle_release(clr[0] + 4, clr[1] + 4, 1),
            PreviewHit::Close(prev.cards[vis_idx].xid)
        );

        // 2. ClockFlyoutPopup press-release matching
        let mut clk = ClockFlyoutPopup::new();
        clk.prev_rect = [10, 10, 30, 30];
        clk.next_rect = [50, 10, 30, 30];
        clk.handle_press(20, 20);
        assert!(clk.has_press());
        assert_eq!(clk.handle_release(60, 20), ClockFlyoutHit::None);
        clk.handle_press(20, 20);
        assert_eq!(clk.handle_release(20, 20), ClockFlyoutHit::PrevMonth);

        // 3. BatteryFlyoutPopup press-release matching
        let mut bat = BatteryFlyoutPopup::new();
        bat.mode_rects = [[10, 10, 40, 24], [60, 10, 40, 24], [110, 10, 40, 24]];
        bat.settings_rect = [10, 50, 100, 24];
        assert_eq!(bat.handle_press(20, 20), BatteryFlyoutHit::None);
        assert_eq!(bat.active_profile, "balanced", "press must not mutate profile before release");
        assert_eq!(bat.handle_release(70, 20), BatteryFlyoutHit::None);
        assert_eq!(bat.active_profile, "balanced");
        assert_eq!(bat.handle_press(20, 20), BatteryFlyoutHit::None);
        assert_eq!(bat.handle_release(20, 20), BatteryFlyoutHit::SetProfile("power-saver"));
        assert_eq!(bat.active_profile, "power-saver");

        // 4. DrivesFlyoutPopup press-release matching
        let mut drv = DrivesFlyoutPopup::new();
        drv.eject_rects = vec![[100, 20, 60, 28]];
        drv.handle_press(120, 30);
        assert!(drv.has_press());
        assert_eq!(drv.handle_release(0, 0), DrivesFlyoutHit::None);
        drv.handle_press(120, 30);
        assert_eq!(drv.handle_release(120, 30), DrivesFlyoutHit::Eject(0));
    }

    /// String literals passed to `call(` in `src` (unescaped). With `pairs`, the first two.
    fn literal_args(src: &str, call: &str, pairs: bool) -> Vec<(String, Option<String>)> {
        fn lit(rest: &str) -> Option<(String, &str)> {
            let rest = rest.trim_start().strip_prefix('"')?;
            let mut out = String::new();
            let mut it = rest.char_indices();
            while let Some((i, c)) = it.next() {
                match c {
                    '"' => return Some((out, &rest[i + 1..])),
                    '\\' => match it.next()?.1 {
                        'n' => out.push('\n'),
                        'u' => {
                            let tail = &rest[i + 2..];
                            let end = tail.find('}')?;
                            out.push(char::from_u32(u32::from_str_radix(&tail[1..end], 16).ok()?)?);
                            for _ in 0..=end {
                                it.next();
                            }
                        }
                        other => out.push(other),
                    },
                    c => out.push(c),
                }
            }
            None
        }
        let mut found = Vec::new();
        for (pos, _) in src.match_indices(call) {
            if src[..pos].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let Some((a, rest)) = lit(&src[pos + call.len()..]) else { continue };
            let b = if pairs { rest.trim_start().strip_prefix(',').and_then(lit).map(|(b, _)| b) } else { None };
            found.push((a, b));
        }
        found
    }

    /// Letters that exist only in Russian, both cases, spelled as escapes.
    const RUSSIAN_ONLY: [char; 8] = ['\u{44b}', '\u{44d}', '\u{451}', '\u{44a}', '\u{42b}', '\u{42d}', '\u{401}', '\u{42a}'];

    const TASKBAR_SOURCES: [(&str, &str); 26] = [
        ("arrange.rs", include_str!("arrange.rs")),
        ("audio_link.rs", include_str!("audio_link.rs")),
        ("autohide.rs", include_str!("autohide.rs")),
        ("battery.rs", include_str!("battery.rs")),
        ("calendar.rs", include_str!("calendar.rs")),
        ("config.rs", include_str!("config.rs")),
        ("dbus_hooks.rs", include_str!("dbus_hooks.rs")),
        ("desktop_launch.rs", include_str!("desktop_launch.rs")),
        ("edge.rs", include_str!("edge.rs")),
        ("glyphs.rs", include_str!("glyphs.rs")),
        ("hwkeys.rs", include_str!("hwkeys.rs")),
        ("jump.rs", include_str!("jump.rs")),
        ("lang_overlay.rs", include_str!("lang_overlay.rs")),
        ("lib.rs", include_str!("lib.rs")),
        ("logo_patterns.rs", include_str!("logo_patterns.rs")),
        ("main.rs", include_str!("main.rs")),
        ("palette.rs", include_str!("palette.rs")),
        ("popup.rs", include_str!("popup.rs")),
        ("shutdown_dialog.rs", include_str!("shutdown_dialog.rs")),
        ("sni.rs", include_str!("sni.rs")),
        ("solar.rs", include_str!("solar.rs")),
        ("super_keys.rs", include_str!("super_keys.rs")),
        ("sysinfo.rs", include_str!("sysinfo.rs")),
        ("task_drag.rs", include_str!("task_drag.rs")),
        ("wall.rs", include_str!("wall.rs")),
        ("xdnd.rs", include_str!("xdnd.rs")),
    ];

    #[test]
    fn test_every_ui_literal_has_ukrainian_and_no_russian() {
        let mut checked = 0;
        for (file, src) in TASKBAR_SOURCES {
            // The program's own text only, not its tests.
            let code = src.split("\n#[cfg(test)]\nmod tests {").next().unwrap_or(src);
            for (en, _) in literal_args(code, "i18n::tr(", false) {
                checked += 1;
                assert_ne!(i18n::tr_dyn_locale("uk", &en), en.as_str(), "{file}: tr({en:?}) has no Ukrainian");
            }
            for (en, uk) in literal_args(code, "tl(", true) {
                checked += 1;
                let uk = uk.unwrap_or_else(|| panic!("{file}: tl({en:?}) without a Ukrainian text"));
                assert!(uk.chars().any(|c| ('\u{400}'..='\u{4ff}').contains(&c)), "{file}: {en:?} -> {uk:?}");
                assert!(!uk.chars().any(|c| RUSSIAN_ONLY.contains(&c)), "{file}: {uk:?}");
            }
            for (n, line) in src.lines().enumerate() {
                // Bulgarian names itself with its own letters; that is not Russian.
                if line.contains("\"bg\" =>") {
                    continue;
                }
                assert!(!line.chars().any(|c| RUSSIAN_ONLY.contains(&c)), "{file}:{}: {line}", n + 1);
            }
        }
        assert!(checked > 200, "the scan found only {checked} literals");
        for m in [micfx::Mode::Gate, micfx::Mode::Suppression] {
            assert!(!m.device_label("uk").chars().any(|c| RUSSIAN_ONLY.contains(&c)));
        }
    }

    /// Every label of the mixer flyout fits its box in English and Ukrainian at 100–200 %,
    /// measured at the physical font size, and nothing overlaps its neighbour.
    #[test]
    fn test_volume_flyout_labels_fit_in_en_and_uk_at_every_scale() {
        let hard = || {
            TextEngine::new(None).map(|mut e| {
                e.set_mode(nfua_common_rs::text::TextMode::HardPixel);
                e
            })
        };
        let Some(mut e) = hard() else { return };
        for loc in ["en", "uk"] {
            let _guard = crate::tests::LocaleTestGuard::acquire(loc);
            for style in [UiStyle::Classic, UiStyle::Modern] {
                for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
                    let ctx = format!("{loc} {style:?} {scale}");
                    let p = |l: f32| (l * scale).round() as i32;
                    let mut w_of = |t: &str, pt: f32, role: FontRole| e.measure_width(t, pt, scale, role);
                    let mut vol = capture_mixer(2, 1);
                    vol.mic = Some(MicState { muted: true, level: 80 });
                    vol.sinks.push(AudioSinkEntry {
                        index: 9,
                        name: "bluez_output.AA_BB.a2dp-sink".into(),
                        desc: "Wireless Headphones".into(),
                        is_default: false,
                    });
                    vol.boost_warned = true;
                    let (w, h) = vol.compute_size(scale, style);
                    vol.rect = [0, 0, w, h];
                    let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                    let mut eng = hard();
                    vol.draw(&mut surf, &mut eng, 70, false, scale, ThemeMode::Dark, None, (0x00, 0x78, 0xd7), style);
                    let modern = style.is_modern();

                    // Live / Muted badge: both labels fit, inside the header, clear of the tag.
                    let b = vol.mic_badge_rect;
                    let hdr = vol.in_header_rect;
                    let dot_d = p(6.0).max(5);
                    let text_x = b[0] + p(9.0) + dot_d + p(4.0);
                    let text_w = b[0] + b[2] - p(6.0) - text_x;
                    for l in mic_badge_labels(loc) {
                        let tw = w_of(l, 10.0, FontRole::UiBold);
                        assert!(tw <= text_w - 2, "{ctx}: badge {l:?} {tw} > {}", text_w - 2);
                    }
                    assert!(b[0] + b[2] <= hdr[0] + hdr[2], "{ctx}");
                    let tag_w = w_of(tl("Input", "Ввід"), 9.5, FontRole::UiBold);
                    let tag_r = hdr[0] + p(if modern { 6.0 } else { 4.0 }) + tag_w + p(12.0);
                    // Tag, then at least 40 px of device name, then the list chevron.
                    assert!(tag_r + p(8.0) + p(40.0) <= b[0] - p(22.0), "{ctx}: tag {tag_r}, badge {}", b[0]);

                    // Noise filter row: label and state never meet, for every filter and state.
                    let nr = vol.noise_rect;
                    let box_d = p(12.0).max(8);
                    let label_x = nr[0] + p(6.0) + box_d + p(8.0);
                    for suppression in [false, true] {
                        let nf = NoiseFilterState { on: true, installed: true, suppression };
                        let lw = w_of(nf.label(), 10.5, FontRole::UiRegular);
                        for state in [tl("Not installed", "Не встановлено"), i18n::tr("On"), i18n::tr("Off")] {
                            let sw = w_of(state, 10.0, FontRole::UiBold) + p(12.0);
                            assert!(label_x + lw <= nr[0] + nr[2] - sw, "{ctx}: {:?} + {state:?}", nf.label());
                        }
                    }

                    // Boost warning across the Audio Center band, and the band's own link text.
                    let mr = vol.mixer_rect;
                    let warn = tl("Volume above 100% can distort sound", "Гучність понад 100% може спотворювати звук");
                    assert!(w_of(warn, 10.0, FontRole::UiBold) <= mr[2] - 2, "{ctx}: boost warning");
                    let link = if modern { i18n::tr("Audio Center / Open Sound settings") } else { i18n::tr("Open Sound settings") };
                    let room = if modern { mr[2] - 2 } else { mr[2] - p(4.0) };
                    assert!(w_of(link, 11.0, FontRole::UiRegular) <= room, "{ctx}: {link:?}");

                    // Bluetooth stereo row: label before its switch (modern) or state (classic).
                    let br = vol.bt_lock_rect;
                    assert!(br[2] > 0, "{ctx}");
                    let bt = w_of(i18n::tr("Keep BT Stereo (A2DP)"), 10.5, FontRole::UiRegular);
                    let bt_room = if modern {
                        br[2] - p(10.0) - p(8.0) - p(36.0) - p(6.0)
                    } else {
                        let sw = [i18n::tr("On"), i18n::tr("Off")]
                            .iter()
                            .map(|t| (w_of(t, 10.0, FontRole::UiBold) + p(12.0)).max(p(36.0)))
                            .max()
                            .unwrap();
                        br[2] - p(4.0) - sw - p(4.0)
                    };
                    assert!(bt <= bt_room, "{ctx}: BT row {bt} > {bt_room}");

                    // Section headers of the app and recording lists.
                    for head in [i18n::tr("Apps"), tl("Recording", "Запис")] {
                        assert!(w_of(head, 10.0, FontRole::UiBold) <= w - p(14.0) * 2 - p(20.0), "{ctx}: {head:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn test_clock_flyout_dates_read_as_ukrainian_genitive() {
        assert_eq!(long_date_in("uk", (2026, 12, 10), true), "четвер, 10 грудня 2026 р.");
        assert_eq!(long_date_in("uk", (2026, 12, 10), false), "четвер, 10 грудня");
        assert_eq!(long_date_in("uk", (2027, 1, 1), true), "п'ятниця, 1 січня 2027 р.");
        assert_eq!(long_date_in("en", (2026, 12, 10), true), "Thursday, December 10, 2026");
        assert_eq!(long_date_in("en", (2026, 12, 10), false), "Thursday, December 10");
        for m in UK_MONTHS_GENITIVE {
            assert!(m.chars().all(char::is_lowercase) && !m.ends_with('ь'), "{m}");
        }
        for (m, d) in (1..=12).zip([31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]) {
            let s = long_date_in("uk", (2026, m, d), true);
            assert!(!s.contains(i18n::tr_locale("uk", MONTHS_EN[(m - 1) as usize])), "{s}");
            assert!(s.starts_with(|c: char| c.is_lowercase()), "{s}");
        }
        let _guard = crate::tests::LocaleTestGuard::acquire("uk");
        assert_eq!(format_selected_day_heading((2026, 12, 10), 2026), "четвер, 10 грудня");
        assert_eq!(format_selected_day_heading((2027, 12, 10), 2026), "п'ятниця, 10 грудня 2027 р.");
        assert!(today_time_and_full_date().1.ends_with(" р."));
    }

    #[test]
    fn test_clock_footer_widths_keep_the_calendars_link_whole() {
        let def = [92, 100, 96];
        // Everything fits the defaults.
        assert_eq!(fit_footer_widths([80, 90, 70], [70, 80, 60], def, 288, 40), def);
        // Full sizes fit: they share what is left.
        let w = fit_footer_widths([120, 104, 60], [100, 90, 50], def, 288, 40);
        assert_eq!(w.iter().sum::<i32>(), 288);
        assert!(w[0] >= 120 && w[1] >= 104 && w[2] >= 60, "{w:?}");
        // Only the small sizes fit: none below its small width, none above its full one.
        let (full, small) = ([150, 120, 80], [110, 95, 70]);
        let w = fit_footer_widths(full, small, def, 300, 40);
        assert_eq!(w.iter().sum::<i32>(), 300);
        for i in 0..3 {
            assert!(small[i] <= w[i] && w[i] <= full[i], "{w:?}");
        }
        // Not even the small sizes fit: the middle one keeps its small width.
        let w = fit_footer_widths([200, 120, 150], [180, 95, 130], def, 288, 40);
        assert_eq!(w.iter().sum::<i32>(), 288);
        assert_eq!(w[1], 95);
        assert!(w[0] >= 40 && w[2] >= 40, "{w:?}");
    }

    /// The clock flyout footer shows every label whole in English and Ukrainian at 100–200 %
    /// in both styles, and the Calendars link whole in every language. Also with wider UI
    /// fonts a user can pick, where the three labels no longer fit at their full size.
    #[test]
    fn test_clock_footer_labels_are_never_cut() {
        for family in [None, Some("DejaVu Sans"), Some("Noto Sans")] {
            let mut eng = TextEngine::new(family).map(|mut e| {
                e.set_mode(nfua_common_rs::text::TextMode::HardPixel);
                e
            });
            if eng.is_none() {
                return;
            }
            for meta in i18n::LOCALES {
                let loc = meta.code;
                if i18n::tr_locale(loc, "Calendars...") == "Calendars..." && loc != "en" {
                    continue;
                }
                let _guard = crate::tests::LocaleTestGuard::acquire(loc);
                let every_label = matches!(loc, "en" | "uk");
                let scales: &[f32] = if every_label { &[1.0, 1.25, 1.5, 1.75, 2.0] } else { &[1.0, 1.5, 2.0] };
                for style in [UiStyle::Classic, UiStyle::Modern] {
                    for &scale in scales {
                        let ctx = format!("{family:?} {loc} {style:?} {scale}");
                        let mut clk = ClockFlyoutPopup::new();
                        let (w, h) = clk.compute_size(None, scale, style);
                        clk.rect = [0, 0, w, h];
                        let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                        clk.draw(&mut surf, &mut eng, None, None, 1, scale, ThemeMode::Dark, None, (0x00, 0x78, 0xd7), style);
                        let full_pt = if style.is_modern() { 10.5 } else { 11.0 };
                        let rects = [clk.open_clock_rect, clk.calendars_rect, clk.settings_rect];
                        let labels = [i18n::tr("Open Clock"), i18n::tr("Calendars..."), i18n::tr("Date & time")];
                        assert!(rects[0][0] + rects[0][2] < rects[1][0], "{ctx}");
                        assert!(rects[1][0] + rects[1][2] < rects[2][0], "{ctx}");
                        assert!(rects[2][0] + rects[2][2] <= w, "{ctx}");
                        for i in 0..3 {
                            if i != 1 && !every_label {
                                continue;
                            }
                            let pt = footer_label_pt(&mut eng, labels[i], full_pt, rects[i][2], scale);
                            let tw = eng.as_mut().map_or(0, |e| e.measure_width(labels[i], pt, scale, FontRole::UiRegular));
                            assert!(tw <= rects[i][2] - 2, "{ctx}: {:?} {tw} px in {}", labels[i], rects[i][2]);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_noise_filter_input_and_unnamed_apps_read_in_ukrainian() {
        use nfua_common_rs::pulse::fake::FakeState;
        let _guard = crate::tests::LocaleTestGuard::acquire("uk");
        let mut snap = sample_snapshot(0);
        let mut st = FakeState::default();
        st.add_source(5, micfx::Mode::Gate.source_node(), micfx::Mode::Gate.device_description(), 100, None);
        st.add_sink_input(70, "", "", 1, 50);
        st.sink_inputs[0].props = Default::default();
        snap.sources = st.sources;
        snap.sink_inputs = st.sink_inputs;
        let mut vol = VolumeFlyoutPopup::new();
        vol.set_snapshot(&snap, &Routes::new());
        assert_eq!(vol.sources[0].desc, micfx::Mode::Gate.device_label("uk"));
        assert_eq!(vol.streams[0].name, i18n::tr_locale("uk", "Application"));
    }
}
