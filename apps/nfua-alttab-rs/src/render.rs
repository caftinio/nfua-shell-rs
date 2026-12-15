//! 100% pixel-perfect 200% HiDPI renderer for Alt+Tab panel (`panel.py`) and
//! Task View Dark/Light (`taskview.py`) over `nfua_common_rs::{ShmSurface, TextEngine}`.

use crate::layout::{
    PanelLayout, TaskViewLayout, TilePalette, TileRect, TvDragTarget, BIG_ICON, FRAME, ICON, PAD,
    TITLE_H,
};
use crate::windows::{WinInfo, WindowTracker, ALL_DESKTOPS};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use x11rb::rust_connection::RustConnection;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TvHover {
    NewDesktop,
    Desk { idx: usize, on_close: bool },
    Win { idx: usize, on_close: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TvFocus {
    Grid,
    Strip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TvDragVisual {
    pub win_idx: usize,
    pub x_phys: i32,
    pub y_phys: i32,
    pub target: Option<TvDragTarget>,
}

#[inline]
fn scale_px(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

/// Crisp antialiased diagonal `×` matching Qt's `QPainter::Antialiasing` stroke (`panel.py:138-143`).
fn draw_aa_x_mark(
    surface: &mut ShmSurface,
    cx: i32,
    cy: i32,
    cw: i32,
    ch: i32,
    scale: f32,
    rgb: (u8, u8, u8),
) {
    let m = (cw - scale_px(10, scale)) / 2;
    let x0 = (cx + m) as f32;
    let y0 = (cy + m) as f32;
    let x1 = (cx + cw - m) as f32;
    let y1 = (cy + ch - m) as f32;
    let half_w = (scale.max(1.0) * 0.55).max(0.55);

    draw_aa_segment(surface, x0, y0, x1, y1, half_w, rgb);
    draw_aa_segment(surface, x1, y0, x0, y1, half_w, rgb);
}

fn draw_aa_segment(
    surface: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    half_w: f32,
    rgb: (u8, u8, u8),
) {
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    if bw <= 0 || bh <= 0 {
        return;
    }
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len_sq = dx * dx + dy * dy;
    if len_sq < 1e-4 {
        return;
    }
    let pad = (half_w + 1.5).ceil() as i32;
    let min_x = (x0.min(x1).floor() as i32 - pad).max(0);
    let max_x = (x0.max(x1).ceil() as i32 + pad).min(bw - 1);
    let min_y = (y0.min(y1).floor() as i32 - pad).max(0);
    let max_y = (y0.max(y1).ceil() as i32 + pad).min(bh - 1);

    let stride = bw as usize;
    let buf = surface.pixels_mut();
    let (sr, sg, sb) = (rgb.0 as f32, rgb.1 as f32, rgb.2 as f32);

    for py in min_y..=max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            let t = (((fx - x0) * dx + (fy - y0) * dy) / len_sq).clamp(0.0, 1.0);
            let proj_x = x0 + t * dx;
            let proj_y = y0 + t * dy;
            let dist = ((fx - proj_x).powi(2) + (fy - proj_y).powi(2)).sqrt();
            let cov = (half_w + 0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let off = ((py as usize) * stride + (px as usize)) * 4;
            let inv = 1.0 - cov;
            buf[off] = (sb * cov + buf[off] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            buf[off + 1] = (sg * cov + buf[off + 1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            buf[off + 2] = (sr * cov + buf[off + 2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            buf[off + 3] = 255;
        }
    }
}

/// Blit a BGRA thumbnail clipped to `(clip_x, clip_y, clip_w, clip_h)`.
#[allow(clippy::too_many_arguments)]
fn blit_bgra_clipped(
    surface: &mut ShmSurface,
    src_bgra: &[u8],
    src_w: u32,
    src_h: u32,
    dst_x: i32,
    dst_y: i32,
    dst_w: u32,
    dst_h: u32,
    clip_x: i32,
    clip_y: i32,
    clip_w: i32,
    clip_h: i32,
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let x0 = dst_x.max(clip_x).max(0);
    let y0 = dst_y.max(clip_y).max(0);
    let x1 = (dst_x + dst_w as i32).min(clip_x + clip_w).min(bw);
    let y1 = (dst_y + dst_h as i32).min(clip_y + clip_h).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = surface.width() as usize;
    let buf = surface.pixels_mut();
    let sx_ratio = src_w as f32 / dst_w as f32;
    let sy_ratio = src_h as f32 / dst_h as f32;
    let sw_max = (src_w - 1) as usize;
    let sh_max = (src_h - 1) as usize;

    for py in y0..y1 {
        let sy = (((py - dst_y) as f32 + 0.5) * sy_ratio - 0.5).clamp(0.0, sh_max as f32) as usize;
        let srow = sy * src_w as usize;
        let drow = py as usize * stride;
        for px in x0..x1 {
            let sx =
                (((px - dst_x) as f32 + 0.5) * sx_ratio - 0.5).clamp(0.0, sw_max as f32) as usize;
            let soff = (srow + sx) * 4;
            let doff = (drow + px as usize) * 4;
            if soff + 3 < src_bgra.len() && doff + 3 < buf.len() {
                buf[doff] = src_bgra[soff];
                buf[doff + 1] = src_bgra[soff + 1];
                buf[doff + 2] = src_bgra[soff + 2];
                buf[doff + 3] = 255;
            }
        }
    }
}

/// Fast 1:1 exact-size BGRA alpha-over blit when icon is already decoded at target_px.
fn blit_icon_fast(
    surface: &mut ShmSurface,
    src_bgra: &[u8],
    src_size: (u32, u32),
    dst_pos: (i32, i32),
    dst_size: (u32, u32),
) {
    let (src_w, src_h) = src_size;
    let (dst_x, dst_y) = dst_pos;
    let (dst_w, dst_h) = dst_size;
    if src_w != dst_w || src_h != dst_h {
        surface.blit_bgra_scaled(src_bgra, src_w, src_h, dst_x, dst_y, dst_w, dst_h, true);
        return;
    }
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let x0 = dst_x.max(0);
    let y0 = dst_y.max(0);
    let x1 = (dst_x + dst_w as i32).min(bw);
    let y1 = (dst_y + dst_h as i32).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = surface.width() as usize;
    let s_stride = src_w as usize;
    let buf = surface.pixels_mut();
    for py in y0..y1 {
        let sy = (py - dst_y) as usize;
        let srow = sy * s_stride;
        let drow = py as usize * stride;
        for px in x0..x1 {
            let sx = (px - dst_x) as usize;
            let soff = (srow + sx) * 4;
            let a = src_bgra[soff + 3] as u32;
            if a == 0 {
                continue;
            }
            let doff = (drow + px as usize) * 4;
            if a == 255 {
                buf[doff] = src_bgra[soff];
                buf[doff + 1] = src_bgra[soff + 1];
                buf[doff + 2] = src_bgra[soff + 2];
                buf[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                buf[doff] = ((src_bgra[soff] as u32 * a + buf[doff] as u32 * inv + 127) / 255) as u8;
                buf[doff + 1] =
                    ((src_bgra[soff + 1] as u32 * a + buf[doff + 1] as u32 * inv + 127) / 255) as u8;
                buf[doff + 2] =
                    ((src_bgra[soff + 2] as u32 * a + buf[doff + 2] as u32 * inv + 127) / 255) as u8;
                buf[doff + 3] = 255;
            }
        }
    }
}

/// Shared tile painter mirroring `panel.py::paint_tile` 1:1 (used by Alt+Tab, Snap Assist, Task View).
#[allow(clippy::too_many_arguments)]
fn paint_tile(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    tracker: &mut WindowTracker,
    conn: &RustConnection,
    win: &WinInfo,
    t: &TileRect,
    pal: &TilePalette,
    selected: bool,
    hovered: bool,
    hover_close: bool,
    pressed: bool,
    pressed_close: bool,
    scale: f32,
    font_px: f32,
) {
    let tx = scale_px(t.x, scale);
    let ty = scale_px(t.y, scale);
    let tw = scale_px(t.w, scale);
    let th = scale_px(t.h, scale);

    if pressed {
        surface.fill_rect(tx, ty, tw, th, pal.current);
    } else if hovered {
        surface.fill_rect(tx, ty, tw, th, pal.hover);
    }

    // Small 16-logical-px app icon
    let icon_phys = scale_px(ICON, scale).max(8) as u32;
    let ix = tx + scale_px(PAD, scale);
    let iy = ty + scale_px(PAD + (TITLE_H - ICON) / 2, scale);
    if let Some(ic) = tracker.icon_for(conn, win, icon_phys) {
        blit_icon_fast(
            surface,
            &ic.bgra,
            (ic.width, ic.height),
            (ix, iy),
            (icon_phys, icon_phys),
        );
    }

    // Window title rendered via dual-mode FreeType TextEngine (physical-pixel layout)
    let text_x = tx + scale_px(PAD + ICON + 8, scale);
    let mut text_w = (tw - scale_px(2 * PAD + ICON + 8, scale)).max(1);
    if hovered {
        // Keep the elided title (and its `…`) clear of the close button drawn on hover.
        text_w = text_w.min(scale_px(t.title_right(true), scale) - text_x).max(1);
    }
    let prefix = match win.title.char_indices().nth(300) {
        Some((idx, _)) => &win.title[..idx],
        None => win.title.as_str(),
    };
    let mut clean_title = String::with_capacity(prefix.len().min(64));
    for word in prefix.split_whitespace() {
        if !clean_title.is_empty() {
            clean_title.push(' ');
        }
        clean_title.push_str(word);
    }

    if let Some(ref mut eng) = text {
        let elided = eng.elide_right(&clean_title, text_w, font_px, scale, FontRole::UiRegular);
        let title_box_top = ty + scale_px(PAD, scale);
        let title_box_h = scale_px(TITLE_H, scale);
        let baseline = eng.optical_baseline_y(
            title_box_top,
            title_box_h,
            font_px,
            scale,
            FontRole::UiRegular,
        );
        surface.draw_text(
            eng,
            text_x,
            baseline,
            text_x + text_w,
            &elided,
            font_px,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }

    // Thumbnail box (centered aspect-preserving image, or empty box + big app icon)
    let bx = scale_px(t.tx, scale);
    let by = scale_px(t.ty, scale);
    let bw = scale_px(t.tw, scale).max(1) as u32;
    let bh = scale_px(t.th, scale).max(1) as u32;

    if let Some(img) = tracker.thumbs.get(&win.xid) {
        let kx = bw as f32 / img.width.max(1) as f32;
        let ky = bh as f32 / img.height.max(1) as f32;
        let k = kx.min(ky);
        let dw = ((img.width as f32 * k).round() as u32).clamp(1, bw);
        let dh = ((img.height as f32 * k).round() as u32).clamp(1, bh);
        let dx = bx + ((bw - dw) / 2) as i32;
        let dy = by + ((bh - dh) / 2) as i32;
        surface.blit_bgra_scaled(&img.bgra, img.width, img.height, dx, dy, dw, dh, false);
    } else {
        surface.fill_rect(bx, by, bw as i32, bh as i32, pal.empty);
        let big_logical = if t.th >= BIG_ICON + 16 {
            BIG_ICON
        } else if t.th >= 40 {
            32
        } else {
            ICON
        };
        let icon_sz = scale_px(big_logical, scale).max(16) as u32;
        if let Some(ic) = tracker.icon_for(conn, win, icon_sz) {
            let dx = bx + ((bw as i32 - icon_sz as i32) / 2);
            let dy = by + ((bh as i32 - icon_sz as i32) / 2);
            blit_icon_fast(
                surface,
                &ic.bgra,
                (ic.width, ic.height),
                (dx, dy),
                (icon_sz, icon_sz),
            );
        }
    }

    // Selection / press frame (2 logical px flush around tile)
    if pressed {
        let f = scale_px(FRAME, scale).max(1);
        surface.stroke_rect(tx, ty, tw, th, f, pal.accent);
    } else if selected {
        let f = scale_px(FRAME, scale).max(1);
        surface.stroke_rect(tx, ty, tw, th, f, pal.frame);
    }

    // Hover close button at exact `close_rect` (`x + w - CLOSE - FRAME, y + FRAME`)
    if hovered {
        let (cx_l, cy_l, cw_l, ch_l) = t.close_rect();
        let (cx, cy, cw, ch) = (
            scale_px(cx_l, scale),
            scale_px(cy_l, scale),
            scale_px(cw_l, scale),
            scale_px(ch_l, scale),
        );
        let bg = if pressed_close {
            (0xb8, 0x0d, 0x1b)
        } else if hover_close {
            pal.close_hot
        } else {
            pal.close_idle
        };
        surface.fill_rect(cx, cy, cw, ch, bg);
        let mark = if hover_close || pressed_close {
            pal.close_x_hot
        } else {
            pal.close_x
        };
        draw_aa_x_mark(surface, cx, cy, cw, ch, scale, mark);
    }
}

/// Render the classic Alt+Tab / Snap Assist panel (`panel.py::Panel.paint`).
#[allow(clippy::too_many_arguments)]
pub fn render_alttab_panel(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    tracker: &mut WindowTracker,
    conn: &RustConnection,
    wins: &[WinInfo],
    lay: &PanelLayout,
    pal: &TilePalette,
    sel: usize,
    hover: Option<usize>,
    hover_close: bool,
    pressed: Option<(u8, Option<usize>, bool)>,
    scale: f32,
    font_px: f32,
) {
    let pw = scale_px(lay.panel_w, scale).max(1) as u32;
    let ph = scale_px(lay.panel_h, scale).max(1) as u32;
    surface.ensure_size(conn, pw, ph);

    surface.clear(pal.bg);
    surface.stroke_rect(0, 0, pw as i32, ph as i32, scale_px(1, scale).max(1), pal.border);

    for (i, (win, t)) in wins.iter().zip(lay.tiles.iter()).enumerate() {
        let is_hovered = hover == Some(i);
        let is_selected = sel == i;
        let is_pressed =
            matches!(pressed, Some((1, Some(p), false)) if p == i) && is_hovered && !hover_close;
        let is_pressed_close =
            matches!(pressed, Some((1, Some(p), true)) if p == i) && is_hovered && hover_close;
        paint_tile(
            surface,
            text,
            tracker,
            conn,
            win,
            t,
            pal,
            is_selected,
            is_hovered,
            is_hovered && hover_close,
            is_pressed,
            is_pressed_close,
            scale,
            font_px,
        );
    }
}

/// Render full-workarea Task View (`taskview.py::View.paint`) in Dark or Light shell theme.
#[allow(clippy::too_many_arguments)]
pub fn render_taskview(
    surface: &mut ShmSurface,
    text: &mut Option<TextEngine>,
    tracker: &mut WindowTracker,
    conn: &RustConnection,
    grid_wins: &[WinInfo],
    stack_wins: &[WinInfo],
    lay: &TaskViewLayout,
    desk_labels: &[String],
    cur_desk: usize,
    preview_desk: Option<usize>,
    focus: TvFocus,
    sel: usize,
    dsel: isize,
    hover: Option<TvHover>,
    drag: Option<&TvDragVisual>,
    rename: Option<(usize, &str)>,
    pal: &TilePalette,
    desk_bg_rgb: (u8, u8, u8),
    area_phys_w: u32,
    area_phys_h: u32,
    scale: f32,
    font_px: f32,
) {
    let pw = area_phys_w.max(1);
    let ph = area_phys_h.max(1);
    surface.ensure_size(conn, pw, ph);

    // Background + top desktop strip
    surface.clear(pal.bg);
    surface.fill_rect(0, 0, pw as i32, scale_px(lay.strip_h, scale), pal.strip);

    // "+ New desktop" button
    let (nx_l, ny_l, nw_l, nh_l) = lay.new_box;
    let (nx, ny, nw, nh) = (
        scale_px(nx_l, scale),
        scale_px(ny_l, scale),
        scale_px(nw_l, scale),
        scale_px(nh_l, scale),
    );
    let drag_on_new = drag.is_some_and(|d| d.target == Some(TvDragTarget::NewDesktop));
    if hover == Some(TvHover::NewDesktop) || drag_on_new {
        surface.fill_rect(nx, ny, nw, nh, pal.hover);
    }
    if drag_on_new {
        surface.stroke_rect(nx, ny, nw, nh, scale_px(FRAME, scale).max(1), pal.accent);
    } else if focus == TvFocus::Strip && dsel == -1 {
        surface.stroke_rect(nx, ny, nw, nh, scale_px(FRAME, scale).max(1), pal.frame);
    }
    // Crisp 2-logical-px '+' icon (`taskview.py:142-145`)
    let cx = nx + scale_px(20, scale);
    let cy = ny + nh / 2;
    let arm = scale_px(7, scale);
    let thick = scale_px(2, scale).max(1);
    surface.fill_rect(cx - arm, cy - thick / 2, arm * 2 + 1, thick, pal.text);
    surface.fill_rect(cx - thick / 2, cy - arm, thick, arm * 2 + 1, pal.text);

    if let Some(ref mut eng) = text {
        let new_desk_lbl = i18n::tr("New desktop");
        let label_x = nx + scale_px(40, scale);
        let label_w = (nw - scale_px(48, scale)).max(1);
        let baseline = eng.optical_baseline_y(ny, nh, font_px, scale, FontRole::UiRegular);
        surface.draw_text(
            eng,
            label_x,
            baseline,
            label_x + label_w,
            new_desk_lbl,
            font_px,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }

    // Desktop tiles (shown when >= 2 desktops)
    let scr_w = tracker.screen_w.max(1) as f32;
    let border_px = scale_px(1, scale).max(1);
    let frame_px = scale_px(FRAME, scale).max(1);

    for (d, dt) in lay.desk_tiles.iter().enumerate() {
        let x = scale_px(dt.x, scale);
        let y = scale_px(dt.y, scale);
        let w = scale_px(dt.w, scale);
        let h = scale_px(dt.h, scale);
        let hov = matches!(hover, Some(TvHover::Desk { idx, .. }) if idx == d) && drag.is_none();
        let hov_close = matches!(
            hover,
            Some(TvHover::Desk { idx, on_close: true }) if idx == d
        ) && drag.is_none();
        let drag_on_desk = drag.is_some_and(|dg| dg.target == Some(TvDragTarget::Desktop(d)));

        if d == cur_desk {
            surface.fill_rect(x, y, w, h, pal.current);
        }
        if hov || preview_desk == Some(d) || drag_on_desk {
            surface.fill_rect(x, y, w, h, pal.hover);
        }

        // Desktop name (or inline rename input box)
        let (dnx_l, dny_l, dnw_l, dnh_l) = dt.name_box;
        let (dnx, dny, dnw, dnh) = (
            scale_px(dnx_l, scale),
            scale_px(dny_l, scale),
            scale_px(dnw_l, scale),
            scale_px(dnh_l, scale),
        );
        if let Some((rd, buf)) = rename.filter(|(rd, _)| *rd == d) {
            let _ = rd;
            surface.fill_rect(dnx, dny, dnw, dnh, pal.bg);
            surface.stroke_rect(dnx, dny, dnw, dnh, frame_px, pal.accent);
            if let Some(ref mut eng) = text {
                let shown = format!("{buf}|");
                let pad_i = scale_px(4, scale);
                let elided = eng.elide_right(&shown, (dnw - 2 * pad_i).max(8), font_px, scale, FontRole::UiRegular);
                let baseline = eng.optical_baseline_y(dny, dnh, font_px, scale, FontRole::UiRegular);
                surface.draw_text(
                    eng,
                    dnx + pad_i,
                    baseline,
                    dnx + dnw - pad_i,
                    &elided,
                    font_px,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        } else if let Some(ref mut eng) = text {
            let lbl = desk_labels
                .get(d)
                .map(String::as_str)
                .unwrap_or_else(|| i18n::t(MsgKey::Desktop));
            let elided = eng.elide_right(lbl, dnw, font_px, scale, FontRole::UiRegular);
            let baseline = eng.optical_baseline_y(dny, dnh, font_px, scale, FontRole::UiRegular);
            surface.draw_text(
                eng,
                dnx,
                baseline,
                dnx + dnw,
                &elided,
                font_px,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }

        // Miniature desktop preview box
        let bx = scale_px(dt.tx, scale);
        let by = scale_px(dt.ty, scale);
        let bw = scale_px(dt.tw, scale).max(1);
        let bh = scale_px(dt.th, scale).max(1);
        surface.fill_rect(bx, by, bw, bh, desk_bg_rgb);

        let k = bw as f32 / scr_w;
        for win in stack_wins {
            if win.minimized {
                continue;
            }
            if win.desktop != d as u32 && win.desktop != ALL_DESKTOPS {
                continue;
            }
            let rx = bx + ((win.geom_x as f32) * k).round() as i32;
            let ry = by + ((win.geom_y as f32) * k).round() as i32;
            let rw = ((win.w as f32) * k).round().max(1.0) as u32;
            let rh = ((win.h as f32) * k).round().max(1.0) as u32;
            if let Some(img) = tracker.thumbs.get(&win.xid) {
                blit_bgra_clipped(
                    surface,
                    &img.bgra,
                    img.width,
                    img.height,
                    rx,
                    ry,
                    rw,
                    rh,
                    bx,
                    by,
                    bw,
                    bh,
                );
            } else {
                let cx0 = rx.max(bx);
                let cy0 = ry.max(by);
                let cx1 = (rx + rw as i32).min(bx + bw);
                let cy1 = (ry + rh as i32).min(by + bh);
                if cx1 > cx0 && cy1 > cy0 {
                    surface.fill_rect(cx0, cy0, cx1 - cx0, cy1 - cy0, pal.empty);
                    surface.fill_rect(cx0, cy0, cx1 - cx0, border_px.min(cy1 - cy0), pal.border);
                }
            }
        }
        surface.stroke_rect(bx, by, bw, bh, border_px, pal.border);

        if drag_on_desk {
            surface.stroke_rect(x, y, w, h, frame_px, pal.accent);
        } else if focus == TvFocus::Strip && dsel == d as isize {
            surface.stroke_rect(x, y, w, h, frame_px, pal.frame);
        }

        if hov && lay.desk_tiles.len() > 1 {
            let (cx_l, cy_l, cw_l, ch_l) = dt.close_rect();
            let (dcx, dcy, dcw, dch) = (
                scale_px(cx_l, scale),
                scale_px(cy_l, scale),
                scale_px(cw_l, scale),
                scale_px(ch_l, scale),
            );
            let bg = if hov_close {
                pal.close_hot
            } else {
                pal.close_idle
            };
            surface.fill_rect(dcx, dcy, dcw, dch, bg);
            let mark = if hov_close { pal.close_x_hot } else { pal.close_x };
            draw_aa_x_mark(surface, dcx, dcy, dcw, dch, scale, mark);
        }
    }

    // Window grid tiles
    for (i, (win, t)) in grid_wins.iter().zip(lay.tiles.iter()).enumerate() {
        let hov = matches!(hover, Some(TvHover::Win { idx, .. }) if idx == i) && drag.is_none();
        let hov_close = matches!(
            hover,
            Some(TvHover::Win { idx, on_close: true }) if idx == i
        ) && drag.is_none();
        let selected = focus == TvFocus::Grid && sel == i;
        paint_tile(
            surface,
            text,
            tracker,
            conn,
            win,
            t,
            pal,
            selected,
            hov,
            hov_close,
            false,
            false,
            scale,
            font_px,
        );
    }

    // Floating half-size drag preview under pointer (`taskview.py` parity)
    if let Some(dg) = drag {
        if let (Some(win), Some(t)) = (grid_wins.get(dg.win_idx), lay.tiles.get(dg.win_idx)) {
            let dw = (scale_px(t.tw, scale) / 2).max(scale_px(64, scale)) as u32;
            let dh = (scale_px(t.th, scale) / 2).max(scale_px(40, scale)) as u32;
            let dx = dg.x_phys - (dw as i32) / 2;
            let dy = dg.y_phys - (dh as i32) / 2;
            if let Some(img) = tracker.thumbs.get(&win.xid) {
                surface.blit_bgra_scaled(&img.bgra, img.width, img.height, dx, dy, dw, dh, false);
            } else {
                surface.fill_rect(dx, dy, dw as i32, dh as i32, pal.empty);
            }
            surface.stroke_rect(dx, dy, dw as i32, dh as i32, frame_px, pal.accent);
        }
    }
}
