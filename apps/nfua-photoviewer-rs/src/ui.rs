//! 1:1 pixel-faithful renderer, hit-testing, in-window overlays/modals, and dropdown menu
//! builders matching `nfua-photoviewer/ui.py`, `canvas.py`, `panels.py`, and `viewer.py`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use nfua_common_rs::context_menu::{MenuItem, MenuMark};
use nfua_common_rs::i18n;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::annotate::{
    render_annotations_overlay, AnnotSettings, AnnotSize, AnnotTool, Stroke, ANNOT_COLORS,
};
use crate::icons::{fill_aa_circle, fill_aa_rounded_rect, fill_rect_alpha, GlyphCache, GlyphKind};
use crate::media::{
    format_duration, is_video_path, mime_for_ext, CameraInfo, DecodedImage, HistogramData,
    ThumbCache, VideoInfo,
};
use crate::theme::{
    format_int_sep, format_local_datetime, format_pct, format_size_display,
    format_size_exact_display, Palette, Rgb, ViewerConfig, PT_TO_PX,
};
use crate::video::VideoHudState;

pub const TOP_BAR_H: i32 = 32;
pub const MARKUP_BAR_H: i32 = 38;
pub const BOTTOM_BAR_H: i32 = 54;
pub const FILMSTRIP_H: i32 = 86; // BOX_H (64) + 22
pub const INFO_PANEL_W: i32 = 300;
pub const NAV_MAX_DP: i32 = 168;
pub const VIDEO_BAR_H: i32 = 38;

fn tl(en: &'static str, uk: &'static str) -> &'static str {
    if i18n::current_locale() == "uk" {
        uk
    } else {
        en
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitAction {
    MenuFile,
    MenuOpen,
    MenuView,
    PercentMenu,
    ZoomSliderToggle,
    ToggleActualFit,
    Prev,
    PlaySlideshow,
    Next,
    RotateLeft,
    RotateRight,
    ToggleAnnotate,
    EditInPaint,
    Delete,
    AnnotTool(AnnotTool),
    AnnotColor(usize),
    AnnotSize(AnnotSize),
    AnnotUndo,
    AnnotRedo,
    AnnotClear,
    AnnotSave,
    PagePrev,
    PageNext,
    OverlayPrev,
    OverlayPlay,
    OverlayNext,
    OverlayExitFull,
    FilmstripItem(usize),
    InfoMapLink,
    ModalOk,
    ModalCancel,
    ModalDeleteConfirm,
    ModalSaveAll,
    ModalDiscard,
    VideoPlayPause,
    VideoMute,
}

#[derive(Debug, Clone, Copy)]
pub struct HitTarget {
    pub rect: Rect,
    pub action: HitAction,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalState {
    None,
    Properties { scroll_px: i32 },
    DeleteConfirm { filename: String },
    UnsavedAnnotations { count: usize },
    HelpAbout,
}

pub struct LayoutInfo {
    pub canvas_rect: Rect,
    pub info_rect: Option<Rect>,
    pub info_vscroll: Option<VScrollbar>,
    pub props_vscroll: Option<VScrollbar>,
    pub strip_rect: Option<Rect>,
    pub zoom_popup_rect: Option<Rect>,
    pub zoom_track_rect: Option<Rect>,
    pub nav_rect: Option<Rect>,
    pub video_seek_rect: Option<Rect>,
    pub video_vol_rect: Option<Rect>,
    pub missing_thumbs: Vec<PathBuf>,
    pub hits: Vec<HitTarget>,
}

pub struct ViewSnapshot<'a> {
    pub win_w: i32,
    pub win_h: i32,
    pub scale: f32,
    pub pal: &'a Palette,
    pub dark_pal: &'a Palette,
    pub cfg: &'a ViewerConfig,
    pub files: &'a [PathBuf],
    pub index: usize,
    pub current_path: Option<&'a Path>,
    pub image: Option<&'a DecodedImage>,
    pub camera: &'a CameraInfo,
    pub video_hud: Option<VideoHudState>,
    pub video_info: Option<&'a VideoInfo>,
    pub loading: bool,
    pub error_msg: Option<(&'a str, &'a str)>,
    pub is_fit: bool,
    pub eff_zoom: f32,
    pub fit_scale: f32,
    pub min_zoom: f32,
    pub max_zoom: f32,
    pub cx: f32,
    pub cy: f32,
    pub fullscreen: bool,
    pub slideshow: bool,
    pub slide_paused: bool,
    pub show_overlay: bool,
    pub show_nav: bool,
    pub zoom_popup_open: bool,
    pub toast: Option<&'a str>,
    pub hover_action: Option<HitAction>,
    pub press_action: Option<HitAction>,
    pub strip_offset_dp: f32,
    pub info_scroll_px: i32,
    pub modal: &'a ModalState,
    pub can_paint: bool,
    pub modern_ui: bool,
    pub annotate_mode: bool,
    pub annot_settings: &'a AnnotSettings,
    pub current_strokes: &'a [Stroke],
    pub active_stroke: Option<&'a Stroke>,
    pub current_dirty: bool,
    pub current_can_undo: bool,
    pub current_can_redo: bool,
    pub current_can_save: bool,
    pub dirty_files: &'a HashSet<PathBuf>,
}

#[inline]
pub fn dp(v: i32, scale: f32) -> i32 {
    (v as f32 * scale).round() as i32
}

#[inline]
pub fn dpf(v: f32, scale: f32) -> f32 {
    v * scale
}

pub fn compute_canvas_rect(
    win_w: i32,
    win_h: i32,
    scale: f32,
    fullscreen: bool,
    info_panel: bool,
    filmstrip: bool,
    markup_bar: bool,
) -> Rect {
    if fullscreen {
        return Rect {
            x: 0,
            y: 0,
            w: win_w.max(1),
            h: win_h.max(1),
        };
    }
    let top_h = dp(TOP_BAR_H, scale) + if markup_bar { dp(MARKUP_BAR_H, scale) } else { 0 };
    let bot_h = dp(BOTTOM_BAR_H, scale);
    let strip_h = if filmstrip { dp(FILMSTRIP_H, scale) } else { 0 };
    let info_w = if info_panel {
        dp(INFO_PANEL_W, scale).min((win_w / 2).max(0))
    } else {
        0
    };
    Rect {
        x: 0,
        y: top_h,
        w: (win_w - info_w).max(1),
        h: (win_h - top_h - bot_h - strip_h).max(1),
    }
}

/// Exact child-window viewport for embedded `mpv --wid` video playback, leaving space at the
/// bottom of `canvas` for the integrated video transport bar when controls are visible.
pub fn compute_video_viewport(canvas: Rect, scale: f32, show_controls: bool) -> Rect {
    let ctrl_h = if show_controls {
        dp(VIDEO_BAR_H, scale)
    } else {
        0
    };
    Rect {
        x: canvas.x,
        y: canvas.y,
        w: canvas.w.max(2),
        h: (canvas.h - ctrl_h).max(2),
    }
}

/// Top-left corner `(x0, y0)` of image in device pixels relative to `canvas_rect` origin.
pub fn image_origin(
    canvas: Rect,
    img_w: u32,
    img_h: u32,
    is_fit: bool,
    eff_zoom: f32,
    cx: f32,
    cy: f32,
) -> (f32, f32) {
    let vw = canvas.w as f32;
    let vh = canvas.h as f32;
    let disp_w = img_w as f32 * eff_zoom;
    let disp_h = img_h as f32 * eff_zoom;
    if is_fit {
        (
            ((vw - disp_w.round()) / 2.0).floor(),
            ((vh - disp_h.round()) / 2.0).floor(),
        )
    } else {
        ((vw * 0.5 - cx * eff_zoom).round(), (vh * 0.5 - cy * eff_zoom).round())
    }
}

pub fn render_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    glyphs: &mut GlyphCache,
    thumbs: &ThumbCache,
    v: &ViewSnapshot<'_>,
) -> LayoutInfo {
    let scale = v.scale;
    let w = v.win_w.max(1);
    let h = v.win_h.max(1);
    let pal = v.pal;
    let dk = v.dark_pal;
    let mut hits: Vec<HitTarget> = Vec::with_capacity(32);

    let show_markup_bar = v.annotate_mode && v.video_hud.is_none();
    let canvas_rect = compute_canvas_rect(
        w,
        h,
        scale,
        v.fullscreen,
        v.cfg.info_panel,
        v.cfg.filmstrip,
        show_markup_bar,
    );

    let bg_col = if v.fullscreen || v.slideshow {
        pal.full
    } else {
        pal.bg
    };
    surf.clear(bg_col);

    // 1. Canvas image / video / loading / message
    let mut nav_rect: Option<Rect> = None;
    let mut video_seek_rect: Option<Rect> = None;
    let mut video_vol_rect: Option<Rect> = None;
    if let Some(vh) = v.video_hud {
        let show_vbar = !v.fullscreen || v.show_overlay;
        let vp = compute_video_viewport(canvas_rect, scale, show_vbar);
        surf.fill_rect(vp.x, vp.y, vp.w, vp.h, pal.full);
        if show_vbar {
            let vbar = Rect {
                x: canvas_rect.x,
                y: vp.y + vp.h,
                w: canvas_rect.w,
                h: (canvas_rect.y + canvas_rect.h - (vp.y + vp.h)).max(0),
            };
            if vbar.h > 8 {
                let (sr, vr) = draw_video_bar(surf, text, glyphs, vbar, vh, v, &mut hits);
                video_seek_rect = sr;
                video_vol_rect = vr;
            }
        }
    } else if let Some(img) = v.image {
        blit_image(surf, canvas_rect, img, v);
        if !v.current_strokes.is_empty() || v.active_stroke.is_some() {
            let (ox_rel, oy_rel) =
                image_origin(canvas_rect, img.w, img.h, v.is_fit, v.eff_zoom, v.cx, v.cy);
            render_annotations_overlay(
                surf,
                canvas_rect,
                img.w,
                img.h,
                canvas_rect.x as f32 + ox_rel,
                canvas_rect.y as f32 + oy_rel,
                v.eff_zoom,
                v.current_strokes,
                v.active_stroke,
            );
        }
        if v.show_nav && !v.slideshow && !v.is_fit {
            let disp_w = img.w as f32 * v.eff_zoom;
            let disp_h = img.h as f32 * v.eff_zoom;
            if disp_w > canvas_rect.w as f32 + 0.5 || disp_h > canvas_rect.h as f32 + 0.5 {
                nav_rect = Some(draw_minimap(surf, canvas_rect, img, v));
            }
        }
    } else if v.loading {
        let f_load = 10.0 * PT_TO_PX;
        let msg = i18n::tr("Loading...");
        let tw = text.measure_width(msg, f_load, scale, FontRole::UiRegular);
        let (asc, _, lh) = text.line_metrics(f_load, scale, FontRole::UiRegular);
        let tx = canvas_rect.x + (canvas_rect.w - tw) / 2;
        let ty = canvas_rect.y + (canvas_rect.h - lh) / 2 + asc;
        let msg_pal = if v.fullscreen { dk } else { pal };
        surf.draw_text(text, tx, ty, canvas_rect.x + canvas_rect.w, msg, f_load, scale, FontRole::UiRegular, msg_pal.dim);
    } else if let Some((title, detail)) = v.error_msg {
        let msg_pal = if v.fullscreen { dk } else { pal };
        draw_message_screen(surf, text, glyphs, canvas_rect, title, detail, scale, msg_pal);
    }

    // 2. Toast bubble over canvas (always dark chrome)
    if let Some(msg) = v.toast {
        draw_toast(surf, text, canvas_rect, msg, scale);
    }

    // 3. Fullscreen floating OverlayBar (always dark chrome `DK`; omitted when video bar is shown)
    if v.fullscreen && v.show_overlay && v.video_hud.is_none() {
        draw_overlay_bar(surf, glyphs, canvas_rect, v, dk, &mut hits);
        if v.annotate_mode {
            let mh = dp(MARKUP_BAR_H, scale);
            let bar_r = Rect {
                x: canvas_rect.x,
                y: canvas_rect.y + dp(12, scale),
                w: canvas_rect.w,
                h: mh,
            };
            draw_markup_bar(surf, text, glyphs, bar_r, dk, true, v, &mut hits);
        }
    }

    // 4. Non-fullscreen chrome: TopBar, optional MarkupBar, InfoPanel, Filmstrip, BottomBar
    let mut info_rect = None;
    let mut info_vscroll = None;
    let mut props_vscroll = None;
    let mut strip_rect = None;
    let mut zoom_btn_rect: Option<Rect> = None;
    let mut missing_thumbs: Vec<PathBuf> = Vec::new();

    if !v.fullscreen {
        draw_top_bar(surf, text, glyphs, w, scale, pal, v.hover_action, v.press_action, &mut hits);

        if show_markup_bar {
            let bar_r = Rect {
                x: 0,
                y: dp(TOP_BAR_H, scale),
                w,
                h: dp(MARKUP_BAR_H, scale),
            };
            draw_markup_bar(surf, text, glyphs, bar_r, pal, false, v, &mut hits);
        }

        if v.cfg.info_panel {
            let ir = Rect {
                x: canvas_rect.x + canvas_rect.w,
                y: canvas_rect.y,
                w: (w - canvas_rect.w).max(0),
                h: canvas_rect.h,
            };
            if ir.w > 20 && ir.h > 20 {
                info_vscroll = draw_info_panel(surf, text, ir, v, &mut hits);
                info_rect = Some(ir);
            }
        }

        if v.cfg.filmstrip {
            let bot_h = dp(BOTTOM_BAR_H, scale);
            let sh = dp(FILMSTRIP_H, scale);
            let sr = Rect {
                x: 0,
                y: h - bot_h - sh,
                w,
                h: sh,
            };
            draw_filmstrip(surf, glyphs, thumbs, sr, v, &mut hits, &mut missing_thumbs);
            strip_rect = Some(sr);
        }

        zoom_btn_rect = draw_bottom_bar(surf, text, glyphs, w, h, scale, v, &mut hits);
    }

    // 5. Zoom vertical slider popup (when open)
    let mut zoom_popup_rect = None;
    let mut zoom_track_rect = None;
    if v.zoom_popup_open && !v.fullscreen && v.image.is_some() {
        if let Some(zb) = zoom_btn_rect {
            let (pr, tr) = draw_zoom_popup(surf, text, zb, w, v);
            zoom_popup_rect = Some(pr);
            zoom_track_rect = Some(tr);
        }
    }

    // 6. Active Modal Dialog (Properties / Delete Confirm / Help & About)
    match v.modal {
        ModalState::None => {}
        ModalState::Properties { scroll_px } => {
            hits.clear();
            props_vscroll = draw_properties_modal(surf, text, w, h, scale, v, *scroll_px, &mut hits);
        }
        ModalState::DeleteConfirm { filename } => {
            hits.clear();
            draw_delete_confirm_modal(surf, text, w, h, scale, pal, filename, v.hover_action, &mut hits);
        }
        ModalState::UnsavedAnnotations { count } => {
            hits.clear();
            draw_unsaved_annotations_modal(surf, text, w, h, scale, pal, *count, v.hover_action, &mut hits);
        }
        ModalState::HelpAbout => {
            hits.clear();
            draw_help_about_modal(surf, text, w, h, scale, pal, v.hover_action, &mut hits);
        }
    }

    LayoutInfo {
        canvas_rect,
        info_rect,
        info_vscroll,
        props_vscroll,
        strip_rect,
        zoom_popup_rect,
        zoom_track_rect,
        nav_rect,
        video_seek_rect,
        video_vol_rect,
        missing_thumbs,
        hits,
    }
}

// ---------------------------------------------------------------------------
// Top Bar (`32dp`: File ▾, Open ▾, View ▾)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_top_bar(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    glyphs: &mut GlyphCache,
    w: i32,
    scale: f32,
    pal: &Palette,
    hover: Option<HitAction>,
    press: Option<HitAction>,
    hits: &mut Vec<HitTarget>,
) {
    let bar_h = dp(TOP_BAR_H, scale);
    let line_h = dp(1, scale).max(1);
    surf.fill_rect(0, 0, w, bar_h, pal.bar);
    surf.fill_rect(0, bar_h - line_h, w, line_h, pal.line);

    let font_px = 9.0 * PT_TO_PX;
    let btn_h = dp(26, scale);
    let btn_y = dp(3, scale);
    let mut bx = dp(6, scale);
    let gap = dp(2, scale);
    let chev_sz = dp(8, scale).max(6) as u32;

    for (label, act) in [
        (i18n::tr("File"), HitAction::MenuFile),
        (i18n::tr("Open"), HitAction::MenuOpen),
        (i18n::tr("View"), HitAction::MenuView),
    ] {
        let tw = text.measure_width(label, font_px, scale, FontRole::UiRegular);
        let bw = tw + dp(30, scale);
        let rect = Rect {
            x: bx,
            y: btn_y,
            w: bw,
            h: btn_h,
        };
        if press == Some(act) {
            surf.fill_rect(rect.x, rect.y, rect.w, rect.h, pal.press);
        } else if hover == Some(act) {
            surf.fill_rect(rect.x, rect.y, rect.w, rect.h, pal.hover);
        }
        let tx = rect.x + dp(9, scale);
        let ty = text.optical_baseline_y(rect.y, rect.h, font_px, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            tx,
            ty,
            rect.x + rect.w,
            label,
            font_px,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        let cx = (tx + tw) as f32 + dpf(10.0, scale);
        let cy = rect.y as f32 + rect.h as f32 * 0.5 + dpf(0.5, scale);
        glyphs.draw_centered(surf, GlyphKind::ChevronDown, cx, cy, chev_sz, pal.dim);
        hits.push(HitTarget {
            rect,
            action: act,
            enabled: true,
        });
        bx += bw + gap;
    }
}

// ---------------------------------------------------------------------------
// Toggleable Markup / Highlight Toolbar (`38dp`, docked or fullscreen floating)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_markup_bar(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    glyphs: &mut GlyphCache,
    bar: Rect,
    pal: &Palette,
    floating: bool,
    v: &ViewSnapshot<'_>,
    hits: &mut Vec<HitTarget>,
) {
    let scale = v.scale;
    let bdr1 = dp(1, scale).max(1);
    let bdr2 = dp(2, scale).max(1);
    let radius = if v.modern_ui { dpf(4.0, scale) } else { 0.0 };
    let font_px = 8.5 * PT_TO_PX;

    let tool_w = dp(30, scale);
    let btn_h = dp(28, scale);
    let gap = dp(3, scale);
    let sep_w = dp(11, scale);
    let sep_h = dp(20, scale);
    let swatch_cell = dp(24, scale);
    let swatch_sz = dp(16, scale);
    let size_w = dp(26, scale);
    let size_h = dp(26, scale);
    let act_icon_w = dp(28, scale);
    let g15 = dp(15, scale).max(10) as u32;
    let g14 = dp(14, scale).max(10) as u32;

    let clear_lbl = i18n::tr("Clear");
    let save_lbl = i18n::tr("Save");
    let clear_tw = text.measure_width(clear_lbl, font_px, scale, FontRole::UiRegular);
    let save_tw = text.measure_width(save_lbl, font_px, scale, FontRole::UiBold);
    let clear_w = (clear_tw + dp(16, scale)).max(dp(46, scale));
    let save_w = (save_tw + g14 as i32 + dp(22, scale)).max(dp(68, scale));

    let tools_w = tool_w * 5 + gap * 4;
    let colors_w = swatch_cell * (ANNOT_COLORS.len() as i32) + dp(2, scale) * (ANNOT_COLORS.len() as i32 - 1);
    let sizes_w = size_w * 3 + dp(2, scale) * 2;
    let acts_w = act_icon_w * 2 + gap * 2 + clear_w + dp(6, scale) + save_w;
    let total_w = tools_w + sep_w + colors_w + sep_w + sizes_w + sep_w + acts_w + dp(12, scale) * 2;

    let (strip_x, strip_w) = if floating {
        let fw = total_w.min(bar.w - dp(16, scale)).max(dp(260, scale));
        let fx = bar.x + (bar.w - fw) / 2;
        if v.modern_ui {
            fill_aa_rounded_rect(surf, fx, bar.y, fw, bar.h, dpf(6.0, scale), (28, 28, 28), 232.0 / 255.0);
        } else {
            fill_rect_alpha(surf, fx, bar.y, fw, bar.h, (28, 28, 28), 235);
            surf.stroke_rect(fx, bar.y, fw, bar.h, bdr1, pal.line);
        }
        (fx, fw)
    } else {
        surf.fill_rect(bar.x, bar.y, bar.w, bar.h, pal.bar);
        surf.fill_rect(bar.x, bar.y + bar.h - bdr1, bar.w, bdr1, pal.line);
        (bar.x, bar.w)
    };

    let cy = bar.y + bar.h / 2;
    let inner_w = total_w - dp(24, scale);
    let mut x = if inner_w + dp(16, scale) <= strip_w {
        strip_x + (strip_w - inner_w) / 2
    } else {
        strip_x + dp(8, scale)
    };
    let max_x = strip_x + strip_w - dp(6, scale);
    let have_img = v.image.is_some();

    let draw_pill_bg = |surf: &mut ShmSurface, r: Rect, active: bool, hovered: bool, pressed: bool| {
        if active {
            if radius > 0.5 {
                fill_aa_rounded_rect(surf, r.x, r.y, r.w, r.h, radius, pal.accent, 0.24);
            } else {
                fill_rect_alpha(surf, r.x, r.y, r.w, r.h, pal.accent, 58);
            }
            surf.stroke_rect(r.x, r.y, r.w, r.h, bdr1, pal.accent);
        } else if pressed {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.press);
        } else if hovered {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.hover);
        }
    };

    // 1. Drawing tools: Highlighter, Pen, Arrow, Rect, Eraser
    let tool_defs = [
        (AnnotTool::Highlighter, GlyphKind::Highlighter),
        (AnnotTool::Pen, GlyphKind::Pen),
        (AnnotTool::Arrow, GlyphKind::Arrow),
        (AnnotTool::Rect, GlyphKind::RectShape),
        (AnnotTool::Eraser, GlyphKind::Eraser),
    ];
    for (idx, (tool, glyph)) in tool_defs.iter().enumerate() {
        let r = Rect {
            x,
            y: cy - btn_h / 2,
            w: tool_w,
            h: btn_h,
        };
        if r.x + r.w <= max_x {
            let act = HitAction::AnnotTool(*tool);
            let active = v.annot_settings.tool == *tool;
            let hov = v.hover_action == Some(act);
            let prs = v.press_action == Some(act);
            draw_pill_bg(surf, r, active && have_img, hov && have_img, prs && have_img);
            let fg = if !have_img {
                pal.off
            } else if active {
                pal.accent
            } else {
                pal.text
            };
            glyphs.draw_centered(
                surf,
                *glyph,
                r.x as f32 + r.w as f32 * 0.5,
                r.y as f32 + r.h as f32 * 0.5,
                g15,
                fg,
            );
            hits.push(HitTarget {
                rect: r,
                action: act,
                enabled: have_img,
            });
        }
        x += tool_w + if idx + 1 < tool_defs.len() { gap } else { 0 };
    }

    // Separator
    if x + sep_w <= max_x {
        draw_sep(surf, x, cy - sep_h / 2, sep_h, scale, pal.sep);
    }
    x += sep_w;

    // 2. Color swatches
    let active_col_idx = v.annot_settings.active_color_idx();
    let colors_enabled = have_img && v.annot_settings.tool != AnnotTool::Eraser;
    for (ci, &col) in ANNOT_COLORS.iter().enumerate() {
        let r = Rect {
            x,
            y: cy - btn_h / 2,
            w: swatch_cell,
            h: btn_h,
        };
        if r.x + r.w <= max_x {
            let act = HitAction::AnnotColor(ci);
            let is_sel = colors_enabled && active_col_idx == ci;
            if colors_enabled && v.hover_action == Some(act) && !is_sel {
                surf.fill_rect(r.x, r.y, r.w, r.h, pal.hover);
            }
            let sx = r.x + (r.w - swatch_sz) / 2;
            let sy = r.y + (r.h - swatch_sz) / 2;
            let draw_col = if colors_enabled { col } else { pal.off };
            if is_sel {
                let outer = dp(3, scale).max(2);
                surf.stroke_rect(
                    sx - outer,
                    sy - outer,
                    swatch_sz + outer * 2,
                    swatch_sz + outer * 2,
                    bdr2,
                    pal.accent,
                );
            }
            surf.fill_rect(sx, sy, swatch_sz, swatch_sz, draw_col);
            // Crisp contrast rim so white on light theme and black on dark theme stand out cleanly
            let rim = if pal.dark { (0x9a, 0x9a, 0x9a) } else { (0x66, 0x66, 0x66) };
            surf.stroke_rect(sx, sy, swatch_sz, swatch_sz, bdr1, rim);
            hits.push(HitTarget {
                rect: r,
                action: act,
                enabled: colors_enabled,
            });
        }
        x += swatch_cell + if ci + 1 < ANNOT_COLORS.len() { dp(2, scale) } else { 0 };
    }

    // Separator
    if x + sep_w <= max_x {
        draw_sep(surf, x, cy - sep_h / 2, sep_h, scale, pal.sep);
    }
    x += sep_w;

    // 3. Thickness presets: S / M / L
    let sizes = [AnnotSize::Small, AnnotSize::Medium, AnnotSize::Large];
    for (si, &sz) in sizes.iter().enumerate() {
        let r = Rect {
            x,
            y: cy - size_h / 2,
            w: size_w,
            h: size_h,
        };
        if r.x + r.w <= max_x {
            let act = HitAction::AnnotSize(sz);
            let active = v.annot_settings.size == sz;
            let hov = v.hover_action == Some(act);
            let prs = v.press_action == Some(act);
            draw_pill_bg(surf, r, active && have_img, hov && have_img, prs && have_img);
            let lbl = sz.label();
            let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
            let tw = text.measure_width(lbl, font_px, scale, role);
            let fg = if !have_img {
                pal.off
            } else if active {
                pal.accent
            } else {
                pal.text
            };
            let ty = text.optical_baseline_y(r.y, r.h, font_px, scale, role);
            surf.draw_text(
                text,
                r.x + (r.w - tw) / 2,
                ty,
                r.x + r.w,
                lbl,
                font_px,
                scale,
                role,
                fg,
            );
            hits.push(HitTarget {
                rect: r,
                action: act,
                enabled: have_img,
            });
        }
        x += size_w + if si + 1 < sizes.len() { dp(2, scale) } else { 0 };
    }

    // Separator
    if x + sep_w <= max_x {
        draw_sep(surf, x, cy - sep_h / 2, sep_h, scale, pal.sep);
    }
    x += sep_w;

    // 4. Undo / Redo / Clear / Save actions
    let undo_r = Rect {
        x,
        y: cy - btn_h / 2,
        w: act_icon_w,
        h: btn_h,
    };
    if undo_r.x + undo_r.w <= max_x {
        draw_glyph_btn(
            surf,
            glyphs,
            undo_r,
            GlyphKind::Undo,
            g15,
            HitAction::AnnotUndo,
            v.current_can_undo,
            pal.text,
            v.hover_action,
            v.press_action,
            pal,
            hits,
        );
    }
    x += act_icon_w + gap;

    let redo_r = Rect {
        x,
        y: cy - btn_h / 2,
        w: act_icon_w,
        h: btn_h,
    };
    if redo_r.x + redo_r.w <= max_x {
        draw_glyph_btn(
            surf,
            glyphs,
            redo_r,
            GlyphKind::Redo,
            g15,
            HitAction::AnnotRedo,
            v.current_can_redo,
            pal.text,
            v.hover_action,
            v.press_action,
            pal,
            hits,
        );
    }
    x += act_icon_w + gap;

    let clear_r = Rect {
        x,
        y: cy - btn_h / 2,
        w: clear_w,
        h: btn_h,
    };
    if clear_r.x + clear_r.w <= max_x {
        let clear_en = v.current_dirty;
        draw_flat_bg(
            surf,
            clear_r,
            HitAction::AnnotClear,
            clear_en,
            v.hover_action,
            v.press_action,
            pal,
        );
        let clear_ty = text.optical_baseline_y(clear_r.y, clear_r.h, font_px, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            clear_r.x + (clear_r.w - clear_tw) / 2,
            clear_ty,
            clear_r.x + clear_r.w,
            clear_lbl,
            font_px,
            scale,
            FontRole::UiRegular,
            if clear_en { pal.text } else { pal.off },
        );
        hits.push(HitTarget {
            rect: clear_r,
            action: HitAction::AnnotClear,
            enabled: clear_en,
        });
    }
    x += clear_w + dp(6, scale);

    let save_r = Rect {
        x,
        y: cy - btn_h / 2,
        w: save_w,
        h: btn_h,
    };
    if save_r.x + save_r.w <= max_x {
        let save_en = v.current_dirty && v.current_can_save;
        let hov = v.hover_action == Some(HitAction::AnnotSave);
        let prs = v.press_action == Some(HitAction::AnnotSave);
        let bg = if save_en {
            if prs {
                pal.accent_lo
            } else if hov {
                pal.accent_hi
            } else {
                pal.accent
            }
        } else {
            pal.btn
        };
        let fg = if save_en { pal.on_accent } else { pal.off };
        if radius > 0.5 {
            fill_aa_rounded_rect(surf, save_r.x, save_r.y, save_r.w, save_r.h, radius, bg, 1.0);
        } else {
            surf.fill_rect(save_r.x, save_r.y, save_r.w, save_r.h, bg);
        }
        if !save_en {
            surf.stroke_rect(save_r.x, save_r.y, save_r.w, save_r.h, bdr1, pal.line);
        }
        let icon_gap = dp(5, scale);
        let content_w = g14 as i32 + icon_gap + save_tw;
        let cx0 = save_r.x + (save_r.w - content_w) / 2;
        glyphs.draw_centered(
            surf,
            GlyphKind::Save,
            cx0 as f32 + g14 as f32 * 0.5,
            save_r.y as f32 + save_r.h as f32 * 0.5,
            g14,
            fg,
        );
        let save_ty = text.optical_baseline_y(save_r.y, save_r.h, font_px, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            cx0 + g14 as i32 + icon_gap,
            save_ty,
            save_r.x + save_r.w,
            save_lbl,
            font_px,
            scale,
            FontRole::UiBold,
            fg,
        );
        hits.push(HitTarget {
            rect: save_r,
            action: HitAction::AnnotSave,
            enabled: v.current_dirty,
        });
    }
}

// ---------------------------------------------------------------------------
// Bottom Bar (`54dp`: centered classic controls + PageBox + right index)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_bottom_bar(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    glyphs: &mut GlyphCache,
    w: i32,
    h: i32,
    scale: f32,
    v: &ViewSnapshot<'_>,
    hits: &mut Vec<HitTarget>,
) -> Option<Rect> {
    let pal = v.pal;
    let bar_h = dp(BOTTOM_BAR_H, scale);
    let bar_y = h - bar_h;
    let line_h = dp(1, scale).max(1);
    surf.fill_rect(0, bar_y, w, bar_h, pal.bar);
    surf.fill_rect(0, bar_y, w, line_h, pal.line);

    let ok = v.image.is_some();
    let have = v.current_path.is_some() && !v.files.is_empty();
    let many = v.files.len() > 1;
    let can_actual = ok && !(v.is_fit && (v.fit_scale - 1.0).abs() < 1e-4);

    let font_px = 9.0 * PT_TO_PX;
    let pct_w = text.measure_width("1600%", font_px, scale, FontRole::UiRegular) + dp(30, scale);
    let btn_sz = dp(36, scale);
    let play_sz = dp(42, scale);
    let sep_w = dp(13, scale);
    let sep_h = dp(22, scale);
    let gap = dp(4, scale);
    let g16 = dp(16, scale).max(10) as u32;
    let g17 = dp(17, scale).max(10) as u32;
    let g15 = dp(15, scale).max(10) as u32;
    let chev_sz = dp(8, scale).max(6) as u32;

    // Exact 14-widget centered group (classic controls + Annotate/Highlight toggle)
    let widths = [
        pct_w,   // 0: percent
        btn_sz,  // 1: zoom
        btn_sz,  // 2: actual/fit
        sep_w,   // 3: sep
        btn_sz,  // 4: prev
        play_sz, // 5: play (round)
        btn_sz,  // 6: next
        sep_w,   // 7: sep
        btn_sz,  // 8: rot_l
        btn_sz,  // 9: rot_r
        btn_sz,  // 10: annotate / highlight
        btn_sz,  // 11: edit in paint
        sep_w,   // 12: sep
        btn_sz,  // 13: delete
    ];
    let group_w: i32 = widths.iter().sum::<i32>() + gap * (widths.len() as i32 - 1);
    let mut x = (w - group_w) / 2;
    let cy_bar = bar_y + bar_h / 2;

    // 0: PercentButton
    let pct_rect = Rect {
        x,
        y: cy_bar - btn_sz / 2,
        w: pct_w,
        h: btn_sz,
    };
    draw_flat_bg(surf, pct_rect, HitAction::PercentMenu, ok, v.hover_action, v.press_action, pal);
    if ok {
        let label = format_pct(v.eff_zoom);
        let tw = text.measure_width(&label, font_px, scale, FontRole::UiRegular);
        let area_w = pct_rect.w - dp(12, scale);
        let tx = pct_rect.x + (area_w - tw) / 2;
        let ty = text.optical_baseline_y(pct_rect.y, pct_rect.h, font_px, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            tx,
            ty,
            pct_rect.x + area_w,
            &label,
            font_px,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    glyphs.draw_centered(
        surf,
        GlyphKind::ChevronDown,
        (pct_rect.x + pct_rect.w) as f32 - dpf(13.0, scale),
        pct_rect.y as f32 + pct_rect.h as f32 * 0.5 + dpf(0.5, scale),
        chev_sz,
        if ok { pal.dim } else { pal.off },
    );
    hits.push(HitTarget {
        rect: pct_rect,
        action: HitAction::PercentMenu,
        enabled: ok,
    });
    x += pct_w + gap;

    // 1: Zoom magnifier
    let zoom_rect = Rect {
        x,
        y: cy_bar - btn_sz / 2,
        w: btn_sz,
        h: btn_sz,
    };
    draw_glyph_btn(surf, glyphs, zoom_rect, GlyphKind::Zoom, g16, HitAction::ZoomSliderToggle, ok, pal.text, v.hover_action, v.press_action, pal, hits);
    x += btn_sz + gap;

    // 2: Actual / Fit
    let act_rect = Rect {
        x,
        y: cy_bar - btn_sz / 2,
        w: btn_sz,
        h: btn_sz,
    };
    let act_glyph = if !ok || v.is_fit {
        GlyphKind::ActualSize
    } else {
        GlyphKind::Fit
    };
    draw_glyph_btn(surf, glyphs, act_rect, act_glyph, g16, HitAction::ToggleActualFit, can_actual, pal.text, v.hover_action, v.press_action, pal, hits);
    x += btn_sz + gap;

    // 3: Separator
    draw_sep(surf, x, cy_bar - sep_h / 2, sep_h, scale, pal.sep);
    x += sep_w + gap;

    // 4: Prev
    let prev_rect = Rect {
        x,
        y: cy_bar - btn_sz / 2,
        w: btn_sz,
        h: btn_sz,
    };
    draw_glyph_btn(surf, glyphs, prev_rect, GlyphKind::Prev, g16, HitAction::Prev, many, pal.text, v.hover_action, v.press_action, pal, hits);
    x += btn_sz + gap;

    // 5: Round Play button
    let play_rect = Rect {
        x,
        y: cy_bar - play_sz / 2,
        w: play_sz,
        h: play_sz,
    };
    let play_en = !v.files.is_empty();
    let video_playing = v.video_hud.is_some_and(|vh| !vh.paused);
    let circle_col = if !play_en {
        pal.round_off
    } else if v.press_action == Some(HitAction::PlaySlideshow) {
        pal.accent_lo
    } else if v.hover_action == Some(HitAction::PlaySlideshow) {
        pal.accent_hi
    } else {
        pal.accent
    };
    let pr = (play_sz as f32 * 0.5) - dpf(1.0, scale);
    let pcx = play_rect.x as f32 + play_rect.w as f32 * 0.5;
    let pcy = play_rect.y as f32 + play_rect.h as f32 * 0.5;
    fill_aa_circle(surf, pcx, pcy, pr, circle_col, 1.0);
    let play_glyph = if video_playing {
        GlyphKind::Pause
    } else {
        GlyphKind::Play
    };
    let play_xshift = if video_playing { 0.0 } else { dpf(1.5, scale) };
    glyphs.draw_centered(
        surf,
        play_glyph,
        pcx + play_xshift,
        pcy,
        g17,
        if play_en { pal.on_accent } else { pal.grey },
    );
    hits.push(HitTarget {
        rect: play_rect,
        action: HitAction::PlaySlideshow,
        enabled: play_en,
    });
    x += play_sz + gap;

    // 6: Next
    let next_rect = Rect {
        x,
        y: cy_bar - btn_sz / 2,
        w: btn_sz,
        h: btn_sz,
    };
    draw_glyph_btn(surf, glyphs, next_rect, GlyphKind::Next, g16, HitAction::Next, many, pal.text, v.hover_action, v.press_action, pal, hits);
    x += btn_sz + gap;

    // 7: Separator
    draw_sep(surf, x, cy_bar - sep_h / 2, sep_h, scale, pal.sep);
    x += sep_w + gap;

    // 8: Rotate Left
    let rot_l_rect = Rect {
        x,
        y: cy_bar - btn_sz / 2,
        w: btn_sz,
        h: btn_sz,
    };
    draw_glyph_btn(surf, glyphs, rot_l_rect, GlyphKind::RotL, g16, HitAction::RotateLeft, ok, pal.text, v.hover_action, v.press_action, pal, hits);
    x += btn_sz + gap;

    // 9: Rotate Right
    let rot_r_rect = Rect {
        x,
        y: cy_bar - btn_sz / 2,
        w: btn_sz,
        h: btn_sz,
    };
    draw_glyph_btn(surf, glyphs, rot_r_rect, GlyphKind::RotR, g16, HitAction::RotateRight, ok, pal.text, v.hover_action, v.press_action, pal, hits);
    x += btn_sz + gap;

    // 10: Annotate / Highlight toggle
    let annot_rect = Rect {
        x,
        y: cy_bar - btn_sz / 2,
        w: btn_sz,
        h: btn_sz,
    };
    let annot_en = ok && v.video_hud.is_none();
    if v.annotate_mode && annot_en {
        if v.modern_ui {
            fill_aa_rounded_rect(
                surf,
                annot_rect.x,
                annot_rect.y,
                annot_rect.w,
                annot_rect.h,
                dpf(4.0, scale),
                pal.accent,
                0.24,
            );
        } else {
            fill_rect_alpha(
                surf,
                annot_rect.x,
                annot_rect.y,
                annot_rect.w,
                annot_rect.h,
                pal.accent,
                56,
            );
        }
        surf.stroke_rect(
            annot_rect.x,
            annot_rect.y,
            annot_rect.w,
            annot_rect.h,
            dp(1, scale).max(1),
            pal.accent,
        );
    }
    draw_glyph_btn(
        surf,
        glyphs,
        annot_rect,
        GlyphKind::Highlighter,
        g16,
        HitAction::ToggleAnnotate,
        annot_en,
        if v.annotate_mode && annot_en { pal.accent } else { pal.text },
        v.hover_action,
        v.press_action,
        pal,
        hits,
    );
    if v.current_dirty {
        let dot_r = dpf(3.2, scale).max(2.5);
        fill_aa_circle(
            surf,
            (annot_rect.x + annot_rect.w) as f32 - dpf(6.0, scale),
            annot_rect.y as f32 + dpf(6.0, scale),
            dot_r,
            (0xff, 0xd8, 0x00),
            1.0,
        );
    }
    x += btn_sz + gap;

    // 11: Edit in Paint
    let edit_rect = Rect {
        x,
        y: cy_bar - btn_sz / 2,
        w: btn_sz,
        h: btn_sz,
    };
    draw_glyph_btn(surf, glyphs, edit_rect, GlyphKind::Edit, g16, HitAction::EditInPaint, v.can_paint, pal.text, v.hover_action, v.press_action, pal, hits);
    x += btn_sz + gap;

    // 12: Separator
    draw_sep(surf, x, cy_bar - sep_h / 2, sep_h, scale, pal.sep);
    x += sep_w + gap;

    // 13: Delete (red X)
    let del_rect = Rect {
        x,
        y: cy_bar - btn_sz / 2,
        w: btn_sz,
        h: btn_sz,
    };
    draw_glyph_btn(surf, glyphs, del_rect, GlyphKind::Delete, g15, HitAction::Delete, have, pal.red, v.hover_action, v.press_action, pal, hits);

    let group_right = del_rect.x + del_rect.w;

    // Optional left PageBox (for animated GIFs / multi-frame images when paused or browsing frames)
    if let Some(img) = v.image {
        if img.frames.len() > 1 {
            let ptxt = format!("{} / {}", img.cur_frame + 1, img.frames.len());
            let tw = text.measure_width(&ptxt, font_px, scale, FontRole::UiRegular);
            let arrow_w = dp(28, scale);
            let box_w = tw + arrow_w * 2 + dp(8, scale);
            let box_h = dp(32, scale);
            let bx = dp(10, scale);
            let by = cy_bar - box_h / 2;
            if bx + box_w + dp(12, scale) < (w - group_w) / 2 {
                let prev_p = Rect { x: bx, y: by, w: arrow_w, h: box_h };
                let next_p = Rect { x: bx + box_w - arrow_w, y: by, w: arrow_w, h: box_h };
                let g10 = dp(10, scale).max(6) as u32;
                draw_glyph_btn(surf, glyphs, prev_p, GlyphKind::ChevronLeft, g10, HitAction::PagePrev, img.cur_frame > 0, pal.text, v.hover_action, v.press_action, pal, hits);
                draw_glyph_btn(surf, glyphs, next_p, GlyphKind::ChevronRight, g10, HitAction::PageNext, img.cur_frame + 1 < img.frames.len(), pal.text, v.hover_action, v.press_action, pal, hits);
                let tx = bx + arrow_w + (box_w - arrow_w * 2 - tw) / 2;
                let ty = text.optical_baseline_y(by, box_h, font_px, scale, FontRole::UiRegular);
                surf.draw_text(text, tx, ty, next_p.x, &ptxt, font_px, scale, FontRole::UiRegular, pal.text);
            }
        }
    }

    // Right index text ("1 of 3")
    if !v.files.is_empty() && v.index < v.files.len() {
        let idx_txt = if i18n::current_locale() == "en" {
            format!("{} of {}", v.index + 1, v.files.len())
        } else {
            format!("{} / {}", v.index + 1, v.files.len())
        };
        let tw = text.measure_width(&idx_txt, font_px, scale, FontRole::UiRegular);
        let right = w - dp(14, scale);
        if right - tw > group_right + dp(20, scale) {
            let ty = text.optical_baseline_y(bar_y, bar_h, font_px, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                right - tw,
                ty,
                w,
                &idx_txt,
                font_px,
                scale,
                FontRole::UiRegular,
                pal.grey,
            );
        }
    }

    Some(zoom_rect)
}

fn draw_flat_bg(
    surf: &mut ShmSurface,
    r: Rect,
    act: HitAction,
    enabled: bool,
    hover: Option<HitAction>,
    press: Option<HitAction>,
    pal: &Palette,
) {
    if !enabled {
        return;
    }
    if press == Some(act) {
        surf.fill_rect(r.x, r.y, r.w, r.h, pal.press);
    } else if hover == Some(act) {
        surf.fill_rect(r.x, r.y, r.w, r.h, pal.hover);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_glyph_btn(
    surf: &mut ShmSurface,
    glyphs: &mut GlyphCache,
    r: Rect,
    kind: GlyphKind,
    size_px: u32,
    act: HitAction,
    enabled: bool,
    fg: Rgb,
    hover: Option<HitAction>,
    press: Option<HitAction>,
    pal: &Palette,
    hits: &mut Vec<HitTarget>,
) {
    draw_flat_bg(surf, r, act, enabled, hover, press, pal);
    let col = if enabled { fg } else { pal.off };
    glyphs.draw_centered(
        surf,
        kind,
        r.x as f32 + r.w as f32 * 0.5,
        r.y as f32 + r.h as f32 * 0.5,
        size_px,
        col,
    );
    hits.push(HitTarget {
        rect: r,
        action: act,
        enabled,
    });
}

fn draw_sep(surf: &mut ShmSurface, x: i32, y: i32, h: i32, scale: f32, col: Rgb) {
    let sx = x + dp(6, scale);
    let sw = dp(1, scale).max(1);
    surf.fill_rect(sx, y, sw, h, col);
}

// ---------------------------------------------------------------------------
// Integrated Video Playback Control Strip (38dp, shown under `mpv --wid`)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_video_bar(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    glyphs: &mut GlyphCache,
    bar: Rect,
    vh: VideoHudState,
    v: &ViewSnapshot<'_>,
    hits: &mut Vec<HitTarget>,
) -> (Option<Rect>, Option<Rect>) {
    let scale = v.scale;
    let pal = if v.fullscreen { v.dark_pal } else { v.pal };
    surf.fill_rect(bar.x, bar.y, bar.w, bar.h, pal.bar);
    surf.fill_rect(bar.x, bar.y, bar.w, dp(1, scale).max(1), pal.line);

    let pad_x = dp(10, scale);
    let btn_sz = dp(30, scale);
    let g14 = dp(14, scale).max(10) as u32;
    let cy = bar.y + bar.h / 2;
    let font_px = 8.5 * PT_TO_PX;

    // Play / Pause button
    let play_r = Rect {
        x: bar.x + pad_x,
        y: cy - btn_sz / 2,
        w: btn_sz,
        h: btn_sz,
    };
    let play_kind = if vh.paused {
        GlyphKind::Play
    } else {
        GlyphKind::Pause
    };
    draw_glyph_btn(
        surf,
        glyphs,
        play_r,
        play_kind,
        g14,
        HitAction::VideoPlayPause,
        true,
        pal.text,
        v.hover_action,
        v.press_action,
        pal,
        hits,
    );

    // Elapsed time
    let pos_str = format_duration(vh.pos_secs);
    let dur_str = format_duration(vh.duration_secs);
    let pos_w = text.measure_width(&pos_str, font_px, scale, FontRole::UiRegular);
    let dur_w = text.measure_width(&dur_str, font_px, scale, FontRole::UiRegular);
    let pos_x = play_r.x + play_r.w + dp(8, scale);
    let ty = text.optical_baseline_y(bar.y, bar.h, font_px, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        pos_x,
        ty,
        bar.x + bar.w,
        &pos_str,
        font_px,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );

    // Right side: Volume slider + Mute button + Duration label
    let vol_w = dp(76, scale);
    let vol_h = dp(18, scale);
    let vol_x = bar.x + bar.w - pad_x - vol_w;
    let vol_r = Rect {
        x: vol_x,
        y: cy - vol_h / 2,
        w: vol_w,
        h: vol_h,
    };
    let mute_r = Rect {
        x: vol_r.x - dp(6, scale) - btn_sz,
        y: cy - btn_sz / 2,
        w: btn_sz,
        h: btn_sz,
    };
    let dur_x = mute_r.x - dp(10, scale) - dur_w;

    // Seek track between pos_x + pos_w and dur_x
    let seek_x0 = pos_x + pos_w + dp(12, scale);
    let seek_x1 = dur_x - dp(12, scale);
    let mut seek_rect_out = None;
    if seek_x1 - seek_x0 >= dp(36, scale) {
        let track_h = dp(4, scale).max(2);
        let hit_h = dp(20, scale);
        let sr = Rect {
            x: seek_x0,
            y: cy - hit_h / 2,
            w: seek_x1 - seek_x0,
            h: hit_h,
        };
        surf.fill_rect(sr.x, cy - track_h / 2, sr.w, track_h, pal.sl_track);
        let frac = if vh.duration_secs > 0.05 {
            (vh.pos_secs / vh.duration_secs).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let fill_w = (sr.w as f32 * frac).round() as i32;
        if fill_w > 0 {
            surf.fill_rect(sr.x, cy - track_h / 2, fill_w, track_h, pal.accent);
        }
        let thumb_r = dpf(5.5, scale).max(4.0);
        fill_aa_circle(
            surf,
            sr.x as f32 + sr.w as f32 * frac,
            cy as f32,
            thumb_r,
            pal.accent,
            1.0,
        );
        seek_rect_out = Some(sr);
    }

    if dur_x > pos_x + pos_w + dp(4, scale) {
        surf.draw_text(
            text,
            dur_x,
            ty,
            mute_r.x,
            &dur_str,
            font_px,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
    }

    // Mute button
    let mut vol_rect_out = None;
    if mute_r.x > play_r.x + play_r.w + dp(4, scale) {
        let mkind = if vh.muted || vh.volume <= 0 {
            GlyphKind::VolumeMute
        } else {
            GlyphKind::VolumeOn
        };
        draw_glyph_btn(
            surf,
            glyphs,
            mute_r,
            mkind,
            g14,
            HitAction::VideoMute,
            true,
            pal.text,
            v.hover_action,
            v.press_action,
            pal,
            hits,
        );

        // Volume slider bar
        let track_h = dp(4, scale).max(2);
        surf.fill_rect(vol_r.x, cy - track_h / 2, vol_r.w, track_h, pal.sl_track);
        let vf = if vh.muted {
            0.0
        } else {
            (vh.volume.clamp(0, 100) as f32) / 100.0
        };
        let vfw = (vol_r.w as f32 * vf).round() as i32;
        if vfw > 0 {
            surf.fill_rect(vol_r.x, cy - track_h / 2, vfw, track_h, pal.accent);
        }
        fill_aa_circle(
            surf,
            vol_r.x as f32 + vol_r.w as f32 * vf,
            cy as f32,
            dpf(4.5, scale).max(3.5),
            pal.sl_thumb,
            1.0,
        );
        vol_rect_out = Some(vol_r);
    }

    (seek_rect_out, vol_rect_out)
}

// ---------------------------------------------------------------------------
// Fullscreen Floating OverlayBar (always uses `DK` dark palette!)
// ---------------------------------------------------------------------------

fn draw_overlay_bar(
    surf: &mut ShmSurface,
    glyphs: &mut GlyphCache,
    canvas: Rect,
    v: &ViewSnapshot<'_>,
    dk: &Palette,
    hits: &mut Vec<HitTarget>,
) {
    let scale = v.scale;
    let btn_sz = dp(36, scale);
    let play_sz = dp(42, scale);
    let sep_w = dp(13, scale);
    let sep_h = dp(22, scale);
    let pad_x = dp(12, scale);
    let pad_y = dp(6, scale);
    let gap = dp(6, scale);
    let g16 = dp(16, scale).max(10) as u32;
    let g17 = dp(17, scale).max(10) as u32;

    let ow = pad_x * 2 + btn_sz * 3 + play_sz + sep_w + gap * 4;
    let oh = pad_y * 2 + play_sz;
    let ox = canvas.x + (canvas.w - ow) / 2;
    let oy = canvas.y + canvas.h - oh - dp(28, scale);
    fill_aa_rounded_rect(surf, ox, oy, ow, oh, dpf(6.0, scale), (32, 32, 32), 225.0 / 255.0);

    let cy = oy + oh / 2;
    let mut x = ox + pad_x;
    let many = v.files.len() > 1;

    let prev_r = Rect { x, y: cy - btn_sz / 2, w: btn_sz, h: btn_sz };
    draw_glyph_btn(surf, glyphs, prev_r, GlyphKind::Prev, g16, HitAction::OverlayPrev, many, dk.text, v.hover_action, v.press_action, dk, hits);
    x += btn_sz + gap;

    let play_r = Rect { x, y: cy - play_sz / 2, w: play_sz, h: play_sz };
    let playing = v.slideshow && !v.slide_paused;
    let col = if v.press_action == Some(HitAction::OverlayPlay) {
        dk.accent_lo
    } else if v.hover_action == Some(HitAction::OverlayPlay) {
        dk.accent_hi
    } else {
        dk.accent
    };
    let pcx = play_r.x as f32 + play_r.w as f32 * 0.5;
    let pcy = play_r.y as f32 + play_r.h as f32 * 0.5;
    fill_aa_circle(surf, pcx, pcy, play_sz as f32 * 0.5 - dpf(1.0, scale), col, 1.0);
    let gkind = if playing { GlyphKind::Pause } else { GlyphKind::Play };
    let xshift = if playing { 0.0 } else { dpf(1.5, scale) };
    glyphs.draw_centered(surf, gkind, pcx + xshift, pcy, g17, dk.on_accent);
    hits.push(HitTarget {
        rect: play_r,
        action: HitAction::OverlayPlay,
        enabled: !v.files.is_empty(),
    });
    x += play_sz + gap;

    let next_r = Rect { x, y: cy - btn_sz / 2, w: btn_sz, h: btn_sz };
    draw_glyph_btn(surf, glyphs, next_r, GlyphKind::Next, g16, HitAction::OverlayNext, many, dk.text, v.hover_action, v.press_action, dk, hits);
    x += btn_sz + gap;

    draw_sep(surf, x, cy - sep_h / 2, sep_h, scale, dk.sep);
    x += sep_w + gap;

    let exit_r = Rect { x, y: cy - btn_sz / 2, w: btn_sz, h: btn_sz };
    draw_glyph_btn(surf, glyphs, exit_r, GlyphKind::Fit, g16, HitAction::OverlayExitFull, true, dk.text, v.hover_action, v.press_action, dk, hits);
}

// ---------------------------------------------------------------------------
// Image Blitter (Exact 1:1 / Crisp NN > 100% / Mipmapped Bilinear < 100%)
// ---------------------------------------------------------------------------

fn blit_image(surf: &mut ShmSurface, canvas: Rect, img: &DecodedImage, v: &ViewSnapshot<'_>) {
    if canvas.w <= 0 || canvas.h <= 0 || img.w == 0 || img.h == 0 {
        return;
    }
    let z = v.eff_zoom;
    let (ox_rel, oy_rel) = image_origin(canvas, img.w, img.h, v.is_fit, z, v.cx, v.cy);
    let ox = canvas.x as f32 + ox_rel;
    let oy = canvas.y as f32 + oy_rel;
    let disp_w = (img.w as f32 * z).round() as i32;
    let disp_h = (img.h as f32 * z).round() as i32;

    let x0 = (ox.round() as i32).max(canvas.x);
    let y0 = (oy.round() as i32).max(canvas.y);
    let x1 = (ox.round() as i32 + disp_w).min(canvas.x + canvas.w);
    let y1 = (oy.round() as i32 + disp_h).min(canvas.y + canvas.h);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let (src_w, src_h, src) = img.pick_source(z);
    let src_scale = src_w as f32 / img.w.max(1) as f32;
    let k = src_scale / z;
    let exact_one_to_one = (k - 1.0).abs() < 1e-3 && (z - 1.0).abs() < 1e-3;
    // Crisp nearest-neighbor when zoomed > 100%, smooth bilinear when zoomed out < 100%
    let use_nn = z >= 1.0;

    let cell_px = (8.0 * v.scale).round().max(8.0) as i32;
    let trans_mode = v.cfg.transparency.as_str();
    let chk_a = v.pal.chk_a;
    let chk_b = v.pal.chk_b;
    let sw = surf.width() as i32;
    let dst = surf.pixels_mut();
    let iw = src_w as i32;
    let ih = src_h as i32;
    let ox_i = ox.round() as i32;
    let oy_i = oy.round() as i32;

    let blend_alpha = |r: u32, g: u32, b: u32, a: u32, dx: i32, dy: i32| -> (u8, u8, u8) {
        let bg = match trans_mode {
            "dark" => (0x20u32, 0x20u32, 0x20u32),
            "light" => (0xf0u32, 0xf0u32, 0xf0u32),
            _ => {
                let cx_cell = (dx - ox_i).div_euclid(cell_px);
                let cy_cell = (dy - oy_i).div_euclid(cell_px);
                let c = if ((cx_cell + cy_cell) & 1) == 0 { chk_a } else { chk_b };
                (c.0 as u32, c.1 as u32, c.2 as u32)
            }
        };
        let inv = 255 - a;
        (
            ((b * a + bg.2 * inv + 127) / 255) as u8,
            ((g * a + bg.1 * inv + 127) / 255) as u8,
            ((r * a + bg.0 * inv + 127) / 255) as u8,
        )
    };

    if exact_one_to_one {
        for dy in y0..y1 {
            let sy = (dy - oy_i).clamp(0, ih - 1) as usize;
            let srow = sy * (src_w as usize) * 4;
            let drow = (dy as usize) * (sw as usize) * 4;
            for dx in x0..x1 {
                let sx = (dx - ox_i).clamp(0, iw - 1) as usize;
                let soff = srow + sx * 4;
                let doff = drow + (dx as usize) * 4;
                let a = src[soff + 3] as u32;
                if a == 255 {
                    dst[doff] = src[soff + 2];
                    dst[doff + 1] = src[soff + 1];
                    dst[doff + 2] = src[soff];
                    dst[doff + 3] = 255;
                } else {
                    let (b, g, r) = blend_alpha(src[soff] as u32, src[soff + 1] as u32, src[soff + 2] as u32, a, dx, dy);
                    dst[doff] = b;
                    dst[doff + 1] = g;
                    dst[doff + 2] = r;
                    dst[doff + 3] = 255;
                }
            }
        }
        return;
    }

    if use_nn {
        for dy in y0..y1 {
            let sy = (((dy - oy_i) as f32 + 0.5) * k).floor() as i32;
            let sy = sy.clamp(0, ih - 1) as usize;
            let srow = sy * (src_w as usize) * 4;
            let drow = (dy as usize) * (sw as usize) * 4;
            for dx in x0..x1 {
                let sx = (((dx - ox_i) as f32 + 0.5) * k).floor() as i32;
                let sx = sx.clamp(0, iw - 1) as usize;
                let soff = srow + sx * 4;
                let doff = drow + (dx as usize) * 4;
                let a = src[soff + 3] as u32;
                if a == 255 {
                    dst[doff] = src[soff + 2];
                    dst[doff + 1] = src[soff + 1];
                    dst[doff + 2] = src[soff];
                    dst[doff + 3] = 255;
                } else {
                    let (b, g, r) = blend_alpha(src[soff] as u32, src[soff + 1] as u32, src[soff + 2] as u32, a, dx, dy);
                    dst[doff] = b;
                    dst[doff + 1] = g;
                    dst[doff + 2] = r;
                    dst[doff + 3] = 255;
                }
            }
        }
    } else {
        for dy in y0..y1 {
            let fy = ((dy - oy_i) as f32 + 0.5) * k - 0.5;
            let sy_f = fy.clamp(0.0, (ih - 1) as f32);
            let sy0 = sy_f.floor() as usize;
            let sy1 = (sy0 + 1).min((ih - 1) as usize);
            let wy = ((sy_f - sy0 as f32) * 256.0) as u32;
            let iwy = 256 - wy;
            let r0 = sy0 * (src_w as usize) * 4;
            let r1 = sy1 * (src_w as usize) * 4;
            let drow = (dy as usize) * (sw as usize) * 4;
            for dx in x0..x1 {
                let fx = (((dx - ox_i) as f32 + 0.5) * k - 0.5).clamp(0.0, (iw - 1) as f32);
                let sx0 = fx.floor() as usize;
                let sx1 = (sx0 + 1).min((iw - 1) as usize);
                let wx = ((fx - sx0 as f32) * 256.0) as u32;
                let iwx = 256 - wx;
                let w00 = iwx * iwy;
                let w10 = wx * iwy;
                let w01 = iwx * wy;
                let w11 = wx * wy;
                let o00 = r0 + sx0 * 4;
                let o10 = r0 + sx1 * 4;
                let o01 = r1 + sx0 * 4;
                let o11 = r1 + sx1 * 4;
                let r = (src[o00] as u32 * w00 + src[o10] as u32 * w10 + src[o01] as u32 * w01 + src[o11] as u32 * w11) >> 16;
                let g = (src[o00 + 1] as u32 * w00 + src[o10 + 1] as u32 * w10 + src[o01 + 1] as u32 * w01 + src[o11 + 1] as u32 * w11) >> 16;
                let b = (src[o00 + 2] as u32 * w00 + src[o10 + 2] as u32 * w10 + src[o01 + 2] as u32 * w01 + src[o11 + 2] as u32 * w11) >> 16;
                let a = (src[o00 + 3] as u32 * w00 + src[o10 + 3] as u32 * w10 + src[o01 + 3] as u32 * w01 + src[o11 + 3] as u32 * w11) >> 16;
                let doff = drow + (dx as usize) * 4;
                if a >= 254 {
                    dst[doff] = b as u8;
                    dst[doff + 1] = g as u8;
                    dst[doff + 2] = r as u8;
                    dst[doff + 3] = 255;
                } else {
                    let (cb, cg, cr) = blend_alpha(r, g, b, a, dx, dy);
                    dst[doff] = cb;
                    dst[doff + 1] = cg;
                    dst[doff + 2] = cr;
                    dst[doff + 3] = 255;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Mini-Map Navigator (bottom-right when zoomed & pannable)
// ---------------------------------------------------------------------------

fn draw_minimap(surf: &mut ShmSurface, canvas: Rect, img: &DecodedImage, v: &ViewSnapshot<'_>) -> Rect {
    let scale = v.scale;
    let nav_max = dpf(NAV_MAX_DP as f32, scale);
    let s = nav_max / img.w.max(img.h).max(1) as f32;
    let nw = ((img.w as f32 * s).round() as i32).max(dp(24, scale));
    let nh = ((img.h as f32 * s).round() as i32).max(dp(24, scale));
    let margin = dp(14, scale);
    let nr = Rect {
        x: canvas.x + canvas.w - nw - margin,
        y: canvas.y + canvas.h - nh - margin,
        w: nw,
        h: nh,
    };
    let pad = dp(3, scale);
    fill_rect_alpha(surf, nr.x - pad, nr.y - pad, nr.w + pad * 2, nr.h + pad * 2, (20, 20, 20), 225);

    // Draw scaled preview into `nr`
    let (sw, sh, src) = img.pick_source(nw as f32 / img.w.max(1) as f32);
    blit_rgba_fit(surf, (nr.x, nr.y, nr.w, nr.h), (sw, sh), src);

    // Visible viewport rectangle inside mini-map
    let (ox, oy) = image_origin(canvas, img.w, img.h, v.is_fit, v.eff_zoom, v.cx, v.cy);
    let k = nr.w as f32 / img.w.max(1) as f32;
    let vx0 = (nr.x as f32 + (-ox / v.eff_zoom) * k).round() as i32;
    let vy0 = (nr.y as f32 + (-oy / v.eff_zoom) * k).round() as i32;
    let vx1 = (vx0 as f32 + (canvas.w as f32 / v.eff_zoom) * k).round() as i32;
    let vy1 = (vy0 as f32 + (canvas.h as f32 / v.eff_zoom) * k).round() as i32;
    let cx0 = vx0.clamp(nr.x, nr.x + nr.w);
    let cy0 = vy0.clamp(nr.y, nr.y + nr.h);
    let cx1 = vx1.clamp(nr.x, nr.x + nr.w);
    let cy1 = vy1.clamp(nr.y, nr.y + nr.h);

    fill_rect_alpha(surf, nr.x, nr.y, nr.w, (cy0 - nr.y).max(0), (0, 0, 0), 120);
    fill_rect_alpha(surf, nr.x, cy1, nr.w, (nr.y + nr.h - cy1).max(0), (0, 0, 0), 120);
    fill_rect_alpha(surf, nr.x, cy0, (cx0 - nr.x).max(0), (cy1 - cy0).max(0), (0, 0, 0), 120);
    fill_rect_alpha(surf, cx1, cy0, (nr.x + nr.w - cx1).max(0), (cy1 - cy0).max(0), (0, 0, 0), 120);
    if cx1 > cx0 && cy1 > cy0 {
        surf.stroke_rect(cx0, cy0, cx1 - cx0, cy1 - cy0, dp(2, scale).max(1), (255, 255, 255));
    }
    nr
}

fn blit_rgba_fit(surf: &mut ShmSurface, dst_rect: (i32, i32, i32, i32), src_size: (u32, u32), src: &[u8]) {
    let (x, y, w, h) = dst_rect;
    let (sw, sh) = src_size;
    if w <= 0 || h <= 0 || sw == 0 || sh == 0 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let dst = surf.pixels_mut();
    let y0 = y.max(0);
    let y1 = (y + h).min(bh);
    let x0 = x.max(0);
    let x1 = (x + w).min(bw);
    for py in y0..y1 {
        let sy = (((py - y) as u64 * sh as u64) / h as u64).min(sh as u64 - 1) as usize;
        let srow = sy * sw as usize * 4;
        let drow = py as usize * bw as usize * 4;
        for px in x0..x1 {
            let sx = (((px - x) as u64 * sw as u64) / w as u64).min(sw as u64 - 1) as usize;
            let soff = srow + sx * 4;
            let doff = drow + px as usize * 4;
            let a = src[soff + 3] as u32;
            if a >= 254 {
                dst[doff] = src[soff + 2];
                dst[doff + 1] = src[soff + 1];
                dst[doff + 2] = src[soff];
                dst[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[doff] = ((src[soff + 2] as u32 * a + dst[doff] as u32 * inv + 127) / 255) as u8;
                dst[doff + 1] = ((src[soff + 1] as u32 * a + dst[doff + 1] as u32 * inv + 127) / 255) as u8;
                dst[doff + 2] = ((src[soff] as u32 * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Filmstrip (`86dp`, centered thumbnails, accent active border)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_filmstrip(
    surf: &mut ShmSurface,
    glyphs: &mut GlyphCache,
    thumbs: &ThumbCache,
    sr: Rect,
    v: &ViewSnapshot<'_>,
    hits: &mut Vec<HitTarget>,
    missing_thumbs: &mut Vec<PathBuf>,
) {
    let scale = v.scale;
    let pal = v.pal;
    surf.fill_rect(sr.x, sr.y, sr.w, sr.h, pal.strip);
    let line_h = dp(1, scale).max(1);
    surf.fill_rect(sr.x, sr.y, sr.w, line_h, pal.line);

    if v.files.is_empty() {
        return;
    }

    let item_w = dpf(92.0, scale);
    let box_w = dp(84, scale);
    let box_h = dp(64, scale);
    let x0 = sr.x as f32 + sr.w as f32 * 0.5 + dpf(v.strip_offset_dp, scale);
    let top = sr.y + (sr.h - box_h) / 2;
    let pad4 = dp(4, scale);
    let pad3 = dp(3, scale);
    let bdr2 = dp(2, scale).max(1);
    let g22 = dp(22, scale).max(12) as u32;
    let g12 = dp(12, scale).max(8) as u32;

    let first = (((sr.x as f32 - x0) / item_w).floor() as i32 - 1).max(0) as usize;
    let last = (((sr.x as f32 + sr.w as f32 - x0) / item_w).ceil() as i32 + 1)
        .min(v.files.len() as i32 - 1)
        .max(0) as usize;

    for i in first..=last {
        let bx = (x0 + i as f32 * item_w + (item_w - box_w as f32) * 0.5).round() as i32;
        let box_r = Rect {
            x: bx,
            y: top,
            w: box_w,
            h: box_h,
        };
        let is_sel = i == v.index;
        let is_hov = v.hover_action == Some(HitAction::FilmstripItem(i));
        let is_vid = is_video_path(&v.files[i]);
        if is_sel {
            surf.fill_rect(bx - pad4, top - pad4, box_w + pad4 * 2, box_h + pad4 * 2, pal.strip_sel);
        } else if is_hov {
            surf.fill_rect(bx - pad4, top - pad4, box_w + pad4 * 2, box_h + pad4 * 2, pal.strip_hov);
        }
        if let Some(th) = thumbs.get_cached(&v.files[i]) {
            let tw = th.w as i32;
            let th_h = th.h as i32;
            let tx = bx + (box_w - tw) / 2;
            let ty = top + (box_h - th_h) / 2;
            blit_rgba_fit(surf, (tx, ty, tw, th_h), (th.w, th.h), &th.rgba);
        } else {
            if !thumbs.contains(&v.files[i]) {
                missing_thumbs.push(v.files[i].clone());
            }
            glyphs.draw_centered(
                surf,
                if is_vid { GlyphKind::Play } else { GlyphKind::Picture },
                bx as f32 + box_w as f32 * 0.5,
                top as f32 + box_h as f32 * 0.5,
                g22,
                pal.strip_glyph,
            );
        }
        if is_vid {
            let badge_r = dpf(10.0, scale).max(8.0);
            let bcx = (bx + box_w) as f32 - badge_r - dpf(4.0, scale);
            let bcy = (top + box_h) as f32 - badge_r - dpf(4.0, scale);
            fill_aa_circle(surf, bcx, bcy, badge_r, (20, 20, 20), 0.82);
            glyphs.draw_centered(surf, GlyphKind::Play, bcx + dpf(1.0, scale), bcy, g12, (255, 255, 255));
        }
        if v.dirty_files.contains(&v.files[i]) {
            let dot_r = dpf(4.2, scale).max(3.0);
            let dcx = (bx + box_w) as f32 - dpf(7.0, scale);
            let dcy = top as f32 + dpf(7.0, scale);
            fill_aa_circle(surf, dcx, dcy, dot_r + dpf(1.2, scale), (20, 20, 20), 0.85);
            fill_aa_circle(surf, dcx, dcy, dot_r, (0xff, 0xd8, 0x00), 1.0);
        }
        if is_sel {
            surf.stroke_rect(bx - pad3, top - pad3, box_w + pad3 * 2, box_h + pad3 * 2, bdr2, pal.accent);
        }
        hits.push(HitTarget {
            rect: box_r,
            action: HitAction::FilmstripItem(i),
            enabled: true,
        });
    }
}

// ---------------------------------------------------------------------------
// Info Panel (`300dp` wide: Filename, Folder, Histogram, PICTURE/CAMERA/LOCATION/FILE)
// ---------------------------------------------------------------------------

fn draw_info_panel(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    ir: Rect,
    v: &ViewSnapshot<'_>,
    hits: &mut Vec<HitTarget>,
) -> Option<VScrollbar> {
    let hits_base = hits.len();
    let mut scroll_px = v.info_scroll_px.max(0);
    for pass in 0..2 {
        hits.truncate(hits_base);
        let (content_h, sb) = draw_info_panel_pass(surf, text, ir, v, scroll_px, hits);
        let max_scroll = (content_h - ir.h).max(0);
        if pass == 0 && scroll_px > max_scroll {
            scroll_px = max_scroll;
            continue;
        }
        return sb;
    }
    None
}

fn draw_info_panel_pass(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    ir: Rect,
    v: &ViewSnapshot<'_>,
    scroll_px: i32,
    hits: &mut Vec<HitTarget>,
) -> (i32, Option<VScrollbar>) {
    let scale = v.scale;
    let pal = v.pal;
    surf.fill_rect(ir.x, ir.y, ir.w, ir.h, pal.panel);

    let pad_l = dp(16, scale);
    let sb_w = dp(8, scale).max(6);
    let pad_r = dp(12, scale) + sb_w;
    let content_x = ir.x + pad_l;
    let content_w = (ir.w - pad_l - pad_r).max(40);
    let start_y = ir.y + dp(12, scale) - scroll_px;
    let mut y = start_y;

    let Some(path) = v.current_path else {
        let f9 = 9.0 * PT_TO_PX;
        let (asc, _, _) = text.line_metrics(f9, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            content_x,
            y + asc,
            content_x + content_w,
            i18n::tr("No picture"),
            f9,
            scale,
            FontRole::UiRegular,
            pal.panel_head,
        );
        return (0, None);
    };

    let f_title = 10.5 * PT_TO_PX;
    let f_body = 9.0 * PT_TO_PX;
    let f_head = 7.5 * PT_TO_PX;

    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let folder = path
        .parent()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();

    // Filename (10.5pt Bold)
    y = draw_wrapped_clipped(surf, text, ir, content_x, y, content_w, &fname, f_title, scale, FontRole::UiBold, pal.text);
    y += dp(4, scale);
    // Folder path (9pt Regular, grey)
    y = draw_wrapped_clipped(surf, text, ir, content_x, y, content_w, &folder, f_body, scale, FontRole::UiRegular, pal.panel_head);
    y += dp(10, scale);

    // A damaged / missing file has no pixels: no empty histogram box, and its size is shown
    // under FILE rather than PICTURE.
    let unreadable = v.error_msg.is_some() && v.image.is_none() && !is_video_path(path);

    // Histogram (`96dp` tall)
    let hist_h = if unreadable { 0 } else { dp(96, scale) };
    let hr = Rect {
        x: content_x,
        y,
        w: content_w,
        h: hist_h,
    };
    if hist_h > 0 && hr.y + hr.h > ir.y && hr.y < ir.y + ir.h {
        draw_histogram(
            surf,
            hr,
            ir,
            v.image.map(|i| &i.histogram),
            pal,
            scale,
        );
    }
    if hist_h > 0 {
        y += hist_h + dp(4, scale);
    }

    // Gather sections
    let meta = std::fs::metadata(path).ok();
    if is_video_path(path) {
        let mut vid_rows: Vec<(String, String)> = Vec::new();
        if let Some(vi) = v.video_info {
            if vi.width > 0 && vi.height > 0 {
                vid_rows.push((
                    i18n::tr("Dimensions").into(),
                    format!("{} \u{00d7} {}", format_int_sep(vi.width as u64), format_int_sep(vi.height as u64)),
                ));
            }
            if vi.duration_secs > 0.0 {
                vid_rows.push((i18n::tr("Duration").into(), format_duration(vi.duration_secs)));
            }
            if let Some(ref vc) = vi.video_codec {
                vid_rows.push((i18n::tr("Video codec").into(), vc.clone()));
            }
            if let Some(fps) = vi.fps {
                vid_rows.push((i18n::tr("Frame rate").into(), format!("{fps:.2} fps")));
            }
            if let Some(ref ac) = vi.audio_codec {
                vid_rows.push((i18n::tr("Audio codec").into(), ac.clone()));
            }
            if let Some(br) = vi.bitrate {
                vid_rows.push((i18n::tr("Bitrate").into(), format!("{} kbps", format_int_sep(br / 1000))));
            }
        }
        if let Some(ref m) = meta {
            vid_rows.push((i18n::tr("Size").into(), format_size_display(m.len())));
        }
        let ext = crate::media::ext_of(path);
        let (type_label, _) = mime_for_ext(&ext);
        vid_rows.push((i18n::tr("Type").into(), type_label.into()));
        let v_head = i18n::tr("Video").to_uppercase();
        y = draw_info_section(surf, text, ir, content_x, y, content_w, &v_head, &vid_rows, f_head, f_body, scale, pal);
    } else {
        let mut pic_rows: Vec<(String, String)> = Vec::new();
        if let Some(img) = v.image {
            let (dw, dh) = img.display_size();
            let mp = (dw as f64 * dh as f64) / 1e6;
            let dim = if mp >= 1.0 {
                format!(
                    "{} \u{00d7} {}  ({:.1} MP)",
                    format_int_sep(dw as u64),
                    format_int_sep(dh as u64),
                    mp
                )
            } else {
                format!(
                    "{} \u{00d7} {}",
                    format_int_sep(dw as u64),
                    format_int_sep(dh as u64)
                )
            };
            pic_rows.push((i18n::tr("Dimensions").into(), dim));
        }
        if let Some(ref m) = meta {
            pic_rows.push((i18n::tr("Size").into(), format_size_display(m.len())));
        }
        if let Some(img) = v.image {
            pic_rows.push((i18n::tr("Type").into(), img.format_name.clone()));
            pic_rows.push((i18n::tr("Bit depth").into(), img.bit_depth.clone()));
            if img.frames.len() > 1 {
                pic_rows.push((i18n::tr("Animation").into(), i18n::tr("Yes").to_lowercase()));
            }
        }
        let head = i18n::tr(if unreadable { "File" } else { "Picture" }).to_uppercase();
        y = draw_info_section(surf, text, ir, content_x, y, content_w, &head, &pic_rows, f_head, f_body, scale, pal);
    }

    let cam_desc = v.camera.describe_labeled();
    let cam_rows: Vec<(String, String)> = cam_desc
        .iter()
        .filter(|(raw, _, _)| !matches!(*raw, "Program name" | "Authors" | "Copyright"))
        .map(|(_, loc, val)| ((*loc).to_string(), val.clone()))
        .collect();
    let cam_head = i18n::tr("Camera").to_uppercase();
    y = draw_info_section(surf, text, ir, content_x, y, content_w, &cam_head, &cam_rows, f_head, f_body, scale, pal);

    if let Some((lat, lon, alt)) = v.camera.gps {
        let mut loc_rows = vec![
            (
                i18n::tr("Latitude").into(),
                format!("{:.5}\u{00b0} {}", lat.abs(), if lat >= 0.0 { "N" } else { "S" }),
            ),
            (
                i18n::tr("Longitude").into(),
                format!("{:.5}\u{00b0} {}", lon.abs(), if lon >= 0.0 { "E" } else { "W" }),
            ),
        ];
        if let Some(a) = alt {
            loc_rows.push((i18n::tr("Altitude").into(), format!("{:.0} m", a)));
        }
        let loc_head = i18n::tr("Location").to_uppercase();
        y = draw_info_section(surf, text, ir, content_x, y, content_w, &loc_head, &loc_rows, f_head, f_body, scale, pal);
        // Clickable "Show on map" link
        let (_, _, lh) = text.line_metrics(f_body, scale, FontRole::UiRegular);
        let (asc, _, _) = text.line_metrics(f_body, scale, FontRole::UiRegular);
        let key_col_w = dp(82, scale);
        let lx = content_x + key_col_w;
        let map_lbl = i18n::tr("Show on map");
        let lw = text.measure_width(map_lbl, f_body, scale, FontRole::UiRegular);
        if y >= ir.y && y + lh <= ir.y + ir.h {
            surf.draw_text(text, lx, y + asc, content_x + content_w, map_lbl, f_body, scale, FontRole::UiRegular, pal.link);
            surf.fill_rect(lx, y + asc + dp(2, scale), lw, dp(1, scale).max(1), pal.link);
            hits.push(HitTarget {
                rect: Rect { x: lx, y, w: lw, h: lh },
                action: HitAction::InfoMapLink,
                enabled: true,
            });
        }
        y += lh + dp(4, scale);
    }

    let mut file_rows: Vec<(String, String)> = Vec::new();
    if let Some(ref m) = meta {
        if let Ok(mod_t) = m.modified() {
            if let Ok(d) = mod_t.duration_since(UNIX_EPOCH) {
                file_rows.push((i18n::tr("Modified").into(), format_local_datetime(d.as_secs() as i64)));
            }
        }
    }
    for (raw, loc, val) in &cam_desc {
        if matches!(*raw, "Program name" | "Authors" | "Copyright") {
            file_rows.push(((*loc).to_string(), val.clone()));
        }
    }
    let file_head = i18n::tr("File").to_uppercase();
    let end_y = draw_info_section(surf, text, ir, content_x, y, content_w, &file_head, &file_rows, f_head, f_body, scale, pal);
    let content_h = (end_y - start_y) + dp(20, scale);
    let mut sb_out = None;
    if content_h > ir.h && ir.h > dp(24, scale) {
        let sx = ir.x + ir.w - sb_w - dp(3, scale);
        let sy = ir.y + dp(4, scale);
        let sh = (ir.h - dp(8, scale)).max(4);
        let min_thumb = dp(24, scale).min(sh).max(1);
        let min_hit = (14.0 * scale).round() as i32;
        if let Some(sb) = VScrollbar::compute(
            sx, sy, sb_w, sh, ir.h, content_h, scroll_px, min_thumb, min_hit,
        ) {
            let tw = (sb.track_w - dp(2, scale)).max(4);
            let tx = sb.track_x + (sb.track_w - tw) / 2;
            fill_aa_rounded_rect(surf, tx, sb.track_y, tw, sb.track_h, tw as f32 * 0.5, pal.sl_track, 0.55);
            fill_aa_rounded_rect(surf, tx, sb.thumb_y, tw, sb.thumb_h, tw as f32 * 0.5, pal.dim, 0.85);
            sb_out = Some(sb);
        }
    }
    (content_h, sb_out)
}

#[allow(clippy::too_many_arguments)]
fn draw_info_section(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    clip: Rect,
    x: i32,
    mut y: i32,
    w: i32,
    title: &str,
    rows: &[(String, String)],
    f_head: f32,
    f_body: f32,
    scale: f32,
    pal: &Palette,
) -> i32 {
    if rows.is_empty() {
        return y;
    }
    y += dp(14, scale);
    let (hasc, _, hlh) = text.line_metrics(f_head, scale, FontRole::UiBold);
    if y >= clip.y && y + hlh <= clip.y + clip.h {
        surf.draw_text(text, x, y + hasc, x + w, title, f_head, scale, FontRole::UiBold, pal.panel_head);
    }
    y += hlh + dp(6, scale);

    let key_x = x + dp(10, scale);
    let mut key_w = dp(64, scale);
    for (k, _) in rows {
        let kw = text.measure_width(k, f_body, scale, FontRole::UiRegular);
        key_w = key_w.max(kw);
    }
    key_w = key_w.min((w - dp(24, scale)) / 2);
    let val_x = key_x + key_w + dp(10, scale);
    let val_w = (x + w - val_x).max(30);
    let (basc, _, blh) = text.line_metrics(f_body, scale, FontRole::UiRegular);
    let row_gap = dp(3, scale);

    for (k, val) in rows {
        if y >= clip.y && y + blh <= clip.y + clip.h {
            surf.draw_text(text, key_x, y + basc, val_x - dp(2, scale), k, f_body, scale, FontRole::UiRegular, pal.panel_key);
        }
        let next_y = draw_wrapped_clipped(surf, text, clip, val_x, y, val_w, val, f_body, scale, FontRole::UiRegular, pal.text);
        y = next_y.max(y + blh) + row_gap;
    }
    y
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped_clipped(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    clip: Rect,
    x: i32,
    mut y: i32,
    max_w: i32,
    s: &str,
    font_px: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) -> i32 {
    let (asc, _, lh) = text.line_metrics(font_px, scale, role);
    if s.is_empty() {
        return y + lh;
    }
    let mut rest = s;
    let mut lines = 0;
    while !rest.is_empty() && lines < 6 {
        if text.measure_width(rest, font_px, scale, role) <= max_w {
            if y >= clip.y && y + lh <= clip.y + clip.h {
                surf.draw_text(text, x, y + asc, x + max_w, rest, font_px, scale, role, col);
            }
            y += lh;
            break;
        }
        // Binary search longest prefix that fits `max_w`
        let chars: Vec<(usize, char)> = rest.char_indices().collect();
        let mut lo = 1usize;
        let mut hi = chars.len();
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let end = chars.get(mid).map(|c| c.0).unwrap_or(rest.len());
            if text.measure_width(&rest[..end], font_px, scale, role) <= max_w {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let cut = word_wrap_cut(rest, chars.get(lo).map(|c| c.0).unwrap_or(rest.len()));
        let piece = rest[..cut].trim_end();
        if y >= clip.y && y + lh <= clip.y + clip.h {
            surf.draw_text(text, x, y + asc, x + max_w, piece, font_px, scale, role, col);
        }
        y += lh;
        rest = rest[cut..].trim_start();
        lines += 1;
    }
    y
}

/// Move a line break at byte `cut` (the longest prefix that fits) back to just after the last
/// space, so words aren't split mid-word. Text with no usable space (a long path) keeps the
/// character cut. Always returns a char boundary in `1..=s.len()` for non-empty `s`.
pub(crate) fn word_wrap_cut(s: &str, cut: usize) -> usize {
    let cut = cut.min(s.len());
    if cut == s.len() || s[cut..].starts_with(' ') {
        return cut.max(1).min(s.len());
    }
    match s[..cut].rfind(' ') {
        Some(sp) if sp > 0 => sp + 1,
        _ => cut.max(s.chars().next().map_or(0, char::len_utf8)),
    }
}

/// RGB + brightness histogram matching `panels.py` `Histogram` (additive on dark, multiplicative on light).
fn draw_histogram(
    surf: &mut ShmSurface,
    hr: Rect,
    clip: Rect,
    hist: Option<&HistogramData>,
    pal: &Palette,
    scale: f32,
) {
    let y0 = hr.y.max(clip.y);
    let y1 = (hr.y + hr.h).min(clip.y + clip.h);
    if y0 >= y1 {
        return;
    }
    surf.fill_rect(hr.x, y0, hr.w, y1 - y0, pal.hist_bg);
    let gw = dp(1, scale).max(1);
    for k in 1..=3 {
        let gx = hr.x + (hr.w * k) / 4;
        surf.fill_rect(gx, y0, gw, y1 - y0, pal.hist_grid);
    }
    let Some(h) = hist else {
        return;
    };
    let mut peak = 1u32;
    for i in 1..255 {
        peak = peak.max(h.r[i]).max(h.g[i]).max(h.b[i]);
    }
    let bw = surf.width() as i32;
    let dst = surf.pixels_mut();
    let max_bar = (hr.h - dp(2, scale)).max(1) as f32;
    let light = !pal.dark;

    let mut prev_ly: Option<i32> = None;
    for col_px in 0..hr.w {
        let bin = ((col_px as usize * 255) / (hr.w.max(2) as usize - 1)).min(255);
        let hr_px = ((h.r[bin] as f32 / peak as f32).min(1.0) * max_bar).round() as i32;
        let hg_px = ((h.g[bin] as f32 / peak as f32).min(1.0) * max_bar).round() as i32;
        let hb_px = ((h.b[bin] as f32 / peak as f32).min(1.0) * max_bar).round() as i32;
        let hl_px = ((h.l[bin] as f32 / peak as f32).min(1.0) * max_bar).round() as i32;
        let px = hr.x + col_px;
        let bot = hr.y + hr.h - 1;

        for py in y0..y1 {
            let from_bot = bot - py;
            if from_bot < 0 {
                continue;
            }
            let in_r = from_bot <= hr_px;
            let in_g = from_bot <= hg_px;
            let in_b = from_bot <= hb_px;
            if !in_r && !in_g && !in_b {
                continue;
            }
            let off = (py as usize * bw as usize + px as usize) * 4;
            let (mut b, mut g, mut r) = (dst[off] as u32, dst[off + 1] as u32, dst[off + 2] as u32);
            if light {
                if in_r {
                    g = (g * 110) / 255;
                    b = (b * 110) / 255;
                }
                if in_g {
                    r = (r * 110) / 255;
                    g = (g * 215) / 255;
                    b = (b * 110) / 255;
                }
                if in_b {
                    r = (r * 120) / 255;
                    g = (g * 150) / 255;
                }
            } else {
                if in_r {
                    r = (r + 200).min(255);
                    g = (g + 40).min(255);
                    b = (b + 40).min(255);
                }
                if in_g {
                    r = (r + 40).min(255);
                    g = (g + 170).min(255);
                    b = (b + 50).min(255);
                }
                if in_b {
                    r = (r + 50).min(255);
                    g = (g + 80).min(255);
                    b = (b + 220).min(255);
                }
            }
            dst[off] = b as u8;
            dst[off + 1] = g as u8;
            dst[off + 2] = r as u8;
            dst[off + 3] = 255;
        }
        // Continuous brightness polyline matching QPainter::drawPath
        let ly = bot - hl_px;
        let seg_lo = prev_ly.map(|p| p.min(ly)).unwrap_or(ly);
        let seg_hi = prev_ly.map(|p| p.max(ly)).unwrap_or(ly);
        prev_ly = Some(ly);
        let thick = dp(1, scale).max(1);
        for py in (seg_lo.max(y0))..=((seg_hi + thick - 1).min(y1 - 1)) {
            let off = (py as usize * bw as usize + px as usize) * 4;
            // Alpha 200/255 blend of hist_edge over histogram
            const A: u32 = 200;
            const INV: u32 = 55;
            dst[off] = ((pal.hist_edge.2 as u32 * A + dst[off] as u32 * INV + 127) / 255) as u8;
            dst[off + 1] = ((pal.hist_edge.1 as u32 * A + dst[off + 1] as u32 * INV + 127) / 255) as u8;
            dst[off + 2] = ((pal.hist_edge.0 as u32 * A + dst[off + 2] as u32 * INV + 127) / 255) as u8;
            dst[off + 3] = 255;
        }
    }
}

// ---------------------------------------------------------------------------
// Toast Bubble, Empty/Error Message Screen, Zoom Vertical Slider Popup
// ---------------------------------------------------------------------------

fn draw_toast(surf: &mut ShmSurface, text: &mut TextEngine, canvas: Rect, msg: &str, scale: f32) {
    let font_px = 9.0 * PT_TO_PX;
    let tw = text.measure_width(msg, font_px, scale, FontRole::UiRegular);
    let (_asc, _, lh) = text.line_metrics(font_px, scale, FontRole::UiRegular);
    let w = tw + dp(28, scale);
    let h = lh + dp(14, scale);
    let x = canvas.x + (canvas.w - w) / 2;
    let y = canvas.y + canvas.h - h - dp(18, scale);
    fill_aa_rounded_rect(surf, x, y, w, h, dpf(4.0, scale), (20, 20, 20), 215.0 / 255.0);
    let ty = text.optical_baseline_y(y, h, font_px, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        x + (w - tw) / 2,
        ty,
        x + w,
        msg,
        font_px,
        scale,
        FontRole::UiRegular,
        (255, 255, 255),
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_message_screen(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    glyphs: &mut GlyphCache,
    canvas: Rect,
    title: &str,
    detail: &str,
    scale: f32,
    pal: &Palette,
) {
    let f_title = 9.0 * 1.25 * PT_TO_PX;
    let f_body = 9.0 * PT_TO_PX;
    let (_, _, tlh) = text.line_metrics(f_title, scale, FontRole::UiRegular);
    let (_, _, dlh) = text.line_metrics(f_body, scale, FontRole::UiRegular);
    let total = dp(82, scale) + tlh + if detail.is_empty() { 0 } else { dp(10, scale) + dlh };
    let y = (canvas.y + (canvas.h - total) / 2).max(canvas.y + dp(10, scale));
    let cx = canvas.x as f32 + canvas.w as f32 * 0.5;
    glyphs.draw_centered(surf, GlyphKind::Picture, cx, y as f32 + dpf(28.0, scale), dp(56, scale) as u32, pal.empty);
    glyphs.draw_centered(surf, GlyphKind::Warn, cx + dpf(30.0, scale), y as f32 + dpf(50.0, scale), dp(22, scale) as u32, pal.warn);
    let tw = text.measure_width(title, f_title, scale, FontRole::UiRegular);
    let (tasc, _, _) = text.line_metrics(f_title, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        canvas.x + (canvas.w - tw) / 2,
        y + dp(82, scale) + tasc,
        canvas.x + canvas.w - dp(20, scale),
        title,
        f_title,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    if !detail.is_empty() {
        let dw = text.measure_width(detail, f_body, scale, FontRole::UiRegular);
        let (dasc, _, _) = text.line_metrics(f_body, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            canvas.x + (canvas.w - dw) / 2,
            y + dp(82, scale) + tlh + dp(10, scale) + dasc,
            canvas.x + canvas.w - dp(20, scale),
            detail,
            f_body,
            scale,
            FontRole::UiRegular,
            pal.grey,
        );
    }
}

/// Left edge of a popup `pw` wide, kept `margin` inside a `win_w` window. On a window
/// narrower than the popup the margin wins (never `clamp(min > max)`, which panics).
pub(crate) fn popup_left(want: i32, win_w: i32, pw: i32, margin: i32) -> i32 {
    let hi = (win_w - pw - margin).max(margin);
    want.clamp(margin, hi)
}

fn draw_zoom_popup(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    zoom_btn: Rect,
    win_w: i32,
    v: &ViewSnapshot<'_>,
) -> (Rect, Rect) {
    let scale = v.scale;
    let pal = v.pal;
    let pw = dp(46, scale);
    let ph = dp(208, scale);
    let px = popup_left(zoom_btn.x + zoom_btn.w / 2 - pw / 2, win_w, pw, dp(4, scale));
    let py = (zoom_btn.y - ph - dp(4, scale)).max(dp(4, scale));
    let pr = Rect { x: px, y: py, w: pw, h: ph };

    surf.fill_rect(pr.x, pr.y, pr.w, pr.h, pal.bar);
    surf.stroke_rect(pr.x, pr.y, pr.w, pr.h, dp(1, scale).max(1), pal.sl_border);

    let font_px = 9.0 * PT_TO_PX;
    let lbl = format_pct(v.eff_zoom);
    let tw = text.measure_width(&lbl, font_px, scale, FontRole::UiRegular);
    let (asc, _, lh) = text.line_metrics(font_px, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        pr.x + (pr.w - tw) / 2,
        pr.y + dp(6, scale) + (dp(20, scale) - lh) / 2 + asc,
        pr.x + pr.w,
        &lbl,
        font_px,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    let track_w = dp(4, scale).max(2);
    let track_top = pr.y + dp(34, scale);
    let track_h = (pr.h - dp(34 + 16, scale)).max(20);
    let tr = Rect {
        x: pr.x + (pr.w - track_w) / 2,
        y: track_top,
        w: track_w,
        h: track_h,
    };
    surf.fill_rect(tr.x, tr.y, tr.w, tr.h, pal.sl_track);

    let lo = v.min_zoom.max(0.01);
    let hi = v.max_zoom.max(lo + 0.01);
    let pos01 = ((v.eff_zoom / lo).ln() / (hi / lo).ln()).clamp(0.0, 1.0);
    let thumb_y = tr.y + tr.h - (pos01 * tr.h as f32).round() as i32;
    surf.fill_rect(tr.x, thumb_y, tr.w, (tr.y + tr.h - thumb_y).max(0), pal.accent);

    let th_w = dp(18, scale);
    let th_h = dp(8, scale);
    fill_aa_rounded_rect(
        surf,
        pr.x + (pr.w - th_w) / 2,
        thumb_y - th_h / 2,
        th_w,
        th_h,
        dpf(3.0, scale),
        pal.sl_thumb,
        1.0,
    );
    (pr, tr)
}

// ---------------------------------------------------------------------------
// Modal Dialogs (Properties, Delete Confirmation, Help / About)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_properties_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    win_w: i32,
    win_h: i32,
    scale: f32,
    v: &ViewSnapshot<'_>,
    scroll_px: i32,
    hits: &mut Vec<HitTarget>,
) -> Option<VScrollbar> {
    let pal = v.pal;
    fill_rect_alpha(surf, 0, 0, win_w, win_h, (0, 0, 0), 130);

    let mw = dp(540, scale).min(win_w - dp(40, scale));
    let mh = dp(420, scale).min(win_h - dp(40, scale));
    let mx = (win_w - mw) / 2;
    let my = (win_h - mh) / 2;

    surf.fill_rect(mx, my, mw, mh, pal.bar);
    surf.stroke_rect(mx, my, mw, mh, dp(1, scale).max(1), pal.menu_border);

    let f_title = 10.0 * PT_TO_PX;
    let f_body = 9.0 * PT_TO_PX;
    let header_h = dp(38, scale);
    let fname = v
        .current_path
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| i18n::tr("Picture").into());
    let title = format!("{fname} — {}", i18n::tr("Properties"));
    let title_ty = text.optical_baseline_y(my, header_h, f_title, scale, FontRole::UiBold);
    surf.draw_text(
        text,
        mx + dp(16, scale),
        title_ty,
        mx + mw - dp(16, scale),
        &title,
        f_title,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    surf.fill_rect(mx, my + header_h, mw, dp(1, scale).max(1), pal.line);

    let mut rows: Vec<(String, String)> = Vec::new();
    if let Some(p) = v.current_path {
        rows.push((i18n::tr("Name").into(), fname));
        rows.push((
            i18n::tr("Folder").into(),
            p.parent().map(|d| d.to_string_lossy().to_string()).unwrap_or_default(),
        ));
        let (comment, mime) = mime_for_ext(&crate::media::ext_of(p));
        rows.push((i18n::tr("Type").into(), format!("{comment} ({mime})")));
        if let Ok(m) = std::fs::metadata(p) {
            rows.push((
                i18n::tr("Size").into(),
                format_size_exact_display(m.len()),
            ));
            if let Ok(mt) = m.modified() {
                if let Ok(d) = mt.duration_since(UNIX_EPOCH) {
                    rows.push((i18n::tr("Modified").into(), format_local_datetime(d.as_secs() as i64)));
                }
            }
        }
    }
    if let Some(img) = v.image {
        let (dw, dh) = img.display_size();
        let mp = (dw as f64 * dh as f64) / 1e6;
        let dim = if mp >= 1.0 {
            format!(
                "{} \u{00d7} {} ({:.1} MP)",
                format_int_sep(dw as u64),
                format_int_sep(dh as u64),
                mp
            )
        } else {
            format!(
                "{} \u{00d7} {}",
                format_int_sep(dw as u64),
                format_int_sep(dh as u64)
            )
        };
        rows.push((i18n::tr("Dimensions").into(), dim));
        rows.push((i18n::tr("Bit depth").into(), img.bit_depth.clone()));
        if img.frames.len() > 1 {
            rows.push((i18n::tr("Frames").into(), format!("{}", img.frames.len())));
        }
        rows.push((i18n::tr("Format").into(), img.format_name.clone()));
    }
    for (_, loc, val) in v.camera.describe_labeled() {
        rows.push((loc.to_string(), val));
    }

    let footer_h = dp(48, scale);
    let sb_w = dp(8, scale).max(6);
    let clip = Rect {
        x: mx + dp(16, scale),
        y: my + header_h + dp(10, scale),
        w: mw - dp(32, scale) - sb_w - dp(4, scale),
        h: (mh - header_h - footer_h - dp(16, scale)).max(40),
    };
    let mut key_w = dp(115, scale);
    for (k, _) in &rows {
        let kw = text.measure_width(&format!("{k}:"), f_body, scale, FontRole::UiRegular);
        key_w = key_w.max(kw);
    }
    key_w = key_w.min((clip.w - dp(40, scale)) / 2);
    let (basc, _, blh) = text.line_metrics(f_body, scale, FontRole::UiRegular);
    let mut eff_scroll = scroll_px.max(0);
    let mut content_h = 0;
    for pass in 0..2 {
        if pass == 1 {
            surf.fill_rect(clip.x, clip.y, clip.w, clip.h, pal.bar);
        }
        let start_y = clip.y - eff_scroll;
        let mut y = start_y;
        for (k, val) in &rows {
            let lbl = format!("{k}:");
            if y >= clip.y && y + blh <= clip.y + clip.h {
                surf.draw_text(text, clip.x, y + basc, clip.x + key_w, &lbl, f_body, scale, FontRole::UiRegular, pal.dim);
            }
            let ny = draw_wrapped_clipped(surf, text, clip, clip.x + key_w + dp(12, scale), y, clip.w - key_w - dp(12, scale), val, f_body, scale, FontRole::UiRegular, pal.text);
            y = ny.max(y + blh) + dp(5, scale);
        }
        content_h = (y - start_y).max(0);
        let max_scroll = (content_h - clip.h).max(0);
        if pass == 0 && eff_scroll > max_scroll {
            eff_scroll = max_scroll;
            continue;
        }
        break;
    }
    let mut props_sb = None;
    if content_h > clip.h && clip.h > dp(24, scale) {
        let sx = mx + mw - dp(10, scale) - sb_w;
        let min_thumb = dp(24, scale).min(clip.h).max(1);
        let min_hit = (14.0 * scale).round() as i32;
        if let Some(sb) = VScrollbar::compute(
            sx, clip.y, sb_w, clip.h, clip.h, content_h, eff_scroll, min_thumb, min_hit,
        ) {
            let tw = (sb.track_w - dp(2, scale)).max(4);
            let tx = sb.track_x + (sb.track_w - tw) / 2;
            fill_aa_rounded_rect(surf, tx, sb.track_y, tw, sb.track_h, tw as f32 * 0.5, pal.sl_track, 0.55);
            fill_aa_rounded_rect(surf, tx, sb.thumb_y, tw, sb.thumb_h, tw as f32 * 0.5, pal.dim, 0.85);
            props_sb = Some(sb);
        }
    }

    // OK button
    let ok_lbl = i18n::tr("OK");
    let ok_tw = text.measure_width(ok_lbl, f_body, scale, FontRole::UiRegular);
    let btn_w = dp(80, scale).max(ok_tw + dp(28, scale));
    let btn_h = dp(28, scale);
    let ok_r = Rect {
        x: mx + mw - btn_w - dp(16, scale),
        y: my + mh - btn_h - dp(12, scale),
        w: btn_w,
        h: btn_h,
    };
    draw_modal_button(surf, text, ok_r, ok_lbl, true, false, v.hover_action == Some(HitAction::ModalOk), scale, pal);
    hits.push(HitTarget {
        rect: ok_r,
        action: HitAction::ModalOk,
        enabled: true,
    });
    props_sb
}

#[allow(clippy::too_many_arguments)]
fn draw_delete_confirm_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    win_w: i32,
    win_h: i32,
    scale: f32,
    pal: &Palette,
    filename: &str,
    hover: Option<HitAction>,
    hits: &mut Vec<HitTarget>,
) {
    fill_rect_alpha(surf, 0, 0, win_w, win_h, (0, 0, 0), 135);
    let f_title = 10.0 * PT_TO_PX;
    let f_body = 9.0 * PT_TO_PX;
    let del_lbl = i18n::tr("Delete");
    let cancel_lbl = i18n::tr("Cancel");
    let del_tw = text.measure_width(del_lbl, f_body, scale, FontRole::UiRegular);
    let can_tw = text.measure_width(cancel_lbl, f_body, scale, FontRole::UiRegular);
    let btn_w = dp(86, scale).max(del_tw.max(can_tw) + dp(28, scale));
    let mw = dp(420, scale)
        .max(btn_w * 2 + dp(64, scale))
        .min(win_w - dp(40, scale));
    let (tasc, _, tlh) = text.line_metrics(f_title, scale, FontRole::UiBold);
    let msg = if i18n::current_locale() == "en" {
        format!("Move \"{filename}\" to the Recycle Bin?")
    } else {
        format!("{} — \"{filename}\"", i18n::tr("Move to Recycle Bin?"))
    };
    // Size the dialog to the wrapped message (1-3 lines) instead of always reserving three
    // lines: a short name used to leave a large empty gap above the buttons. An empty clip
    // measures without drawing.
    let no_clip = Rect { x: 0, y: 0, w: 0, h: 0 };
    let body_h = draw_wrapped_clipped(surf, text, no_clip, 0, 0, mw - dp(36, scale), &msg, f_body, scale, FontRole::UiRegular, pal.dim)
        .min(dp(54, scale));
    let btn_h = dp(28, scale);
    let mh = dp(24, scale) + tlh + body_h + dp(18, scale) + btn_h + dp(14, scale);
    let mx = (win_w - mw) / 2;
    let my = (win_h - mh) / 2;
    surf.fill_rect(mx, my, mw, mh, pal.bar);
    surf.stroke_rect(mx, my, mw, mh, dp(1, scale).max(1), pal.menu_border);

    surf.draw_text(
        text,
        mx + dp(18, scale),
        my + dp(16, scale) + tasc,
        mx + mw - dp(18, scale),
        i18n::tr("Delete File"),
        f_title,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    let clip = Rect {
        x: mx + dp(18, scale),
        y: my + dp(24, scale) + tlh,
        w: mw - dp(36, scale),
        h: body_h,
    };
    let _ = draw_wrapped_clipped(surf, text, clip, clip.x, clip.y, clip.w, &msg, f_body, scale, FontRole::UiRegular, pal.dim);

    let by = my + mh - btn_h - dp(14, scale);
    let cancel_r = Rect {
        x: mx + mw - btn_w - dp(16, scale),
        y: by,
        w: btn_w,
        h: btn_h,
    };
    let del_r = Rect {
        x: cancel_r.x - btn_w - dp(10, scale),
        y: by,
        w: btn_w,
        h: btn_h,
    };
    draw_modal_button(surf, text, del_r, del_lbl, true, true, hover == Some(HitAction::ModalDeleteConfirm), scale, pal);
    draw_modal_button(surf, text, cancel_r, cancel_lbl, false, false, hover == Some(HitAction::ModalCancel), scale, pal);
    hits.push(HitTarget {
        rect: del_r,
        action: HitAction::ModalDeleteConfirm,
        enabled: true,
    });
    hits.push(HitTarget {
        rect: cancel_r,
        action: HitAction::ModalCancel,
        enabled: true,
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_unsaved_annotations_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    win_w: i32,
    win_h: i32,
    scale: f32,
    pal: &Palette,
    count: usize,
    hover: Option<HitAction>,
    hits: &mut Vec<HitTarget>,
) {
    fill_rect_alpha(surf, 0, 0, win_w, win_h, (0, 0, 0), 135);
    let f_title = 10.0 * PT_TO_PX;
    let f_body = 9.0 * PT_TO_PX;
    let save_lbl = tl("Save All", "Зберегти все");
    let discard_lbl = tl("Discard", "Не зберігати");
    let cancel_lbl = i18n::tr("Cancel");
    let save_tw = text.measure_width(save_lbl, f_body, scale, FontRole::UiRegular);
    let disc_tw = text.measure_width(discard_lbl, f_body, scale, FontRole::UiRegular);
    let can_tw = text.measure_width(cancel_lbl, f_body, scale, FontRole::UiRegular);
    let btn_w_save = dp(86, scale).max(save_tw + dp(24, scale));
    let btn_w_disc = dp(86, scale).max(disc_tw + dp(24, scale));
    let btn_w_can = dp(80, scale).max(can_tw + dp(24, scale));
    let btn_gap = dp(10, scale);
    let btns_total = btn_w_save + btn_w_disc + btn_w_can + btn_gap * 2;
    let mw = dp(440, scale)
        .max(btns_total + dp(40, scale))
        .min(win_w - dp(40, scale));
    let (tasc, _, tlh) = text.line_metrics(f_title, scale, FontRole::UiBold);
    let title = tl("Unsaved annotations", "Незбережені позначки");
    let msg = if count <= 1 {
        tl(
            "You have unsaved annotations on 1 picture. Save changes before closing?",
            "Є незбережені позначки на 1 зображенні. Зберегти зміни перед закриттям?",
        )
        .to_string()
    } else if i18n::current_locale() == "uk" {
        format!("Є незбережені позначки на {count} зображеннях. Зберегти зміни перед закриттям?")
    } else {
        format!("You have unsaved annotations on {count} pictures. Save changes before closing?")
    };
    let no_clip = Rect { x: 0, y: 0, w: 0, h: 0 };
    let body_h = draw_wrapped_clipped(
        surf,
        text,
        no_clip,
        0,
        0,
        mw - dp(36, scale),
        &msg,
        f_body,
        scale,
        FontRole::UiRegular,
        pal.dim,
    )
    .min(dp(64, scale));
    let btn_h = dp(28, scale);
    let mh = dp(24, scale) + tlh + body_h + dp(18, scale) + btn_h + dp(14, scale);
    let mx = (win_w - mw) / 2;
    let my = (win_h - mh) / 2;
    surf.fill_rect(mx, my, mw, mh, pal.bar);
    surf.stroke_rect(mx, my, mw, mh, dp(1, scale).max(1), pal.menu_border);

    surf.draw_text(
        text,
        mx + dp(18, scale),
        my + dp(16, scale) + tasc,
        mx + mw - dp(18, scale),
        title,
        f_title,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    let clip = Rect {
        x: mx + dp(18, scale),
        y: my + dp(24, scale) + tlh,
        w: mw - dp(36, scale),
        h: body_h,
    };
    let _ = draw_wrapped_clipped(
        surf,
        text,
        clip,
        clip.x,
        clip.y,
        clip.w,
        &msg,
        f_body,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );

    let by = my + mh - btn_h - dp(14, scale);
    let cancel_r = Rect {
        x: mx + mw - btn_w_can - dp(16, scale),
        y: by,
        w: btn_w_can,
        h: btn_h,
    };
    let disc_r = Rect {
        x: cancel_r.x - btn_w_disc - btn_gap,
        y: by,
        w: btn_w_disc,
        h: btn_h,
    };
    let save_r = Rect {
        x: disc_r.x - btn_w_save - btn_gap,
        y: by,
        w: btn_w_save,
        h: btn_h,
    };
    draw_modal_button(
        surf,
        text,
        save_r,
        save_lbl,
        true,
        false,
        hover == Some(HitAction::ModalSaveAll),
        scale,
        pal,
    );
    draw_modal_button(
        surf,
        text,
        disc_r,
        discard_lbl,
        false,
        true,
        hover == Some(HitAction::ModalDiscard),
        scale,
        pal,
    );
    draw_modal_button(
        surf,
        text,
        cancel_r,
        cancel_lbl,
        false,
        false,
        hover == Some(HitAction::ModalCancel),
        scale,
        pal,
    );
    hits.push(HitTarget {
        rect: save_r,
        action: HitAction::ModalSaveAll,
        enabled: true,
    });
    hits.push(HitTarget {
        rect: disc_r,
        action: HitAction::ModalDiscard,
        enabled: true,
    });
    hits.push(HitTarget {
        rect: cancel_r,
        action: HitAction::ModalCancel,
        enabled: true,
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_help_about_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    win_w: i32,
    win_h: i32,
    scale: f32,
    pal: &Palette,
    hover: Option<HitAction>,
    hits: &mut Vec<HitTarget>,
) {
    fill_rect_alpha(surf, 0, 0, win_w, win_h, (0, 0, 0), 135);

    let f_title = 11.0 * PT_TO_PX;
    let f_body = 9.0 * PT_TO_PX;
    let (tasc, _, tlh) = text.line_metrics(f_title, scale, FontRole::UiBold);
    let (basc, _, blh) = text.line_metrics(f_body, scale, FontRole::UiRegular);

    let raw_shortcuts: &[(&str, &str)] = &[
        ("Left / Right, PgUp / PgDn", "Previous / next picture in folder"),
        ("Home / End", "First / last picture"),
        ("Mouse wheel, + / -", "Zoom in / out around cursor"),
        ("Ctrl+0 / 0,  Ctrl+1 / 1,  Z", "Fit to window / 100% actual size / toggle"),
        ("Ctrl+9", "Fill window"),
        ("Drag / Arrow keys", "Pan zoomed picture"),
        ("Ctrl+. / R,  Ctrl+, / Ctrl+L", "Rotate clockwise / counterclockwise"),
        ("H / V", "Flip horizontal / vertical"),
        ("F11 / Double-click / Esc", "Toggle / exit full screen"),
        ("F5 / Space / M", "Slide show / pause video or show / mute video"),
        ("I  /  F", "Toggle Info panel / Filmstrip"),
        ("Ctrl+C / Ctrl+Shift+C", "Copy picture / copy file path"),
        ("E  /  Ctrl+E", "Edit in Paint / Show in folder"),
        ("Del  /  Ctrl+Z", "Delete to Recycle Bin / Undo"),
        ("Alt+Enter  /  F1", "Image properties / Keyboard shortcuts"),
    ];
    let mut shortcuts: Vec<(&'static str, &'static str)> = raw_shortcuts
        .iter()
        .map(|&(k, d)| (i18n::tr(k), i18n::tr(d)))
        .collect();
    shortcuts.push((
        "H / M,  Ctrl+S",
        tl("Highlight & Annotate / Save overwrite", "Виділення та анотації / Зберегти поверх"),
    ));
    let mut key_col_w = dp(185, scale);
    let mut desc_col_w = dp(260, scale);
    for &(k, d) in &shortcuts {
        key_col_w = key_col_w.max(text.measure_width(k, f_body, scale, FontRole::UiBold) + dp(8, scale));
        desc_col_w = desc_col_w.max(text.measure_width(d, f_body, scale, FontRole::UiRegular));
    }
    let mw = dp(520, scale)
        .max(key_col_w + desc_col_w + dp(48, scale))
        .min(win_w - dp(40, scale));
    key_col_w = key_col_w.min((mw - dp(64, scale)) / 2);
    let mh = dp(470, scale).min(win_h - dp(40, scale));
    let mx = (win_w - mw) / 2;
    let my = (win_h - mh) / 2;
    surf.fill_rect(mx, my, mw, mh, pal.bar);
    surf.stroke_rect(mx, my, mw, mh, dp(1, scale).max(1), pal.menu_border);

    // Canonical strict 90-degree sharp-corner NFUA 3x3 emblem (Rule #1!)
    let emb_sz = dp(30, scale);
    surf.draw_nfua_logo_3x3(mx + dp(18, scale), my + dp(14, scale), emb_sz);

    surf.draw_text(
        text,
        mx + dp(58, scale),
        my + dp(12, scale) + tasc,
        mx + mw - dp(16, scale),
        i18n::tr("NFUA Photo Viewer"),
        f_title,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    surf.draw_text(
        text,
        mx + dp(58, scale),
        my + dp(12, scale) + tlh + dp(2, scale) + basc,
        mx + mw - dp(16, scale),
        i18n::tr("Native X11 Picture Viewer  \u{00b7}  Keyboard Shortcuts"),
        f_body,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );
    let div_y = my + dp(56, scale);
    surf.fill_rect(mx, div_y, mw, dp(1, scale).max(1), pal.line);

    let mut y = div_y + dp(12, scale);
    let max_y = my + mh - dp(50, scale);
    for &(k, desc) in &shortcuts {
        if y + blh > max_y {
            break;
        }
        surf.draw_text(text, mx + dp(18, scale), y + basc, mx + dp(18, scale) + key_col_w, k, f_body, scale, FontRole::UiBold, pal.text);
        surf.draw_text(text, mx + dp(24, scale) + key_col_w, y + basc, mx + mw - dp(16, scale), desc, f_body, scale, FontRole::UiRegular, pal.dim);
        y += blh + dp(5, scale);
    }

    let ok_lbl = i18n::tr("OK");
    let ok_tw = text.measure_width(ok_lbl, f_body, scale, FontRole::UiRegular);
    let btn_w = dp(80, scale).max(ok_tw + dp(28, scale));
    let btn_h = dp(28, scale);
    let ok_r = Rect {
        x: mx + mw - btn_w - dp(16, scale),
        y: my + mh - btn_h - dp(12, scale),
        w: btn_w,
        h: btn_h,
    };
    draw_modal_button(surf, text, ok_r, ok_lbl, true, false, hover == Some(HitAction::ModalOk), scale, pal);
    hits.push(HitTarget {
        rect: ok_r,
        action: HitAction::ModalOk,
        enabled: true,
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_modal_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    default: bool,
    danger: bool,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) {
    let bg = if danger {
        if hovered { (0xf0, 0x28, 0x38) } else { pal.red }
    } else if hovered {
        pal.btn_hover
    } else {
        pal.btn
    };
    let fg = if danger { (255, 255, 255) } else { pal.text };
    let bdr = if danger {
        pal.red
    } else if default {
        pal.accent
    } else if hovered {
        pal.btn_hover_border
    } else {
        pal.btn_border
    };
    surf.fill_rect(r.x, r.y, r.w, r.h, bg);
    surf.stroke_rect(r.x, r.y, r.w, r.h, dp(if default && !danger { 2 } else { 1 }, scale).max(1), bdr);

    let font_px = 9.0 * PT_TO_PX;
    let tw = text.measure_width(label, font_px, scale, FontRole::UiRegular);
    let ty = text.optical_baseline_y(r.y, r.h, font_px, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        r.x + (r.w - tw) / 2,
        ty,
        r.x + r.w,
        label,
        font_px,
        scale,
        FontRole::UiRegular,
        fg,
    );
}

// ---------------------------------------------------------------------------
// Native Dropdown & Context Menu Builders (matching `viewer.py`)
// ---------------------------------------------------------------------------

pub fn build_folder_action_submenu(prefix: &str, folders: &[(String, std::path::PathBuf)]) -> Vec<MenuItem> {
    let mut items: Vec<MenuItem> = folders
        .iter()
        .enumerate()
        .map(|(i, (lbl, _))| MenuItem::action(format!("{prefix}_dir_{i}"), lbl.clone()))
        .collect();
    if !items.is_empty() {
        items.push(MenuItem::Separator);
    }
    items.push(MenuItem::action(format!("{prefix}_browse"), i18n::tr("Choose folder...")));
    items
}

pub fn build_file_menu(
    have: bool,
    can_paint: bool,
    can_annotate: bool,
    annotate_mode: bool,
    current_dirty: bool,
    undo_label: Option<&str>,
    folders: &[(String, std::path::PathBuf)],
) -> Vec<MenuItem> {
    let mut items = vec![
        MenuItem::action("open_dialog", i18n::tr("Open...")).with_shortcut("Ctrl+O"),
        MenuItem::action("toggle_annotate", tl("Highlight / Annotate", "Виділення / Анотації"))
            .with_shortcut("H")
            .with_enabled(can_annotate)
            .with_mark(if annotate_mode { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("save_annotations", i18n::tr("Save"))
            .with_shortcut("Ctrl+S")
            .with_enabled(current_dirty),
        MenuItem::action("make_copy", i18n::tr("Make a copy..."))
            .with_shortcut(if current_dirty || annotate_mode { "Ctrl+Shift+S" } else { "Ctrl+S" })
            .with_enabled(have),
        MenuItem::action("copy", i18n::tr("Copy")).with_shortcut("Ctrl+C").with_enabled(have),
        MenuItem::action("copy_path", i18n::tr("Copy as path")).with_shortcut("Ctrl+Shift+C").with_enabled(have),
        MenuItem::action("show_folder", i18n::tr("Show in folder")).with_shortcut("Ctrl+E").with_enabled(have),
        MenuItem::action("edit_paint", i18n::tr("Edit in Paint")).with_shortcut("E").with_enabled(can_paint),
        MenuItem::Separator,
        MenuItem::submenu(i18n::tr("Move to"), build_folder_action_submenu("move_to", folders)).with_enabled(have),
        MenuItem::submenu(i18n::tr("Copy to"), build_folder_action_submenu("copy_to", folders)).with_enabled(have),
        MenuItem::Separator,
        MenuItem::action("delete", i18n::tr("Delete")).with_shortcut("Del").with_enabled(have).with_danger(),
    ];
    if let Some(ul) = undo_label {
        items.push(MenuItem::action("undo", ul).with_shortcut("Ctrl+Z"));
    }
    items.extend([
        MenuItem::Separator,
        MenuItem::action("properties", i18n::tr("Properties")).with_shortcut("Alt+Return").with_enabled(have),
        MenuItem::Separator,
        MenuItem::action("exit", i18n::tr("Exit")).with_shortcut("Ctrl+W"),
    ]);
    items
}

pub fn build_open_menu(
    have: bool,
    can_paint: bool,
    open_with_apps: &[crate::media::OpenWithApp],
) -> Vec<MenuItem> {
    let mut items = vec![MenuItem::action("edit_paint", i18n::tr("NFUA Paint")).with_enabled(can_paint)];
    if have && !open_with_apps.is_empty() {
        items.push(MenuItem::Separator);
        for (i, app) in open_with_apps.iter().enumerate() {
            if app.desktop_id.to_ascii_lowercase().contains("nfua-paint") {
                continue;
            }
            items.push(MenuItem::action(format!("open_app_{i}"), app.name.clone()));
        }
    }
    items.push(MenuItem::Separator);
    items.push(MenuItem::action("open_default_ext", i18n::tr("Open with system default")).with_enabled(have));
    items.push(MenuItem::action("show_folder", i18n::tr("Show in folder")).with_shortcut("Ctrl+E").with_enabled(have));
    items
}

pub fn build_view_menu(cfg: &ViewerConfig, fullscreen: bool, has_items: bool) -> Vec<MenuItem> {
    let trans_items = vec![
        MenuItem::action("trans_checker", i18n::tr("Checkerboard")).with_mark(if cfg.transparency == "checker" { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("trans_dark", i18n::tr("Dark")).with_mark(if cfg.transparency == "dark" { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("trans_light", i18n::tr("Light")).with_mark(if cfg.transparency == "light" { MenuMark::Radio } else { MenuMark::None }),
    ];
    vec![
        MenuItem::action("toggle_info", i18n::tr("Info panel"))
            .with_shortcut("I")
            .with_mark(if cfg.info_panel { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("toggle_filmstrip", i18n::tr("Filmstrip"))
            .with_shortcut("F")
            .with_mark(if cfg.filmstrip { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("toggle_videos", i18n::tr("Show video clips with the pictures"))
            .with_mark(if cfg.show_videos { MenuMark::Check } else { MenuMark::None }),
        MenuItem::Separator,
        MenuItem::action("toggle_full", i18n::tr("Full screen"))
            .with_shortcut("F11")
            .with_mark(if fullscreen { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("start_slideshow", i18n::tr("Play slide show"))
            .with_shortcut("F5")
            .with_enabled(has_items),
        MenuItem::Separator,
        MenuItem::submenu(i18n::tr("Transparent areas"), trans_items),
        MenuItem::Separator,
        MenuItem::action("help_about", i18n::tr("Keyboard shortcuts & About")).with_shortcut("F1"),
    ]
}

pub fn build_zoom_menu(
    is_fit: bool,
    eff_zoom: f32,
    min_zoom: f32,
    max_zoom: f32,
    cfg: &ViewerConfig,
) -> Vec<MenuItem> {
    let mut items = vec![
        MenuItem::action("zoom_fit", i18n::tr("Fit to window"))
            .with_shortcut("Ctrl+0")
            .with_mark(if is_fit { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("zoom_fill", i18n::tr("Fill window")).with_shortcut("Ctrl+9"),
        MenuItem::Separator,
    ];
    for p in [25, 50, 100, 200, 400, 800] {
        let z = p as f32 / 100.0;
        let ok = z >= min_zoom - 1e-4 && z <= max_zoom + 1e-4;
        let label = if p == 100 {
            i18n::tr("100%   (actual size)").to_string()
        } else {
            format!("{p}%")
        };
        let mut it = MenuItem::action(format!("zoom_pct_{p}"), label)
            .with_enabled(ok)
            .with_mark(if !is_fit && (eff_zoom - z).abs() < 1e-3 {
                MenuMark::Check
            } else {
                MenuMark::None
            });
        if p == 100 {
            it = it.with_shortcut("Ctrl+1");
        }
        items.push(it);
    }
    items.push(MenuItem::Separator);
    items.push(
        MenuItem::action("toggle_keep_zoom", i18n::tr("Keep zoom when changing pictures"))
            .with_mark(if cfg.keep_zoom { MenuMark::Check } else { MenuMark::None }),
    );
    items.push(
        MenuItem::action("toggle_smooth_zoom", i18n::tr("Smooth zooming"))
            .with_mark(if cfg.smooth_zoom { MenuMark::Check } else { MenuMark::None }),
    );
    items
}

#[allow(clippy::too_many_arguments)]
pub fn build_canvas_context_menu(
    have: bool,
    ok: bool,
    can_paint: bool,
    annotate_mode: bool,
    current_dirty: bool,
    fullscreen: bool,
    has_items: bool,
    animated: bool,
    anim_paused: bool,
    cfg: &ViewerConfig,
    folders: &[(String, std::path::PathBuf)],
    open_with_apps: &[crate::media::OpenWithApp],
) -> Vec<MenuItem> {
    let zoom_sub = vec![
        MenuItem::action("zoom_fit", i18n::tr("Fit to window")).with_shortcut("Ctrl+0").with_enabled(ok),
        MenuItem::action("zoom_actual", i18n::tr("Actual size")).with_shortcut("Ctrl+1").with_enabled(ok),
        MenuItem::action("zoom_fill", i18n::tr("Fill window")).with_shortcut("Ctrl+9").with_enabled(ok),
        MenuItem::action("zoom_toggle", i18n::tr("Fit / actual size")).with_shortcut("Z").with_enabled(ok),
        MenuItem::Separator,
        MenuItem::action("toggle_keep_zoom", i18n::tr("Keep zoom when changing pictures"))
            .with_mark(if cfg.keep_zoom { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("toggle_smooth_zoom", i18n::tr("Smooth zooming"))
            .with_mark(if cfg.smooth_zoom { MenuMark::Check } else { MenuMark::None }),
    ];
    let trans_sub = vec![
        MenuItem::action("trans_checker", i18n::tr("Checkerboard")).with_mark(if cfg.transparency == "checker" { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("trans_dark", i18n::tr("Dark")).with_mark(if cfg.transparency == "dark" { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("trans_light", i18n::tr("Light")).with_mark(if cfg.transparency == "light" { MenuMark::Radio } else { MenuMark::None }),
    ];
    let mut items = vec![
        MenuItem::action("toggle_annotate", tl("Highlight / Annotate", "Виділення / Анотації"))
            .with_shortcut("H")
            .with_enabled(ok)
            .with_mark(if annotate_mode { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("save_annotations", i18n::tr("Save"))
            .with_shortcut("Ctrl+S")
            .with_enabled(current_dirty),
        MenuItem::Separator,
        MenuItem::action("show_folder", i18n::tr("Show in folder")).with_shortcut("Ctrl+E").with_enabled(have),
        MenuItem::action("edit_paint", i18n::tr("Edit in Paint")).with_shortcut("E").with_enabled(can_paint),
        MenuItem::submenu(i18n::tr("Open with"), build_open_menu(have, can_paint, open_with_apps)).with_enabled(have),
        MenuItem::Separator,
        MenuItem::action("copy", i18n::tr("Copy")).with_shortcut("Ctrl+C").with_enabled(have),
        MenuItem::action("copy_path", i18n::tr("Copy as path")).with_shortcut("Ctrl+Shift+C").with_enabled(have),
        MenuItem::action("make_copy", i18n::tr("Make a copy..."))
            .with_shortcut(if current_dirty || annotate_mode { "Ctrl+Shift+S" } else { "Ctrl+S" })
            .with_enabled(have),
        MenuItem::submenu(i18n::tr("Move to"), build_folder_action_submenu("move_to", folders)).with_enabled(have),
        MenuItem::submenu(i18n::tr("Copy to"), build_folder_action_submenu("copy_to", folders)).with_enabled(have),
        MenuItem::Separator,
        MenuItem::action("rot_cw", i18n::tr("Rotate clockwise")).with_shortcut("Ctrl+.").with_enabled(ok),
        MenuItem::action("rot_ccw", i18n::tr("Rotate counterclockwise")).with_shortcut("Ctrl+,").with_enabled(ok),
        MenuItem::action("flip_h", i18n::tr("Flip horizontal")).with_shortcut("Shift+H").with_enabled(ok),
        MenuItem::action("flip_v", i18n::tr("Flip vertical")).with_shortcut("V").with_enabled(ok),
        MenuItem::Separator,
        MenuItem::submenu(i18n::tr("Zoom"), zoom_sub),
        MenuItem::action("toggle_full", i18n::tr("Full screen"))
            .with_shortcut("F11")
            .with_mark(if fullscreen { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("start_slideshow", i18n::tr("Play slide show"))
            .with_shortcut("F5")
            .with_enabled(has_items),
    ];
    if animated {
        items.push(
            MenuItem::action("toggle_anim_pause", i18n::tr("Pause animation"))
                .with_shortcut("Space")
                .with_mark(if anim_paused { MenuMark::Check } else { MenuMark::None }),
        );
    }
    items.extend([
        MenuItem::submenu(i18n::tr("Transparent areas"), trans_sub),
        MenuItem::Separator,
        MenuItem::action("delete", i18n::tr("Delete")).with_shortcut("Del").with_enabled(have).with_danger(),
        MenuItem::Separator,
        MenuItem::action("properties", i18n::tr("Properties")).with_shortcut("Alt+Return").with_enabled(have),
    ]);
    items
}

pub fn build_slideshow_menu(paused: bool, cfg: &ViewerConfig) -> Vec<MenuItem> {
    vec![
        MenuItem::action("slide_toggle", i18n::tr(if paused { "Play" } else { "Pause" })).with_shortcut("Space"),
        MenuItem::action("nav_next", i18n::tr("Next")).with_shortcut("Right"),
        MenuItem::action("nav_prev", i18n::tr("Back")).with_shortcut("Left"),
        MenuItem::Separator,
        MenuItem::action("toggle_shuffle", i18n::tr("Shuffle"))
            .with_mark(if cfg.shuffle { MenuMark::Check } else { MenuMark::None }),
        MenuItem::action("toggle_loop", i18n::tr("Loop"))
            .with_mark(if cfg.loop_show { MenuMark::Check } else { MenuMark::None }),
        MenuItem::Separator,
        MenuItem::action("speed_7000", i18n::tr("Slide show speed: Slow"))
            .with_mark(if cfg.slideshow_speed == 7000 { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("speed_4000", i18n::tr("Slide show speed: Medium"))
            .with_mark(if cfg.slideshow_speed == 4000 { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::action("speed_2000", i18n::tr("Slide show speed: Fast"))
            .with_mark(if cfg.slideshow_speed == 2000 { MenuMark::Radio } else { MenuMark::None }),
        MenuItem::Separator,
        MenuItem::action("exit_full", i18n::tr("Exit")).with_shortcut("Esc"),
    ]
}
