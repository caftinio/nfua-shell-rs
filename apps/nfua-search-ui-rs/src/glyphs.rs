//! Crisp 200% HiDPI UI-line vector glyphs, app/file icon resolution via `IconLoader`,
//! document badge fallback icons, and local PNG preview thumbnails.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use nfua_common_rs::assets;
use nfua_common_rs::icon_loader::{blit_rgba_to_bgra, IconLoader, IconPixmap};
use nfua_common_rs::modern_ui::{fill_rounded_rect, stroke_rounded_rect, ModernTokens};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;
use tiny_skia::{
    Color, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform,
};

use crate::model::{GlyphKind, SearchItem};

fn ink_center(rgba: &[u8], w: u32, h: u32) -> (f32, f32) {
    let mut min_x = w;
    let mut max_x = 0u32;
    let mut min_y = h;
    let mut max_y = 0u32;
    for y in 0..h {
        let row = (y as usize) * (w as usize);
        for x in 0..w {
            if rgba[(row + x as usize) * 4 + 3] > 0 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x <= max_x && min_y <= max_y {
        (
            (min_x + max_x + 1) as f32 / 2.0,
            (min_y + max_y + 1) as f32 / 2.0,
        )
    } else {
        (w as f32 / 2.0, h as f32 / 2.0)
    }
}

/// Draw a crisp UI-line glyph centered on `(cx, cy)` in physical pixels with `size_px` physical box.
pub fn draw_glyph(
    surf: &mut ShmSurface,
    icons: &mut IconLoader,
    kind: GlyphKind,
    cx: f32,
    cy: f32,
    size_px: f32,
    rgb: (u8, u8, u8),
) {
    let sz = (size_px.round() as u32).clamp(8, 256);
    // 1. User-assigned icon slot override in `~/.config/nfua/shell/icons.json`
    if let Some(resolved) = assets::resolve_slot_png(kind.slot_name(), sz, true) {
        if let Some(path_str) = resolved.path.to_str() {
            if let Some(pix) = icons.load(path_str, sz) {
                let (icx, icy) = if matches!(kind, GlyphKind::Search) {
                    ink_center(&pix.rgba, pix.w, pix.h)
                } else {
                    (pix.w as f32 / 2.0, pix.h as f32 / 2.0)
                };
                let x = (cx - icx).round() as i32;
                let y = (cy - icy).round() as i32;
                if resolved.tint {
                    blit_tinted_alpha(surf, x, y, pix, rgb);
                } else {
                    surf.blit_icon(x, y, pix);
                }
                return;
            }
        }
    }

    // 2. Crisp resolution-independent tiny-skia vector UI-line icons (1:1 with System UI Line set)
    let Some(mut pm) = Pixmap::new(sz, sz) else {
        return;
    };
    let s = sz as f32 / 24.0;
    let sw = (1.65 * s).max(1.25);
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, 255));
    paint.anti_alias = true;

    let stroke = Stroke {
        width: sw,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };

    let stroke_path = |pm: &mut Pixmap, pb: PathBuilder, st: &Stroke| {
        if let Some(path) = pb.finish() {
            pm.stroke_path(&path, &paint, st, Transform::identity(), None);
        }
    };
    let fill_path = |pm: &mut Pixmap, pb: PathBuilder| {
        if let Some(path) = pb.finish() {
            pm.fill_path(&path, &paint, tiny_skia::FillRule::Winding, Transform::identity(), None);
        }
    };

    match kind {
        GlyphKind::Search => {
            let mut pb = PathBuilder::new();
            pb.push_circle(10.5 * s, 10.5 * s, 6.2 * s);
            stroke_path(&mut pm, pb, &stroke);
            let mut pb2 = PathBuilder::new();
            pb2.move_to(15.2 * s, 15.2 * s);
            pb2.line_to(20.5 * s, 20.5 * s);
            stroke_path(&mut pm, pb2, &stroke);
        }
        GlyphKind::More => {
            let r = (1.45 * s).max(1.2);
            for dx in [5.5f32, 12.0, 18.5] {
                let mut pb = PathBuilder::new();
                pb.push_circle(dx * s, 12.0 * s, r);
                fill_path(&mut pm, pb);
            }
        }
        GlyphKind::ChevronRight => {
            let mut pb = PathBuilder::new();
            pb.move_to(8.5 * s, 5.0 * s);
            pb.line_to(15.5 * s, 12.0 * s);
            pb.line_to(8.5 * s, 19.0 * s);
            stroke_path(&mut pm, pb, &stroke);
        }
        GlyphKind::ChevronLeft => {
            let mut pb = PathBuilder::new();
            pb.move_to(15.5 * s, 5.0 * s);
            pb.line_to(8.5 * s, 12.0 * s);
            pb.line_to(15.5 * s, 19.0 * s);
            stroke_path(&mut pm, pb, &stroke);
        }
        GlyphKind::ChevronDown => {
            let mut pb = PathBuilder::new();
            pb.move_to(5.0 * s, 8.5 * s);
            pb.line_to(12.0 * s, 15.5 * s);
            pb.line_to(19.0 * s, 8.5 * s);
            stroke_path(&mut pm, pb, &stroke);
        }
        GlyphKind::OpenExternal => {
            let mut pb = PathBuilder::new();
            pb.move_to(13.5 * s, 5.0 * s);
            pb.line_to(5.0 * s, 5.0 * s);
            pb.line_to(5.0 * s, 19.0 * s);
            pb.line_to(19.0 * s, 19.0 * s);
            pb.line_to(19.0 * s, 11.5 * s);
            stroke_path(&mut pm, pb, &stroke);
            let mut pb2 = PathBuilder::new();
            pb2.move_to(12.0 * s, 12.0 * s);
            pb2.line_to(19.5 * s, 4.5 * s);
            pb2.move_to(14.5 * s, 4.5 * s);
            pb2.line_to(19.5 * s, 4.5 * s);
            pb2.line_to(19.5 * s, 9.5 * s);
            stroke_path(&mut pm, pb2, &stroke);
        }
        GlyphKind::RunAdmin => {
            // Shield outline + inner plus
            let mut pb = PathBuilder::new();
            pb.move_to(12.0 * s, 3.0 * s);
            pb.line_to(19.0 * s, 6.0 * s);
            pb.line_to(19.0 * s, 12.2 * s);
            pb.cubic_to(19.0 * s, 16.5 * s, 15.8 * s, 19.6 * s, 12.0 * s, 21.0 * s);
            pb.cubic_to(8.2 * s, 19.6 * s, 5.0 * s, 16.5 * s, 5.0 * s, 12.2 * s);
            pb.line_to(5.0 * s, 6.0 * s);
            pb.close();
            stroke_path(&mut pm, pb, &stroke);
            let mut pb2 = PathBuilder::new();
            pb2.move_to(12.0 * s, 8.5 * s);
            pb2.line_to(12.0 * s, 15.0 * s);
            pb2.move_to(8.8 * s, 11.8 * s);
            pb2.line_to(15.2 * s, 11.8 * s);
            stroke_path(&mut pm, pb2, &stroke);
        }
        GlyphKind::FolderOpen => {
            let mut pb = PathBuilder::new();
            pb.move_to(3.5 * s, 6.5 * s);
            pb.line_to(9.5 * s, 6.5 * s);
            pb.line_to(11.5 * s, 8.8 * s);
            pb.line_to(20.5 * s, 8.8 * s);
            pb.line_to(20.5 * s, 18.5 * s);
            pb.line_to(3.5 * s, 18.5 * s);
            pb.close();
            stroke_path(&mut pm, pb, &stroke);
            let mut pb2 = PathBuilder::new();
            pb2.move_to(9.5 * s, 13.8 * s);
            pb2.line_to(15.5 * s, 13.8 * s);
            pb2.move_to(13.0 * s, 11.3 * s);
            pb2.line_to(15.5 * s, 13.8 * s);
            pb2.line_to(13.0 * s, 16.3 * s);
            stroke_path(&mut pm, pb2, &stroke);
        }
        GlyphKind::Copy => {
            let mut pb = PathBuilder::new();
            pb.move_to(9.0 * s, 8.0 * s);
            pb.line_to(19.0 * s, 8.0 * s);
            pb.line_to(19.0 * s, 20.0 * s);
            pb.line_to(9.0 * s, 20.0 * s);
            pb.close();
            stroke_path(&mut pm, pb, &stroke);
            let mut pb2 = PathBuilder::new();
            pb2.move_to(15.0 * s, 8.0 * s);
            pb2.line_to(15.0 * s, 4.5 * s);
            pb2.line_to(5.0 * s, 4.5 * s);
            pb2.line_to(5.0 * s, 16.0 * s);
            pb2.line_to(9.0 * s, 16.0 * s);
            stroke_path(&mut pm, pb2, &stroke);
        }
        GlyphKind::Pin | GlyphKind::Unpin => {
            let mut pb = PathBuilder::new();
            pb.move_to(8.5 * s, 4.5 * s);
            pb.line_to(15.5 * s, 4.5 * s);
            pb.move_to(9.5 * s, 4.5 * s);
            pb.line_to(8.5 * s, 11.0 * s);
            pb.line_to(6.0 * s, 13.5 * s);
            pb.line_to(18.0 * s, 13.5 * s);
            pb.line_to(15.5 * s, 11.0 * s);
            pb.line_to(14.5 * s, 4.5 * s);
            pb.move_to(12.0 * s, 13.5 * s);
            pb.line_to(12.0 * s, 20.5 * s);
            stroke_path(&mut pm, pb, &stroke);
            if kind == GlyphKind::Unpin {
                let mut pb2 = PathBuilder::new();
                pb2.move_to(5.0 * s, 19.0 * s);
                pb2.line_to(19.0 * s, 5.0 * s);
                stroke_path(&mut pm, pb2, &stroke);
            }
        }
        GlyphKind::Globe => {
            let mut pb = PathBuilder::new();
            pb.push_circle(12.0 * s, 12.0 * s, 8.5 * s);
            stroke_path(&mut pm, pb, &stroke);
            let mut pb2 = PathBuilder::new();
            pb2.move_to(3.5 * s, 12.0 * s);
            pb2.line_to(20.5 * s, 12.0 * s);
            pb2.move_to(12.0 * s, 3.5 * s);
            pb2.cubic_to(15.8 * s, 7.5 * s, 15.8 * s, 16.5 * s, 12.0 * s, 20.5 * s);
            pb2.move_to(12.0 * s, 3.5 * s);
            pb2.cubic_to(8.2 * s, 7.5 * s, 8.2 * s, 16.5 * s, 12.0 * s, 20.5 * s);
            stroke_path(&mut pm, pb2, &stroke);
        }
        GlyphKind::History => {
            let mut pb = PathBuilder::new();
            pb.push_circle(12.0 * s, 12.0 * s, 8.2 * s);
            stroke_path(&mut pm, pb, &stroke);
            let mut pb2 = PathBuilder::new();
            pb2.move_to(12.0 * s, 7.2 * s);
            pb2.line_to(12.0 * s, 12.2 * s);
            pb2.line_to(15.8 * s, 14.2 * s);
            stroke_path(&mut pm, pb2, &stroke);
        }
        GlyphKind::Calc => {
            let mut pb = PathBuilder::new();
            pb.move_to(5.5 * s, 3.5 * s);
            pb.line_to(18.5 * s, 3.5 * s);
            pb.line_to(18.5 * s, 20.5 * s);
            pb.line_to(5.5 * s, 20.5 * s);
            pb.close();
            stroke_path(&mut pm, pb, &stroke);
            let mut pb2 = PathBuilder::new();
            pb2.move_to(8.0 * s, 7.2 * s);
            pb2.line_to(16.0 * s, 7.2 * s);
            stroke_path(&mut pm, pb2, &stroke);
            let r = (1.0 * s).max(1.0);
            for gy in [11.5f32, 15.0, 18.0] {
                for gx in [8.5f32, 12.0, 15.5] {
                    let mut pd = PathBuilder::new();
                    pd.push_circle(gx * s, gy * s, r);
                    fill_path(&mut pm, pd);
                }
            }
        }
        GlyphKind::Doc => {
            let mut pb = PathBuilder::new();
            pb.move_to(6.0 * s, 3.5 * s);
            pb.line_to(14.5 * s, 3.5 * s);
            pb.line_to(18.5 * s, 7.5 * s);
            pb.line_to(18.5 * s, 20.5 * s);
            pb.line_to(6.0 * s, 20.5 * s);
            pb.close();
            stroke_path(&mut pm, pb, &stroke);
            let mut pb2 = PathBuilder::new();
            pb2.move_to(9.0 * s, 11.5 * s);
            pb2.line_to(15.5 * s, 11.5 * s);
            pb2.move_to(9.0 * s, 15.5 * s);
            pb2.line_to(14.0 * s, 15.5 * s);
            stroke_path(&mut pm, pb2, &stroke);
        }
        GlyphKind::Folder => {
            let mut pb = PathBuilder::new();
            pb.move_to(3.5 * s, 6.0 * s);
            pb.line_to(9.5 * s, 6.0 * s);
            pb.line_to(11.5 * s, 8.5 * s);
            pb.line_to(20.5 * s, 8.5 * s);
            pb.line_to(20.5 * s, 18.8 * s);
            pb.line_to(3.5 * s, 18.8 * s);
            pb.close();
            stroke_path(&mut pm, pb, &stroke);
        }
        GlyphKind::Play => {
            let mut pb = PathBuilder::new();
            pb.move_to(7.5 * s, 5.5 * s);
            pb.line_to(18.5 * s, 12.0 * s);
            pb.line_to(7.5 * s, 18.5 * s);
            pb.close();
            stroke_path(&mut pm, pb, &stroke);
        }
        GlyphKind::App => {
            // Crisp window frame matching app-generic.svg
            let mut pb = PathBuilder::new();
            pb.move_to(3.5 * s, 4.5 * s);
            pb.line_to(20.5 * s, 4.5 * s);
            pb.line_to(20.5 * s, 19.5 * s);
            pb.line_to(3.5 * s, 19.5 * s);
            pb.close();
            pb.move_to(3.5 * s, 9.0 * s);
            pb.line_to(20.5 * s, 9.0 * s);
            stroke_path(&mut pm, pb, &stroke);
            let mut pb2 = PathBuilder::new();
            pb2.move_to(8.0 * s, 12.5 * s);
            pb2.line_to(11.5 * s, 12.5 * s);
            pb2.line_to(11.5 * s, 16.0 * s);
            pb2.line_to(8.0 * s, 16.0 * s);
            pb2.close();
            pb2.move_to(14.0 * s, 13.2 * s);
            pb2.line_to(17.2 * s, 13.2 * s);
            pb2.move_to(14.0 * s, 15.8 * s);
            pb2.line_to(17.2 * s, 15.8 * s);
            stroke_path(&mut pm, pb2, &stroke);
        }
        GlyphKind::Shortcut => {
            // Curved arrow inside a crisp desktop box
            let mut pb = PathBuilder::new();
            pb.move_to(4.0 * s, 5.5 * s);
            pb.line_to(12.0 * s, 5.5 * s);
            pb.move_to(4.0 * s, 5.5 * s);
            pb.line_to(4.0 * s, 18.5 * s);
            pb.line_to(19.5 * s, 18.5 * s);
            pb.line_to(19.5 * s, 12.5 * s);
            stroke_path(&mut pm, pb, &stroke);
            let mut pb2 = PathBuilder::new();
            pb2.move_to(9.5 * s, 14.5 * s);
            pb2.line_to(19.0 * s, 5.0 * s);
            pb2.move_to(14.0 * s, 5.0 * s);
            pb2.line_to(19.0 * s, 5.0 * s);
            pb2.line_to(19.0 * s, 10.0 * s);
            stroke_path(&mut pm, pb2, &stroke);
        }
        GlyphKind::Uninstall => {
            // Crisp trash can outline
            let mut pb = PathBuilder::new();
            pb.move_to(4.5 * s, 6.5 * s);
            pb.line_to(19.5 * s, 6.5 * s);
            pb.move_to(9.0 * s, 6.5 * s);
            pb.line_to(9.0 * s, 4.2 * s);
            pb.line_to(15.0 * s, 4.2 * s);
            pb.line_to(15.0 * s, 6.5 * s);
            pb.move_to(6.5 * s, 6.5 * s);
            pb.line_to(7.5 * s, 19.5 * s);
            pb.line_to(16.5 * s, 19.5 * s);
            pb.line_to(17.5 * s, 6.5 * s);
            pb.move_to(10.2 * s, 10.0 * s);
            pb.line_to(10.5 * s, 16.5 * s);
            pb.move_to(13.8 * s, 10.0 * s);
            pb.line_to(13.5 * s, 16.5 * s);
            stroke_path(&mut pm, pb, &stroke);
        }
    }

    let (icx, icy) = if matches!(kind, GlyphKind::Search) {
        ink_center(pm.data(), sz, sz)
    } else {
        (sz as f32 / 2.0, sz as f32 / 2.0)
    };
    let x = (cx - icx).round() as i32;
    let y = (cy - icy).round() as i32;
    blit_premul_rgba(surf, x, y, sz, sz, pm.data());
}

/// Blit an `IconPixmap` (straight RGBA) tinted with `rgb` using its alpha channel.
fn blit_tinted_alpha(
    surf: &mut ShmSurface,
    dst_x: i32,
    dst_y: i32,
    pix: &IconPixmap,
    rgb: (u8, u8, u8),
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let (cr, cg, cb) = rgb;

    for sy in 0..pix.h as i32 {
        let py = dst_y + sy;
        if py < 0 || py >= bh {
            continue;
        }
        let srow = (sy as usize) * (pix.w as usize);
        let drow = (py as usize) * stride;
        for sx in 0..pix.w as i32 {
            let px = dst_x + sx;
            if px < 0 || px >= bw {
                continue;
            }
            let a = pix.rgba[(srow + sx as usize) * 4 + 3];
            if a == 0 {
                continue;
            }
            let off = (drow + px as usize) * 4;
            if a == 255 {
                buf[off] = cb;
                buf[off + 1] = cg;
                buf[off + 2] = cr;
                buf[off + 3] = 255;
            } else {
                let au = a as u32;
                let inv = 255 - au;
                buf[off] = ((cb as u32 * au + buf[off] as u32 * inv + 127) / 255) as u8;
                buf[off + 1] = ((cg as u32 * au + buf[off + 1] as u32 * inv + 127) / 255) as u8;
                buf[off + 2] = ((cr as u32 * au + buf[off + 2] as u32 * inv + 127) / 255) as u8;
                buf[off + 3] = 255;
            }
        }
    }
}

/// Blit premultiplied RGBA8 (from `tiny_skia::Pixmap`) onto BGRA surface.
fn blit_premul_rgba(
    surf: &mut ShmSurface,
    dst_x: i32,
    dst_y: i32,
    w: u32,
    h: u32,
    src: &[u8],
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for sy in 0..h as i32 {
        let py = dst_y + sy;
        if py < 0 || py >= bh {
            continue;
        }
        let srow = (sy as usize) * (w as usize);
        let drow = (py as usize) * stride;
        for sx in 0..w as i32 {
            let px = dst_x + sx;
            if px < 0 || px >= bw {
                continue;
            }
            let soff = (srow + sx as usize) * 4;
            let a = src[soff + 3];
            if a == 0 {
                continue;
            }
            let doff = (drow + px as usize) * 4;
            if a == 255 {
                buf[doff] = src[soff + 2];
                buf[doff + 1] = src[soff + 1];
                buf[doff + 2] = src[soff];
                buf[doff + 3] = 255;
            } else {
                let inv = 255u32 - a as u32;
                buf[doff] = (src[soff + 2] as u32 + (buf[doff] as u32 * inv + 127) / 255).min(255) as u8;
                buf[doff + 1] = (src[soff + 1] as u32 + (buf[doff + 1] as u32 * inv + 127) / 255).min(255) as u8;
                buf[doff + 2] = (src[soff] as u32 + (buf[doff + 2] as u32 * inv + 127) / 255).min(255) as u8;
                buf[doff + 3] = 255;
            }
        }
    }
}

/// Draw an item's icon (app icon, file badge/mime icon, folder icon, or symbol glyph)
/// inside `(x, y, size_px, size_px)` in physical pixels.
#[allow(clippy::too_many_arguments)]
pub fn draw_item_icon(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    item: &SearchItem,
    x: i32,
    y: i32,
    size_px: i32,
    scale: f32,
    fg_rgb: (u8, u8, u8),
) {
    let sz = size_px.max(8) as u32;
    let cx = x as f32 + size_px as f32 / 2.0;
    let cy = y as f32 + size_px as f32 / 2.0;

    match item.item_type.as_str() {
        "color" => {
            if let Some([r, g, b]) = item.color_rgb {
                draw_color_swatch_icon(surf, x, y, size_px, (r, g, b), scale);
                return;
            }
        }
        "command" => {
            if item.swatch_colors.len() >= 4 {
                draw_palette_quad_icon(surf, x, y, size_px, &item.swatch_colors[..4], scale);
                return;
            }
            if item.cmd_kind == "lang" && !item.badge.is_empty() {
                let bg = item.color_rgb.map(|[r, g, b]| (r, g, b)).unwrap_or((0, 120, 215));
                draw_lang_badge_icon(surf, text, (x, y, size_px), &item.badge, bg, scale);
                return;
            }
        }
        "web" => {
            draw_glyph(surf, icons, GlyphKind::Search, cx, cy, size_px as f32 * 0.82, fg_rgb);
            return;
        }
        "url" => {
            draw_glyph(surf, icons, GlyphKind::Globe, cx, cy, size_px as f32 * 0.82, fg_rgb);
            return;
        }
        "calc" => {
            draw_glyph(surf, icons, GlyphKind::Calc, cx, cy, size_px as f32 * 0.82, fg_rgb);
            return;
        }
        "folder" => {
            if let Some(pix) = icons.load("folder", sz) {
                let sw = surf.width();
                let sh = surf.height();
                let ix = x + (size_px - pix.w as i32) / 2;
                let iy = y + (size_px - pix.h as i32) / 2;
                blit_rgba_to_bgra(surf.pixels_mut(), sw, sh, ix, iy, pix);
                return;
            }
            draw_glyph(surf, icons, GlyphKind::Folder, cx, cy, size_px as f32 * 0.85, (230, 186, 62));
            return;
        }
        "file" => {
            let ext = Path::new(&item.name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_uppercase())
                .unwrap_or_default();
            // Crisp document page with extension badge (matches Explorer/Search reference TXT/MD icons!)
            if !ext.is_empty() && ext.len() <= 4 {
                draw_doc_badge_icon(surf, text, x, y, size_px, &ext, scale);
                return;
            }
            if let Some(pix) = icons.load("text-x-generic", sz) {
                let sw = surf.width();
                let sh = surf.height();
                let ix = x + (size_px - pix.w as i32) / 2;
                let iy = y + (size_px - pix.h as i32) / 2;
                blit_rgba_to_bgra(surf.pixels_mut(), sw, sh, ix, iy, pix);
                return;
            }
            draw_glyph(surf, icons, GlyphKind::Doc, cx, cy, size_px as f32 * 0.82, fg_rgb);
            return;
        }
        _ => {}
    }

    // App / setting icon lookup via IconLoader
    let mut cands: Vec<String> = Vec::new();
    if !item.icon.is_empty() {
        cands.push(item.icon.clone());
    }
    if !item.desktop.is_empty() {
        if let Some(stem) = Path::new(&item.desktop).file_stem().and_then(|s| s.to_str()) {
            cands.push(stem.to_string());
        }
    }
    if let Some(rest) = item.key.strip_prefix("app:") {
        cands.push(rest.to_string());
    }
    let cand_refs: Vec<&str> = cands.iter().map(String::as_str).collect();
    if let Some(pix) = icons.load_any(&cand_refs, sz) {
        let sw = surf.width();
        let sh = surf.height();
        let ix = x + (size_px - pix.w as i32) / 2;
        let iy = y + (size_px - pix.h as i32) / 2;
        blit_rgba_to_bgra(surf.pixels_mut(), sw, sh, ix, iy, &pix);
        return;
    }

    // Crisp fallback app/calc/settings glyph
    let fallback = if item.key.contains("calc") || item.icon.contains("calc") {
        GlyphKind::Calc
    } else {
        GlyphKind::App
    };
    draw_glyph(surf, icons, fallback, cx, cy, size_px as f32 * 0.84, fg_rgb);
}

/// Crisp white folded-corner document sheet with dark extension pill (`TXT`, `MD`, `PDF`, `CSV`, etc.)
/// matching the exact look in `nfua-search` screenshots.
fn draw_doc_badge_icon(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    size_px: i32,
    ext: &str,
    scale: f32,
) {
    let pad_x = (size_px * 14) / 100;
    let pad_y = (size_px * 4) / 100;
    let pw = (size_px - pad_x * 2).max(10);
    let ph = (size_px - pad_y * 2).max(12);
    let px = x + pad_x;
    let py = y + pad_y;
    let fold = (pw * 28) / 100;

    // White sheet body (excluding top-right folded triangle)
    let page_col = (242, 242, 244);
    let fold_col = (196, 198, 204);
    let border_col = (130, 134, 142);

    surf.fill_rect(px, py + fold, pw, ph - fold, page_col);
    surf.fill_rect(px, py, pw - fold, fold, page_col);
    // Diagonal fold triangle
    for row in 0..fold {
        let span = row + 1;
        surf.fill_rect(px + pw - fold, py + row, span.min(fold), 1, fold_col);
    }
    // Crisp 1px outline around page
    let t = (scale.round() as i32).max(1);
    surf.fill_rect(px, py, pw - fold, t, border_col);
    surf.fill_rect(px, py, t, ph, border_col);
    surf.fill_rect(px, py + ph - t, pw, t, border_col);
    surf.fill_rect(px + pw - t, py + fold, t, ph - fold, border_col);

    // Extension badge bar in middle-lower part of page
    let badge_col = match ext {
        "PDF" => (196, 48, 48),
        "CSV" | "XLS" | "XLSX" => (36, 128, 66),
        "RS" => (176, 86, 36),
        "PY" => (46, 102, 158),
        "JSON" | "TOML" | "YAML" | "YML" => (88, 96, 114),
        _ => (74, 80, 90),
    };
    let bh = ((ph * 36) / 100).max(8);
    let by = py + (ph * 46) / 100;
    surf.fill_rect(px + t, by, pw - t * 2, bh, badge_col);

    // Centered crisp extension letters (at >= 36px physical, e.g. 20px+ @ 200%)
    if size_px >= 32 {
        let logical_font = ((size_px as f32 / scale) * 0.28).clamp(5.5, 15.0);
        let end = ext.char_indices().nth(4).map_or(ext.len(), |(i, _)| i);
        let lbl = &ext[..end];
        let lw = text.measure_width(lbl, logical_font, scale, FontRole::UiBold);
        let (asc, _, lh) = text.line_metrics(logical_font, scale, FontRole::UiBold);
        let tx = px + (pw - lw) / 2;
        let ty = by + (bh - lh) / 2 + asc;
        surf.draw_text(
            text,
            tx.max(px + t),
            ty,
            px + pw - t,
            lbl,
            logical_font,
            scale,
            FontRole::UiBold,
            (255, 255, 255),
        );
    }
}

/// Decoded RGBA image thumbnail for the right preview pane (capped cache).
pub struct ThumbCache {
    map: HashMap<String, Option<IconPixmap>>,
    max_entries: usize,
}

impl ThumbCache {
    pub fn new(max_entries: usize) -> Self {
        Self {
            map: HashMap::new(),
            max_entries: max_entries.max(4),
        }
    }

    pub fn clear(&mut self) {
        self.map.clear();
    }

    pub fn get_or_load(&mut self, path: &str, max_w: u32, max_h: u32) -> Option<&IconPixmap> {
        if !self.map.contains_key(path) {
            if self.map.len() >= self.max_entries {
                self.map.clear();
            }
            let decoded = load_png_thumb(Path::new(path), max_w, max_h);
            self.map.insert(path.to_string(), decoded);
        }
        self.map.get(path).and_then(Option::as_ref)
    }
}

fn load_png_thumb(path: &Path, max_w: u32, max_h: u32) -> Option<IconPixmap> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if ext != "png" {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > 24 * 1024 * 1024 {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut dec = png::Decoder::new(BufReader::new(file));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let info = reader.info();
    if info.width == 0 || info.height == 0 || info.width > 8192 || info.height > 8192 {
        return None;
    }
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let out = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..out.buffer_size()];
    let sw = out.width;
    let sh = out.height;

    let mut rgba = Vec::with_capacity((sw as usize) * (sh as usize) * 4);
    match out.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(raw),
        png::ColorType::Rgb => {
            for px in raw.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for px in raw.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in raw {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        _ => return None,
    }

    let scale = ((max_w as f32) / (sw as f32))
        .min((max_h as f32) / (sh as f32))
        .min(1.0);
    let dw = ((sw as f32 * scale).round() as u32).max(1);
    let dh = ((sh as f32 * scale).round() as u32).max(1);
    if dw == sw && dh == sh {
        return Some(IconPixmap { w: sw, h: sh, rgba });
    }
    let mut scaled = vec![0u8; (dw as usize) * (dh as usize) * 4];
    for dy in 0..dh {
        let sy = ((dy as u64 * sh as u64) / dh as u64).min(sh as u64 - 1) as usize;
        for dx in 0..dw {
            let sx = ((dx as u64 * sw as u64) / dw as u64).min(sw as u64 - 1) as usize;
            let s_off = (sy * sw as usize + sx) * 4;
            let d_off = (dy as usize * dw as usize + dx as usize) * 4;
            scaled[d_off..d_off + 4].copy_from_slice(&rgba[s_off..s_off + 4]);
        }
    }
    Some(IconPixmap {
        w: dw,
        h: dh,
        rgba: scaled,
    })
}

/// Draw a crisp visual color preview square for Color Swatch results.
pub fn draw_color_swatch_icon(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size_px: i32,
    rgb: (u8, u8, u8),
    scale: f32,
) {
    let rad = ModernTokens::radius_px(6, size_px, size_px, scale).max(3);
    let bw = scale.round().clamp(1.0, 2.0) as i32;
    let border = if theme::contrast_ink(rgb) != (255, 255, 255) {
        (48, 52, 60)
    } else {
        (215, 222, 232)
    };
    fill_rounded_rect(surf, x, y, size_px, size_px, rad, rgb);
    stroke_rounded_rect(surf, x, y, size_px, size_px, rad, bw, border);
}

/// Draw a crisp 2x2 palette quad swatch badge for `theme` and `wallpaper` commands.
fn draw_palette_quad_icon(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size_px: i32,
    swatches: &[[u8; 3]],
    scale: f32,
) {
    if swatches.len() < 4 {
        return;
    }
    let gap = (scale.round() as i32).max(1);
    let half = ((size_px - gap) / 2).max(4);
    let coords = [
        (x, y, swatches[0]),
        (x + half + gap, y, swatches[1]),
        (x, y + half + gap, swatches[2]),
        (x + half + gap, y + half + gap, swatches[3]),
    ];
    let sub_r = ModernTokens::radius_px(3, half, half, scale).max(1);
    for (sx, sy, [r, g, b]) in coords {
        let col = (r, g, b);
        fill_rounded_rect(surf, sx, sy, half, half, sub_r, col);
        let bd = if theme::contrast_ink(col) != (255, 255, 255) {
            (72, 76, 86)
        } else {
            (180, 188, 200)
        };
        stroke_rounded_rect(surf, sx, sy, half, half, sub_r, 1, bd);
    }
}

/// Draw a crisp language code badge square (e.g. `UK`, `EN`, `DE`, `JA`).
fn draw_lang_badge_icon(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: (i32, i32, i32),
    code: &str,
    bg: (u8, u8, u8),
    scale: f32,
) {
    let (x, y, size_px) = rect;
    let rad = ModernTokens::radius_px(6, size_px, size_px, scale).max(3);
    let bw = scale.round().clamp(1.0, 2.0) as i32;
    let ink = theme::contrast_ink(bg);
    let border = if ink != (255, 255, 255) {
        (56, 62, 72)
    } else {
        (208, 218, 232)
    };
    fill_rounded_rect(surf, x, y, size_px, size_px, rad, bg);
    stroke_rounded_rect(surf, x, y, size_px, size_px, rad, bw, border);
    let short: String = code.chars().take(4).collect();
    let font_lpx = ((size_px as f32 / scale) * (if short.len() <= 2 { 0.42 } else { 0.30 })).clamp(7.0, 20.0);
    let tw = text.measure_width(&short, font_lpx, scale, FontRole::UiBold);
    let (asc, _, lh) = text.line_metrics(font_lpx, scale, FontRole::UiBold);
    let tx = x + (size_px - tw) / 2;
    let ty = y + (size_px - lh) / 2 + asc;
    surf.draw_text(
        text,
        tx.max(x + 1),
        ty,
        x + size_px - 1,
        &short,
        font_lpx,
        scale,
        FontRole::UiBold,
        ink,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draw_doc_badge_icon_ukrainian_utf8_extension_never_panics() {
        let mut surf = ShmSurface::new_offscreen(128, 128);
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        // Cyrillic extensions > 4 bytes ("УКР" = 6 bytes, "ТЕКСТ" = 10 bytes) must not panic.
        for ext in ["УКР", "ТЕКСТ", "ЇЖАК", "ІЄЇҐ", "DOCX", "HTML5"] {
            draw_doc_badge_icon(&mut surf, &mut text, 8, 8, 64, ext, 2.0);
        }
    }
}
