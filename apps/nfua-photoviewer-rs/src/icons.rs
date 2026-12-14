//! Crisp 1:1 toolbar and UI icons matching `nfua-photoviewer/ui.py` & `assets/slots.json`.
//!
//! Resolves user-assigned PNG overrides via `nfua_common_rs::assets::resolve_slot_png` first,
//! and otherwise rasterizes clean vector SVGs via `resvg` + `tiny-skia` into an exact
//! physical-pixel alpha-mask cache (sharp at every DPI: 100%–300%).

use std::collections::HashMap;

use nfua_common_rs::assets;
use nfua_common_rs::shm_surface::ShmSurface;

use crate::theme::Rgb;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GlyphKind {
    Zoom,
    ActualSize,
    Fit,
    Prev,
    Play,
    Pause,
    Next,
    RotL,
    RotR,
    Edit,
    Delete,
    ChevronDown,
    ChevronLeft,
    ChevronRight,
    Picture,
    Warn,
    VolumeOn,
    VolumeMute,
    Highlighter,
    Pen,
    Arrow,
    RectShape,
    Eraser,
    Undo,
    Redo,
    Save,
}

impl GlyphKind {
    pub fn slot_id(self) -> &'static str {
        match self {
            Self::Zoom => "photoviewer.zoom",
            Self::ActualSize => "photoviewer.actual-size",
            Self::Fit => "photoviewer.fit",
            Self::Prev => "photoviewer.previous",
            Self::Play => "symbol.play",
            Self::Pause => "symbol.pause",
            Self::Next => "photoviewer.next",
            Self::RotL => "photoviewer.rotate-left",
            Self::RotR => "photoviewer.rotate-right",
            Self::Edit => "photoviewer.edit",
            Self::Delete => "photoviewer.delete",
            Self::ChevronDown => "symbol.chevron-down",
            Self::ChevronLeft => "photoviewer.left",
            Self::ChevronRight => "symbol.chevron-right",
            Self::Picture => "photoviewer.picture",
            Self::Warn => "symbol.warning",
            Self::VolumeOn => "symbol.volume",
            Self::VolumeMute => "symbol.volume-mute",
            Self::Highlighter => "photoviewer.highlighter",
            Self::Pen => "photoviewer.pen",
            Self::Arrow => "photoviewer.arrow",
            Self::RectShape => "photoviewer.rect",
            Self::Eraser => "photoviewer.eraser",
            Self::Undo => "photoviewer.undo",
            Self::Redo => "photoviewer.redo",
            Self::Save => "photoviewer.save",
        }
    }

    /// Clean vector SVG on a 20×20 grid matching the exact icon outlines in `nfua-photoviewer`.
    fn svg_source(self) -> &'static str {
        match self {
            // Magnifier (search_20_regular)
            Self::Zoom => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <circle cx="8.5" cy="8.5" r="5.5" fill="none" stroke="#fff" stroke-width="1.45"/>
                  <line x1="12.6" y1="12.6" x2="17.2" y2="17.2" stroke="#fff" stroke-width="1.5" stroke-linecap="round"/>
                </svg>"##
            }
            // Four outward corner brackets (full_screen_maximize_20_regular)
            Self::ActualSize => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M3.2 7.2V4.4a1.2 1.2 0 0 1 1.2-1.2h2.8M12.8 3.2h2.8a1.2 1.2 0 0 1 1.2 1.2v2.8M16.8 12.8v2.8a1.2 1.2 0 0 1-1.2 1.2h-2.8M7.2 16.8H4.4a1.2 1.2 0 0 1-1.2-1.2v-2.8" fill="none" stroke="#fff" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"/>
                </svg>"##
            }
            // Four inward corner brackets (full_screen_minimize_20_regular)
            Self::Fit => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M7.5 3.2v3.1a1.2 1.2 0 0 1-1.2 1.2H3.2M12.5 3.2v3.1a1.2 1.2 0 0 0 1.2 1.2h3.1M16.8 12.5h-3.1a1.2 1.2 0 0 0-1.2 1.2v3.1M3.2 12.5h3.1a1.2 1.2 0 0 1 1.2 1.2v3.1" fill="none" stroke="#fff" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"/>
                </svg>"##
            }
            // Bar + left outline triangle (previous_20_regular)
            Self::Prev => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <line x1="4.5" y1="3.8" x2="4.5" y2="16.2" stroke="#fff" stroke-width="1.45" stroke-linecap="round"/>
                  <path d="M15.4 4.3a.85.85 0 0 0-1.34-.68L7.2 9.18a1.05 1.05 0 0 0 0 1.64l6.86 5.56a.85.85 0 0 0 1.34-.68V4.3z" fill="none" stroke="#fff" stroke-width="1.45" stroke-linejoin="round"/>
                </svg>"##
            }
            // Right outline triangle (play_20_regular)
            Self::Play => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M5.2 4.1a1.0 1.0 0 0 1 1.5-.86l9.6 5.88a1.02 1.02 0 0 1 0 1.76l-9.6 5.88a1.0 1.0 0 0 1-1.5-.86V4.1z" fill="none" stroke="#fff" stroke-width="1.45" stroke-linejoin="round"/>
                </svg>"##
            }
            // Two vertical pause bars (pause_20_regular)
            Self::Pause => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <rect x="4.8" y="3.8" width="3.5" height="12.4" rx="0.9" fill="none" stroke="#fff" stroke-width="1.45"/>
                  <rect x="11.7" y="3.8" width="3.5" height="12.4" rx="0.9" fill="none" stroke="#fff" stroke-width="1.45"/>
                </svg>"##
            }
            // Right outline triangle + bar (next_20_regular)
            Self::Next => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M4.6 4.3a.85.85 0 0 1 1.34-.68l6.86 5.56a1.05 1.05 0 0 1 0 1.64l-6.86 5.56a.85.85 0 0 1-1.34-.68V4.3z" fill="none" stroke="#fff" stroke-width="1.45" stroke-linejoin="round"/>
                  <line x1="15.5" y1="3.8" x2="15.5" y2="16.2" stroke="#fff" stroke-width="1.45" stroke-linecap="round"/>
                </svg>"##
            }
            // CCW rotate arrow with center dot (arrow_rotate_counterclockwise_20_regular)
            Self::RotL => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M13.7 15.1A6.3 6.3 0 1 0 4.0 11.4" fill="none" stroke="#fff" stroke-width="1.45" stroke-linecap="round"/>
                  <polyline points="2.2,9.2 3.9,12.0 6.8,10.2" fill="none" stroke="#fff" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"/>
                  <circle cx="10.0" cy="10.0" r="1.55" fill="#fff"/>
                </svg>"##
            }
            // CW rotate arrow with center dot (arrow_rotate_clockwise_20_regular)
            Self::RotR => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M6.3 15.1A6.3 6.3 0 1 1 16.0 11.4" fill="none" stroke="#fff" stroke-width="1.45" stroke-linecap="round"/>
                  <polyline points="13.2,10.2 16.1,12.0 17.8,9.2" fill="none" stroke="#fff" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"/>
                  <circle cx="10.0" cy="10.0" r="1.55" fill="#fff"/>
                </svg>"##
            }
            // Diagonal pencil (edit_20_regular)
            Self::Edit => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M13.6 3.2a2.1 2.1 0 0 1 3.0 3.0L7.1 15.7l-3.8 1.0 1.0-3.8L13.6 3.2z" fill="none" stroke="#fff" stroke-width="1.4" stroke-linejoin="round"/>
                  <line x1="11.9" y1="4.9" x2="14.9" y2="7.9" stroke="#fff" stroke-width="1.35"/>
                </svg>"##
            }
            // Thin X (dismiss_20_regular)
            Self::Delete => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <line x1="4.3" y1="4.3" x2="15.7" y2="15.7" stroke="#fff" stroke-width="1.45" stroke-linecap="round"/>
                  <line x1="15.7" y1="4.3" x2="4.3" y2="15.7" stroke="#fff" stroke-width="1.45" stroke-linecap="round"/>
                </svg>"##
            }
            // Down chevron (chevron_down_20_regular)
            Self::ChevronDown => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <polyline points="4.5,7.2 10.0,12.8 15.5,7.2" fill="none" stroke="#fff" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>
                </svg>"##
            }
            // Left chevron
            Self::ChevronLeft => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <polyline points="12.5,4.5 7.0,10.0 12.5,15.5" fill="none" stroke="#fff" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>
                </svg>"##
            }
            // Right chevron
            Self::ChevronRight => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <polyline points="7.5,4.5 13.0,10.0 7.5,15.5" fill="none" stroke="#fff" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>
                </svg>"##
            }
            // Picture frame placeholder (image_20_regular)
            Self::Picture => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <rect x="2.8" y="3.5" width="14.4" height="13.0" rx="1.8" fill="none" stroke="#fff" stroke-width="1.35"/>
                  <circle cx="13.0" cy="7.5" r="1.4" fill="none" stroke="#fff" stroke-width="1.2"/>
                  <polyline points="3.4,14.8 7.8,10.2 11.4,13.6 13.4,11.8 16.6,14.8" fill="none" stroke="#fff" stroke-width="1.3" stroke-linejoin="round"/>
                </svg>"##
            }
            // Warning triangle (warning_20_regular)
            Self::Warn => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M8.8 3.6a1.4 1.4 0 0 1 2.4 0l6.2 10.9a1.4 1.4 0 0 1-1.2 2.1H3.8a1.4 1.4 0 0 1-1.2-2.1L8.8 3.6z" fill="none" stroke="#fff" stroke-width="1.35" stroke-linejoin="round"/>
                  <line x1="10" y1="7.8" x2="10" y2="11.8" stroke="#fff" stroke-width="1.45" stroke-linecap="round"/>
                  <circle cx="10" cy="14.2" r="0.85" fill="#fff"/>
                </svg>"##
            }
            // Speaker with sound waves
            Self::VolumeOn => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M3.2 7.8h3.1l4.0-3.4v11.2l-4.0-3.4H3.2a.8.8 0 0 1-.8-.8V8.6a.8.8 0 0 1 .8-.8z" fill="none" stroke="#fff" stroke-width="1.4" stroke-linejoin="round"/>
                  <path d="M13.2 7.2a4.0 4.0 0 0 1 0 5.6M15.4 5.0a7.0 7.0 0 0 1 0 10.0" fill="none" stroke="#fff" stroke-width="1.4" stroke-linecap="round"/>
                </svg>"##
            }
            // Speaker muted with X
            Self::VolumeMute => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M3.2 7.8h3.1l4.0-3.4v11.2l-4.0-3.4H3.2a.8.8 0 0 1-.8-.8V8.6a.8.8 0 0 1 .8-.8z" fill="none" stroke="#fff" stroke-width="1.4" stroke-linejoin="round"/>
                  <line x1="13.2" y1="7.4" x2="17.6" y2="11.8" stroke="#fff" stroke-width="1.45" stroke-linecap="round"/>
                  <line x1="17.6" y1="7.4" x2="13.2" y2="11.8" stroke="#fff" stroke-width="1.45" stroke-linecap="round"/>
                </svg>"##
            }
            // Chisel highlighter marker
            Self::Highlighter => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M12.2 3.0l4.8 4.8-6.8 6.8-4.8-4.8 6.8-6.8z" fill="none" stroke="#fff" stroke-width="1.45" stroke-linejoin="round"/>
                  <path d="M5.4 9.8l-2.2 4.0 2.6 2.6 4.4-1.8" fill="none" stroke="#fff" stroke-width="1.45" stroke-linejoin="round"/>
                  <line x1="2.8" y1="17.4" x2="17.2" y2="17.4" stroke="#fff" stroke-width="1.6" stroke-linecap="round"/>
                </svg>"##
            }
            // Freehand pen
            Self::Pen => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M3.2 15.2c1.8-4.2 3.8-4.2 5.2-1.2 1.4 3.0 3.4 3.0 5.4-1.8l3.0-7.4" fill="none" stroke="#fff" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round"/>
                </svg>"##
            }
            // Diagonal arrow
            Self::Arrow => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <line x1="4.0" y1="16.0" x2="15.4" y2="4.6" stroke="#fff" stroke-width="1.6" stroke-linecap="round"/>
                  <polyline points="8.6,4.2 15.8,4.2 15.8,11.4" fill="none" stroke="#fff" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>
                </svg>"##
            }
            // Hollow sharp rectangle
            Self::RectShape => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <rect x="3.2" y="4.5" width="13.6" height="11.0" fill="none" stroke="#fff" stroke-width="1.6"/>
                </svg>"##
            }
            // Slanted eraser
            Self::Eraser => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M11.6 3.6l5.0 5.0-7.0 7.0H5.2l-2.0-2.0 8.4-10.0z" fill="none" stroke="#fff" stroke-width="1.45" stroke-linejoin="round"/>
                  <line x1="7.4" y1="8.4" x2="12.2" y2="13.2" stroke="#fff" stroke-width="1.35"/>
                  <line x1="5.0" y1="15.8" x2="17.2" y2="15.8" stroke="#fff" stroke-width="1.5" stroke-linecap="round"/>
                </svg>"##
            }
            // Curved undo arrow
            Self::Undo => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <polyline points="7.4,5.0 3.6,8.8 7.4,12.6" fill="none" stroke="#fff" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>
                  <path d="M4.2 8.8h7.6a4.6 4.6 0 0 1 0 9.2H8.4" fill="none" stroke="#fff" stroke-width="1.55" stroke-linecap="round"/>
                </svg>"##
            }
            // Curved redo arrow
            Self::Redo => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <polyline points="12.6,5.0 16.4,8.8 12.6,12.6" fill="none" stroke="#fff" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>
                  <path d="M15.8 8.8H8.2a4.6 4.6 0 0 0 0 9.2h3.4" fill="none" stroke="#fff" stroke-width="1.55" stroke-linecap="round"/>
                </svg>"##
            }
            // Floppy save icon
            Self::Save => {
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">
                  <path d="M3.4 3.4h10.4l2.8 2.8v10.4H3.4V3.4z" fill="none" stroke="#fff" stroke-width="1.45" stroke-linejoin="round"/>
                  <rect x="6.0" y="3.4" width="6.8" height="4.8" fill="none" stroke="#fff" stroke-width="1.35"/>
                  <rect x="5.8" y="11.4" width="8.4" height="5.2" fill="none" stroke="#fff" stroke-width="1.35"/>
                </svg>"##
            }
        }
    }
}

struct CachedMask {
    w: u32,
    h: u32,
    /// Alpha mask (tintable) or full RGBA (non-tinted custom slot icon).
    alpha: Vec<u8>,
    rgba: Option<Vec<u8>>,
}

pub struct GlyphCache {
    masks: HashMap<(GlyphKind, u32), CachedMask>,
}

impl Default for GlyphCache {
    fn default() -> Self {
        Self::new()
    }
}

impl GlyphCache {
    pub fn new() -> Self {
        Self {
            masks: HashMap::new(),
        }
    }

    fn get_or_render(&mut self, kind: GlyphKind, size_px: u32) -> &CachedMask {
        let px = size_px.clamp(6, 256);
        self.masks.entry((kind, px)).or_insert_with(|| {
            // 1. Check user-assigned slot PNG override via `nfua_common_rs::assets`.
            if let Some(resolved) = assets::resolve_slot_png(kind.slot_id(), px, true) {
                if let Ok(bytes) = std::fs::read(&resolved.path) {
                    if let Ok(img) = image::load_from_memory(&bytes) {
                        let resized = img
                            .resize_exact(px, px, image::imageops::FilterType::Lanczos3)
                            .to_rgba8();
                        let raw = resized.into_raw();
                        let alpha: Vec<u8> = raw.as_chunks::<4>().0.iter().map(|c| c[3]).collect();
                        return CachedMask {
                            w: px,
                            h: px,
                            alpha,
                            rgba: if resolved.tint { None } else { Some(raw) },
                        };
                    }
                }
            }
            // 2. Crisp SVG rasterization via resvg + tiny-skia.
            let mut opt = resvg::usvg::Options::default();
            opt.image_href_resolver.resolve_string = Box::new(|_, _| None);
            if let Ok(tree) = resvg::usvg::Tree::from_data(kind.svg_source().as_bytes(), &opt) {
                if let Some(mut pm) = tiny_skia::Pixmap::new(px, px) {
                    let sz = tree.size();
                    let sx = px as f32 / sz.width().max(1.0);
                    let sy = px as f32 / sz.height().max(1.0);
                    resvg::render(&tree, tiny_skia::Transform::from_scale(sx, sy), &mut pm.as_mut());
                    let alpha: Vec<u8> = pm.data().as_chunks::<4>().0.iter().map(|c| c[3]).collect();
                    return CachedMask {
                        w: px,
                        h: px,
                        alpha,
                        rgba: None,
                    };
                }
            }
            CachedMask {
                w: px,
                h: px,
                alpha: vec![0u8; (px * px) as usize],
                rgba: None,
            }
        })
    }

    /// Draw `kind` centered at physical `(cx, cy)` with physical size `size_px` tinted to `color`.
    pub fn draw_centered(
        &mut self,
        surf: &mut ShmSurface,
        kind: GlyphKind,
        cx: f32,
        cy: f32,
        size_px: u32,
        color: Rgb,
    ) {
        let mask = self.get_or_render(kind, size_px);
        let mw = mask.w as i32;
        let mh = mask.h as i32;
        let ox = (cx - mw as f32 * 0.5).round() as i32;
        let oy = (cy - mh as f32 * 0.5).round() as i32;

        let bw = surf.width() as i32;
        let bh = surf.height() as i32;
        let dst = surf.pixels_mut();

        let y0 = oy.max(0);
        let y1 = (oy + mh).min(bh);
        let x0 = ox.max(0);
        let x1 = (ox + mw).min(bw);
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        if let Some(ref rgba) = mask.rgba {
            for py in y0..y1 {
                let sy = (py - oy) as usize;
                for px in x0..x1 {
                    let sx = (px - ox) as usize;
                    let soff = (sy * mask.w as usize + sx) * 4;
                    let a = rgba[soff + 3] as u32;
                    if a == 0 {
                        continue;
                    }
                    let doff = (py as usize * bw as usize + px as usize) * 4;
                    if a >= 255 {
                        dst[doff] = rgba[soff + 2];
                        dst[doff + 1] = rgba[soff + 1];
                        dst[doff + 2] = rgba[soff];
                        dst[doff + 3] = 255;
                    } else {
                        let inv = 255 - a;
                        dst[doff] = ((rgba[soff + 2] as u32 * a + dst[doff] as u32 * inv + 127) / 255) as u8;
                        dst[doff + 1] =
                            ((rgba[soff + 1] as u32 * a + dst[doff + 1] as u32 * inv + 127) / 255) as u8;
                        dst[doff + 2] =
                            ((rgba[soff] as u32 * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
                        dst[doff + 3] = 255;
                    }
                }
            }
        } else {
            let (r, g, b) = color;
            for py in y0..y1 {
                let sy = (py - oy) as usize;
                let srow = sy * mask.w as usize;
                let drow = py as usize * bw as usize;
                for px in x0..x1 {
                    let sx = (px - ox) as usize;
                    let a = mask.alpha[srow + sx] as u32;
                    if a == 0 {
                        continue;
                    }
                    let doff = (drow + px as usize) * 4;
                    if a >= 255 {
                        dst[doff] = b;
                        dst[doff + 1] = g;
                        dst[doff + 2] = r;
                        dst[doff + 3] = 255;
                    } else {
                        let inv = 255 - a;
                        dst[doff] = ((b as u32 * a + dst[doff] as u32 * inv + 127) / 255) as u8;
                        dst[doff + 1] = ((g as u32 * a + dst[doff + 1] as u32 * inv + 127) / 255) as u8;
                        dst[doff + 2] = ((r as u32 * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
                        dst[doff + 3] = 255;
                    }
                }
            }
        }
    }
}

/// Draw an anti-aliased filled circle centered at `(cx, cy)` with radius `r`.
pub fn fill_aa_circle(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, col: Rgb, alpha_mul: f32) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let dst = surf.pixels_mut();
    let x0 = (cx - r - 1.5).floor().max(0.0) as i32;
    let y0 = (cy - r - 1.5).floor().max(0.0) as i32;
    let x1 = (cx + r + 1.5).ceil().min((bw - 1) as f32) as i32;
    let y1 = (cy + r + 1.5).ceil().min((bh - 1) as f32) as i32;
    for py in y0..=y1 {
        let dy = py as f32 + 0.5 - cy;
        let drow = py as usize * bw as usize;
        for px in x0..=x1 {
            let dx = px as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0) * alpha_mul;
            if cov <= 0.002 {
                continue;
            }
            let a = (cov * 255.0).round() as u32;
            let doff = (drow + px as usize) * 4;
            if a >= 255 {
                dst[doff] = col.2;
                dst[doff + 1] = col.1;
                dst[doff + 2] = col.0;
                dst[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[doff] = ((col.2 as u32 * a + dst[doff] as u32 * inv + 127) / 255) as u8;
                dst[doff + 1] = ((col.1 as u32 * a + dst[doff + 1] as u32 * inv + 127) / 255) as u8;
                dst[doff + 2] = ((col.0 as u32 * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

/// Draw an anti-aliased rounded rectangle with alpha transparency.
#[allow(clippy::too_many_arguments)]
pub fn fill_aa_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    col: Rgb,
    alpha: f32,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let dst = surf.pixels_mut();
    let rad = radius.min(w as f32 * 0.5).min(h as f32 * 0.5).max(0.0);
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(bw);
    let y1 = (y + h).min(bh);
    let rx0 = x as f32 + rad;
    let rx1 = (x + w) as f32 - rad;
    let ry0 = y as f32 + rad;
    let ry1 = (y + h) as f32 - rad;
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let drow = py as usize * bw as usize;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let dx = if fx < rx0 {
                rx0 - fx
            } else if fx > rx1 {
                fx - rx1
            } else {
                0.0
            };
            let dy = if fy < ry0 {
                ry0 - fy
            } else if fy > ry1 {
                fy - ry1
            } else {
                0.0
            };
            let cov = if dx == 0.0 && dy == 0.0 {
                1.0
            } else {
                let d = (dx * dx + dy * dy).sqrt();
                (rad + 0.5 - d).clamp(0.0, 1.0)
            };
            let a = (cov * alpha * 255.0).round() as u32;
            if a == 0 {
                continue;
            }
            let doff = (drow + px as usize) * 4;
            if a >= 255 {
                dst[doff] = col.2;
                dst[doff + 1] = col.1;
                dst[doff + 2] = col.0;
                dst[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[doff] = ((col.2 as u32 * a + dst[doff] as u32 * inv + 127) / 255) as u8;
                dst[doff + 1] = ((col.1 as u32 * a + dst[doff + 1] as u32 * inv + 127) / 255) as u8;
                dst[doff + 2] = ((col.0 as u32 * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

/// Fill an alpha-blended solid rectangle.
pub fn fill_rect_alpha(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, col: Rgb, alpha: u8) {
    if alpha == 0 || w <= 0 || h <= 0 {
        return;
    }
    if alpha == 255 {
        surf.fill_rect(x, y, w, h, col);
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = x.max(0).min(bw);
    let y0 = y.max(0).min(bh);
    let x1 = (x + w).max(0).min(bw);
    let y1 = (y + h).max(0).min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    let dst = surf.pixels_mut();
    for py in y0..y1 {
        let drow = py as usize * bw as usize;
        for px in x0..x1 {
            let doff = (drow + px as usize) * 4;
            dst[doff] = ((col.2 as u32 * a + dst[doff] as u32 * inv + 127) / 255) as u8;
            dst[doff + 1] = ((col.1 as u32 * a + dst[doff + 1] as u32 * inv + 127) / 255) as u8;
            dst[doff + 2] = ((col.0 as u32 * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
            dst[doff + 3] = 255;
        }
    }
}
